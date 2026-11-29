//! Cloudflare's own measurement method (github.com/cloudflare/speedtest): sequential requests of
//! growing size, no further sizes once a request takes a second, 90th percentile reported.
//! Their servers publish no allowance for other clients and answered a saturating multi-connection
//! run with HTTP 429 for an hour, so Cloudflare targets are measured the way Cloudflare does it.

use super::transfer::{
    build_download_request_url, build_upload_request, bytes_to_mbps, ensure_bytes_transferred,
    fixed_upload_body, milliseconds_from_duration, ThroughputMeasurement,
};
use super::{describe_reqwest_error, emit_progress};
use crate::speed_test_targets::SpeedTestTarget;
use futures_util::StreamExt;
use reqwest::Client;
use std::future::Future;
use std::time::{Duration, Instant};
use tauri::AppHandle;

/// (bytes per request, number of requests), in the order they run.
// The official ladder continues to 100 MB and 250 MB, but requests of 100 MB and more are
// answered with 403 for this client.
const DOWNLOAD_SETS: [(usize, usize); 5] = [
    (100_000, 10),
    (1_000_000, 8),
    (10_000_000, 6),
    (25_000_000, 4),
    (50_000_000, 3),
];
const UPLOAD_SETS: [(usize, usize); 5] = [
    (100_000, 8),
    (1_000_000, 6),
    (10_000_000, 4),
    (25_000_000, 4),
    (50_000_000, 3),
];
/// Once a request takes this long, larger sizes add load without adding accuracy.
pub(super) const FINISH_REQUEST_DURATION: Duration = Duration::from_secs(1);
/// Shorter requests are mostly latency and are left out of the result.
const MIN_REQUEST_DURATION: Duration = Duration::from_millis(10);
const BANDWIDTH_PERCENTILE: f64 = 0.9;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(40);

/// Nearest-rank percentile; `None` for no samples.
pub(super) fn percentile(samples: &[f64], fraction: f64) -> Option<f64> {
    let mut sorted = samples.to_vec();
    sorted.sort_by(f64::total_cmp);
    let rank = (fraction * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.saturating_sub(1)).copied()
}

/// Sizes to run given how long the slowest request of each finished set took.
pub(super) fn should_escalate(slowest_request: Duration) -> bool {
    slowest_request < FINISH_REQUEST_DURATION
}

async fn run_ladder<F, Fut>(
    app: Option<&AppHandle>,
    stage: &'static str,
    stage_label: &str,
    percent_base: f64,
    percent_span: f64,
    sets: &[(usize, usize)],
    mut request: F,
) -> Result<ThroughputMeasurement, String>
where
    F: FnMut(usize) -> Fut,
    Fut: Future<Output = Result<Duration, String>>,
{
    let started = Instant::now();
    let mut samples: Vec<f64> = Vec::new();
    let mut total_bytes = 0usize;

    for (index, (bytes, count)) in sets.iter().enumerate() {
        let mut slowest_request = Duration::ZERO;
        for _ in 0..*count {
            // A refusal mid-ladder (rate limit) fails the test: the small files measured so far
            // would report a fast link as slow.
            let duration = request(*bytes).await?;
            total_bytes += bytes;
            slowest_request = slowest_request.max(duration);
            if duration >= MIN_REQUEST_DURATION {
                samples.push(bytes_to_mbps(*bytes, duration.as_secs_f64()));
            }
        }

        emit_progress(
            app,
            stage,
            percent_base + percent_span * (index + 1) as f64 / sets.len() as f64,
            percentile(&samples, BANDWIDTH_PERCENTILE).unwrap_or(0.0),
            format!(
                "Measured {stage} with {count} request(s) of {:.1} MB.",
                *bytes as f64 / 1_000_000.0
            ),
        )?;
        if !should_escalate(slowest_request) {
            break;
        }
    }

    ensure_bytes_transferred(stage_label, total_bytes)?;
    let elapsed = started.elapsed();
    Ok(ThroughputMeasurement {
        mbps: percentile(&samples, BANDWIDTH_PERCENTILE)
            .unwrap_or_else(|| bytes_to_mbps(total_bytes, elapsed.as_secs_f64().max(0.001))),
        bytes_transferred: total_bytes,
        elapsed_ms: milliseconds_from_duration(elapsed),
    })
}

pub(super) async fn measure_download(
    client: &Client,
    app: Option<&AppHandle>,
    target: SpeedTestTarget,
) -> Result<ThroughputMeasurement, String> {
    emit_progress(
        app,
        "download",
        24.0,
        0.0,
        "Downloading test files of increasing size...".to_string(),
    )?;
    run_ladder(app, "download", "Download test", 24.0, 44.0, &DOWNLOAD_SETS, |bytes| async move {
        let started = Instant::now();
        let response = client
            .get(build_download_request_url(target, bytes))
            .timeout(REQUEST_TIMEOUT)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|error| describe_reqwest_error("Download test", &error))?;
        let mut chunks = response.bytes_stream();
        while let Some(chunk) = chunks.next().await {
            chunk.map_err(|error| format!("Download stream failed: {error}"))?;
        }
        Ok(started.elapsed())
    })
    .await
}

pub(super) async fn measure_upload(
    client: &Client,
    app: Option<&AppHandle>,
    target: SpeedTestTarget,
) -> Result<ThroughputMeasurement, String> {
    emit_progress(
        app,
        "upload",
        72.0,
        0.0,
        "Uploading test files of increasing size...".to_string(),
    )?;
    run_ladder(app, "upload", "Upload test", 72.0, 24.0, &UPLOAD_SETS, |bytes| async move {
        let started = Instant::now();
        build_upload_request(client, target, fixed_upload_body(bytes), bytes, REQUEST_TIMEOUT)
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|error| describe_reqwest_error("Upload test", &error))?;
        Ok(started.elapsed())
    })
    .await
}
