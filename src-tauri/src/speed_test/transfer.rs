use super::{describe_reqwest_error, emit_progress};
use crate::speed_test_targets::{SpeedTestBackendKind, SpeedTestTarget};
use futures_util::future::try_join_all;
use futures_util::{stream, StreamExt};
use reqwest::Client;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::AppHandle;

const EMIT_INTERVAL: Duration = Duration::from_millis(180);
/// Parallel TCP connections per direction; one connection cannot fill a fast link.
pub(super) const TRANSFER_CONNECTIONS: usize = 6;
/// Each direction runs this long unless a connection finishes its payload first.
pub(super) const TRANSFER_DURATION: Duration = Duration::from_secs(8);
/// Connection setup and TCP slow start, left out of the reported rate.
pub(super) const TRANSFER_RAMP_UP: Duration = Duration::from_millis(1500);
/// A shorter steady window is too noisy, so the whole run is used instead.
const MIN_STEADY_WINDOW: Duration = Duration::from_secs(1);
const TRANSFER_REQUEST_TIMEOUT: Duration = Duration::from_secs(40);
pub(super) const MEBIBYTE: usize = 1024 * 1024;
// Automatic runs stop at these totals even when time is left. Test servers limit how much
// one client may transfer (Cloudflare blocks a client for an hour past its allowance).
pub(super) const AUTO_DOWNLOAD_BUDGET_BYTES: usize = 256 * MEBIBYTE;
pub(super) const AUTO_UPLOAD_BUDGET_BYTES: usize = 128 * MEBIBYTE;
const UPLOAD_CHUNK_BYTES: usize = 64 * 1024;
static UPLOAD_CHUNK_BUFFER: [u8; UPLOAD_CHUNK_BYTES] = [0u8; UPLOAD_CHUNK_BYTES];

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ThroughputMeasurement {
    pub(super) mbps: f64,
    pub(super) bytes_transferred: usize,
    pub(super) elapsed_ms: u64,
}

/// Byte counter shared by all connections of one direction.
pub(super) struct ThroughputWindow {
    started: Instant,
    last: Instant,
    total_bytes: usize,
    /// On a fast link the byte budget ends the run early, so ramp-up also ends by volume.
    ramp_up_bytes: Option<usize>,
    steady_start: Option<(Instant, usize)>,
}

impl ThroughputWindow {
    pub(super) fn start(now: Instant, byte_budget: Option<usize>) -> Self {
        Self {
            started: now,
            last: now,
            total_bytes: 0,
            ramp_up_bytes: byte_budget.map(|budget| budget / 4),
            steady_start: None,
        }
    }

    pub(super) fn record(&mut self, now: Instant, bytes: usize) {
        self.total_bytes += bytes;
        self.last = now;
        let ramped_up = now.duration_since(self.started) >= TRANSFER_RAMP_UP
            || self.ramp_up_bytes.is_some_and(|bytes| self.total_bytes >= bytes);
        if self.steady_start.is_none() && ramped_up {
            self.steady_start = Some((now, self.total_bytes));
        }
    }

    fn elapsed(&self) -> Duration {
        self.last.duration_since(self.started)
    }

    /// Rate after the ramp-up; a run too short for that reports its overall rate.
    pub(super) fn measurement(&self) -> ThroughputMeasurement {
        let (from, base_bytes) = match self.steady_start {
            Some((at, bytes)) if self.last.duration_since(at) >= MIN_STEADY_WINDOW => (at, bytes),
            _ => (self.started, 0),
        };
        ThroughputMeasurement {
            mbps: bytes_to_mbps(
                self.total_bytes - base_bytes,
                self.last.duration_since(from).as_secs_f64().max(0.001),
            ),
            bytes_transferred: self.total_bytes,
            elapsed_ms: milliseconds_from_duration(self.elapsed()),
        }
    }

    fn progress_fraction(&self) -> f64 {
        (self.elapsed().as_secs_f64() / TRANSFER_DURATION.as_secs_f64()).clamp(0.0, 1.0)
    }
}

/// Connections and bytes per connection for a payload size the user asked for.
pub(super) fn split_payload(total_bytes: usize) -> (usize, usize) {
    let connections = (total_bytes / MEBIBYTE).clamp(1, TRANSFER_CONNECTIONS);
    (connections, (total_bytes / connections).max(1))
}

/// State shared by all connections of one direction.
struct TransferState {
    window: ThroughputWindow,
    last_emit: Instant,
    /// Set when time is up, or when a fixed-size run delivered one connection's payload: every
    /// connection stops then, so the rate is never measured with fewer connections.
    finished: bool,
}

struct TransferRun {
    state: Arc<Mutex<TransferState>>,
    app: Option<AppHandle>,
    stage: &'static str,
    percent_base: f64,
    percent_span: f64,
    connections: usize,
    /// Automatic runs repeat modest requests (servers reject very large ones) until time is
    /// up or this many bytes moved. `None` is a fixed-size run of one request per connection.
    byte_budget: Option<usize>,
}

impl TransferRun {
    fn start(
        app: Option<&AppHandle>,
        stage: &'static str,
        percent_base: f64,
        percent_span: f64,
        connections: usize,
        byte_budget: Option<usize>,
    ) -> Self {
        let now = Instant::now();
        Self {
            state: Arc::new(Mutex::new(TransferState {
                window: ThroughputWindow::start(now, byte_budget),
                last_emit: now,
                finished: false,
            })),
            app: app.cloned(),
            stage,
            percent_base,
            percent_span,
            connections,
            byte_budget,
        }
    }

    /// Counts transferred bytes; false once the run is over and the caller should stop.
    fn record(&self, bytes: usize) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if state.finished {
            return false;
        }
        let now = Instant::now();
        state.window.record(now, bytes);
        if state.window.elapsed() >= TRANSFER_DURATION
            || self.byte_budget.is_some_and(|budget| state.window.total_bytes >= budget)
        {
            state.finished = true;
            return false;
        }
        if self.app.is_some() && now.duration_since(state.last_emit) >= EMIT_INTERVAL {
            let _ = emit_progress(
                self.app.as_ref(),
                self.stage,
                self.percent_base + state.window.progress_fraction() * self.percent_span,
                state.window.measurement().mbps,
                format!(
                    "Measuring {} over {} connection(s)... {} MB",
                    self.stage,
                    self.connections,
                    state.window.total_bytes / MEBIBYTE,
                ),
            );
            state.last_emit = now;
        }
        true
    }

    /// One request's payload is done; true when the connection should send another.
    fn request_done(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false;
        };
        if self.byte_budget.is_none() {
            state.finished = true;
        }
        !state.finished
    }

    fn finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.finished = true;
        }
    }

    fn is_finished(&self) -> bool {
        self.state.lock().map(|state| state.finished).unwrap_or(true)
    }

    fn measurement(&self, stage_label: &str) -> Result<ThroughputMeasurement, String> {
        let measurement = self
            .state
            .lock()
            .map_err(|_| format!("{stage_label} state was poisoned."))?
            .window
            .measurement();
        ensure_bytes_transferred(stage_label, measurement.bytes_transferred)?;
        Ok(measurement)
    }
}

pub(super) async fn measure_download(
    client: &Client,
    app: Option<&AppHandle>,
    target: SpeedTestTarget,
    requested_download_mb: Option<u32>,
) -> Result<ThroughputMeasurement, String> {
    if requested_download_mb.is_none()
        && target.backend_kind == SpeedTestBackendKind::CloudflareAutoEdge
    {
        return super::cloudflare::measure_download(client, app, target).await;
    }
    let (connections, request_bytes) = match requested_download_mb {
        Some(_) => split_payload(mebibytes_to_bytes(sanitize_download_mb(
            requested_download_mb,
            target,
        ))),
        None => (TRANSFER_CONNECTIONS, mebibytes_to_bytes(target.max_download_mb)),
    };
    emit_progress(
        app,
        "download",
        24.0,
        0.0,
        format!("Downloading over {connections} parallel connection(s)..."),
    )?;

    let url = build_download_request_url(target, request_bytes);
    let run = TransferRun::start(
        app,
        "download",
        24.0,
        44.0,
        connections,
        requested_download_mb.is_none().then_some(AUTO_DOWNLOAD_BUDGET_BYTES),
    );
    try_join_all((0..connections).map(|_| download_connection(client, &url, &run))).await?;

    let measurement = run.measurement("Download test")?;
    emit_progress(
        app,
        "download",
        68.0,
        measurement.mbps,
        format!(
            "Download stage complete: {} MB over {connections} connection(s).",
            bytes_to_mebibytes(measurement.bytes_transferred),
        ),
    )?;

    Ok(measurement)
}

async fn download_connection(client: &Client, url: &str, run: &TransferRun) -> Result<(), String> {
    let mut first_request = true;
    loop {
        let response = match client
            .get(url)
            .timeout(TRANSFER_REQUEST_TIMEOUT)
            .send()
            .await
            .and_then(|response| response.error_for_status())
        {
            Ok(response) => response,
            // A refused repeat request (rate limit) ends the run with what was measured so far.
            Err(_) if !first_request => return Ok(run.finish()),
            Err(error) => return Err(describe_reqwest_error("Download test", &error)),
        };
        first_request = false;

        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|error| format!("Download stream failed: {error}"))?;
            if !run.record(chunk.len()) {
                return Ok(());
            }
        }
        if !run.request_done() {
            return Ok(());
        }
    }
}

/// Body of exactly `request_bytes` zero bytes.
pub(super) fn fixed_upload_body(request_bytes: usize) -> reqwest::Body {
    reqwest::Body::wrap_stream(stream::unfold(0usize, move |sent_bytes| async move {
        let next_chunk_len = (request_bytes - sent_bytes).min(UPLOAD_CHUNK_BYTES);
        (next_chunk_len > 0).then_some((
            Ok::<&'static [u8], std::io::Error>(&UPLOAD_CHUNK_BUFFER[..next_chunk_len]),
            sent_bytes + next_chunk_len,
        ))
    }))
}

/// Body of one upload request; it ends early when the run is over.
fn create_upload_body_stream(request_bytes: usize, run: Arc<TransferRun>) -> reqwest::Body {
    let chunk_stream = stream::unfold(0usize, move |sent_bytes| {
        let run = Arc::clone(&run);
        async move {
            if sent_bytes >= request_bytes {
                return None;
            }
            let next_chunk_len = (request_bytes - sent_bytes).min(UPLOAD_CHUNK_BYTES);
            run.record(next_chunk_len).then_some((
                Ok::<&'static [u8], std::io::Error>(&UPLOAD_CHUNK_BUFFER[..next_chunk_len]),
                sent_bytes + next_chunk_len,
            ))
        }
    });

    reqwest::Body::wrap_stream(chunk_stream)
}

/// `requested_upload_bytes` is set when the user chose a payload size; otherwise time ends the run.
pub(super) async fn measure_upload(
    client: &Client,
    app: Option<&AppHandle>,
    target: SpeedTestTarget,
    requested_upload_bytes: Option<usize>,
) -> Result<ThroughputMeasurement, String> {
    if requested_upload_bytes.is_none()
        && target.backend_kind == SpeedTestBackendKind::CloudflareAutoEdge
    {
        return super::cloudflare::measure_upload(client, app, target).await;
    }
    let (connections, request_bytes) = match requested_upload_bytes {
        Some(upload_bytes) => split_payload(upload_bytes),
        None => (TRANSFER_CONNECTIONS, target.max_upload_bytes),
    };
    emit_progress(
        app,
        "upload",
        72.0,
        0.0,
        format!("Uploading over {connections} parallel connection(s)..."),
    )?;

    let run = Arc::new(TransferRun::start(
        app,
        "upload",
        72.0,
        24.0,
        connections,
        requested_upload_bytes.is_none().then_some(AUTO_UPLOAD_BUDGET_BYTES),
    ));
    try_join_all((0..connections).map(|_| upload_connection(client, target, request_bytes, &run)))
        .await?;

    let measurement = run.measurement("Upload test")?;
    emit_progress(
        app,
        "upload",
        96.0,
        measurement.mbps,
        "Upload stage complete.".to_string(),
    )?;

    Ok(measurement)
}

async fn upload_connection(
    client: &Client,
    target: SpeedTestTarget,
    request_bytes: usize,
    run: &Arc<TransferRun>,
) -> Result<(), String> {
    let mut first_request = true;
    while !run.is_finished() {
        let body = create_upload_body_stream(request_bytes, Arc::clone(run));
        match build_upload_request(client, target, body, request_bytes, TRANSFER_REQUEST_TIMEOUT)
            .send()
            .await
            .and_then(|response| response.error_for_status())
        {
            Ok(_) => {}
            // A refused repeat request (rate limit) ends the run with what was measured so far.
            Err(_) if !first_request => return Ok(run.finish()),
            Err(error) => return Err(describe_reqwest_error("Upload test", &error)),
        }
        first_request = false;
        if !run.request_done() {
            break;
        }
    }
    Ok(())
}

pub(super) fn build_download_request_url(target: SpeedTestTarget, download_bytes: usize) -> String {
    match target.backend_kind {
        SpeedTestBackendKind::CloudflareAutoEdge => {
            format!("{}?bytes={download_bytes}", target.download_url)
        }
        SpeedTestBackendKind::LibreSpeedRegional => {
            format!(
                "{}?ckSize={}",
                target.download_url,
                bytes_to_mebibytes(download_bytes)
            )
        }
    }
}

// No Content-Length: the body is sent chunked so it can stop cleanly when time is up.
pub(super) fn build_upload_request(
    client: &Client,
    target: SpeedTestTarget,
    body: reqwest::Body,
    payload_len: usize,
    stage_timeout: Duration,
) -> reqwest::RequestBuilder {
    match target.backend_kind {
        SpeedTestBackendKind::CloudflareAutoEdge => client
            .post(format!("{}?bytes={payload_len}", target.upload_url))
            .timeout(stage_timeout)
            .body(body),
        SpeedTestBackendKind::LibreSpeedRegional => client
            .post(target.upload_url)
            .timeout(stage_timeout)
            .body(body),
    }
}

pub(super) fn sanitize_download_mb(value: Option<u32>, target: SpeedTestTarget) -> u32 {
    value
        .unwrap_or(target.default_download_mb)
        .clamp(target.min_download_mb, target.max_download_mb)
}

fn mebibytes_to_bytes(mebibytes: u32) -> usize {
    mebibytes as usize * MEBIBYTE
}

pub(super) fn resolve_upload_bytes(target: SpeedTestTarget, download_bytes: usize) -> usize {
    (download_bytes / 2)
        .max(target.min_upload_bytes)
        .min(target.max_upload_bytes)
}

pub(super) fn ensure_bytes_transferred(stage: &str, total_bytes: usize) -> Result<(), String> {
    if total_bytes == 0 {
        return Err(format!(
            "{stage} returned no payload bytes. Check connectivity and try again."
        ));
    }

    Ok(())
}

pub(super) fn bytes_to_mbps(total_bytes: usize, elapsed_seconds: f64) -> f64 {
    if total_bytes == 0 || elapsed_seconds <= 0.0 {
        return 0.0;
    }
    (total_bytes as f64 * 8.0) / elapsed_seconds / 1_000_000.0
}

pub(super) fn milliseconds_from_duration(duration: Duration) -> u64 {
    duration.as_millis().min(u64::MAX as u128) as u64
}

fn bytes_to_mebibytes(total_bytes: usize) -> usize {
    (total_bytes / MEBIBYTE).max(1)
}
