#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
#![cfg_attr(test, allow(dead_code))]

use std::io::ErrorKind;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const BROKER_STREAM_IO_TIMEOUT: Duration = Duration::from_secs(15);
/// The app installed next to the broker; only it may claim an installer handoff.
const APP_EXECUTABLE_NAME: &str = "SuperRoute.exe";

use super_route_pro_lib::repair_actions::{
    clear_profile_caches_blocking, remove_appx_for_target_blocking, run_machine_action_blocking,
};
use super_route_pro_lib::repair_ipc::{decode_message, encode_message};
use super_route_pro_lib::repair_protocol::{
    RepairCommandResult, RepairIpcRequest, RepairIpcResponse, RepairServiceHealth,
    RepairServiceRequest, RepairServiceResponse, UnlockRepairSessionResponse,
};
use super_route_pro_lib::repair_session::RepairSessionManager;

fn main() {
    if let Err(err) = run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let Some(mode) = args.next() else {
        return Err("Usage: SuperRouteRepairBroker --serve <port> <auth-token> <app-instance-id> <connection-id> <parent-process-id> | --handoff".to_string());
    };

    if mode == "--handoff" {
        return run_handoff();
    }
    if mode != "--serve" {
        return Err("Repair broker only supports --serve and --handoff modes.".to_string());
    }

    let port = args
        .next()
        .ok_or_else(|| "Missing repair host port.".to_string())?
        .parse::<u16>()
        .map_err(|_| "Repair host port must be a valid TCP port.".to_string())?;
    let auth_token = args
        .next()
        .ok_or_else(|| "Missing repair host auth token.".to_string())?;
    let app_instance_id = args
        .next()
        .ok_or_else(|| "Missing repair app instance id.".to_string())?;
    let connection_id = args
        .next()
        .ok_or_else(|| "Missing repair connection id.".to_string())?;
    let parent_process_id = args
        .next()
        .ok_or_else(|| "Missing launching app process id.".to_string())?
        .parse::<u32>()
        .map_err(|_| "Launching app process id must be a valid unsigned integer.".to_string())?;

    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|err| format!("Unable to bind elevated repair host on 127.0.0.1:{port}: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("Unable to set repair host listener to non-blocking mode: {err}"))?;
    let parent_process = ParentProcessMonitor::attach(parent_process_id)?;

    let mut session_manager = RepairSessionManager::new();
    session_manager.unlock(app_instance_id, connection_id);

    serve(listener, port, &auth_token, session_manager, Some(parent_process), None)
}

/// Installer mode: wait for the freshly installed app to claim this elevated session once.
fn run_handoff() -> Result<(), String> {
    use super_route_pro_lib::repair_handoff::{
        remove_handoff, write_handoff, RepairHandoff, HANDOFF_TTL,
    };

    let app_image = std::env::current_exe()
        .map_err(|err| format!("Unable to locate the repair broker executable: {err}"))?
        .with_file_name(APP_EXECUTABLE_NAME);
    let listener = TcpListener::bind(("127.0.0.1", 0))
        .map_err(|err| format!("Unable to bind the handoff repair host: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("Unable to set repair host listener to non-blocking mode: {err}"))?;
    let port = listener
        .local_addr()
        .map_err(|err| format!("Unable to read the handoff repair host port: {err}"))?
        .port();
    let auth_token = super_route_pro_lib::repair_session::generate_unlock_nonce();
    write_handoff(&RepairHandoff::new(port, auth_token.clone()))?;

    let result = serve(
        listener,
        port,
        &auth_token,
        RepairSessionManager::new(),
        None,
        Some(PendingHandoff {
            app_image,
            deadline: Instant::now() + HANDOFF_TTL,
        }),
    );
    remove_handoff();
    result
}

struct PendingHandoff {
    app_image: PathBuf,
    deadline: Instant,
}

/// Serve until the owning app exits, the session expires, or an unclaimed handoff times out.
/// `parent_process` is `None` only while a handoff is still waiting for its claim.
fn serve(
    listener: TcpListener,
    port: u16,
    auth_token: &str,
    mut session_manager: RepairSessionManager,
    mut parent_process: Option<ParentProcessMonitor>,
    handoff: Option<PendingHandoff>,
) -> Result<(), String> {
    use super_route_pro_lib::repair_handoff::{
        is_installed_app_image, process_image_path, remove_handoff, tcp_peer_process_id,
    };

    let mut owner_process_id: Option<u32> = None;
    let mut should_exit = false;
    while !should_exit {
        let (mut stream, peer) = match listener.accept() {
            Ok(connection) => connection,
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                let finished = match &parent_process {
                    // Exit when the app is gone or the session hit its time limit.
                    Some(parent) => !parent.is_running() || session_manager.status().locked,
                    None => handoff
                        .as_ref()
                        .is_none_or(|pending| Instant::now() >= pending.deadline),
                };
                if finished {
                    session_manager.lock();
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
                continue;
            }
            Err(err) => {
                return Err(format!("Repair host accept failed: {err}"));
            }
        };

        if let Some(pending) = &handoff {
            // The handoff token sat in a readable file, so the peer process is the real check:
            // only the installed app may claim, and afterwards only that same process may talk.
            let peer_process_id = tcp_peer_process_id(peer.port(), port);
            if parent_process.is_some() {
                if peer_process_id != owner_process_id {
                    continue;
                }
            } else {
                let Some(process_id) = peer_process_id.filter(|process_id| {
                    process_image_path(*process_id)
                        .is_some_and(|image| is_installed_app_image(&image, &pending.app_image))
                }) else {
                    continue;
                };
                let Ok(monitor) = ParentProcessMonitor::attach(process_id) else {
                    continue;
                };
                match handle_handoff_claim(&mut stream, auth_token, &mut session_manager) {
                    Ok(true) => {
                        parent_process = Some(monitor);
                        owner_process_id = Some(process_id);
                        remove_handoff();
                    }
                    Ok(false) => {}
                    Err(err) => eprintln!("Repair host handoff warning: {err}"),
                }
                continue;
            }
        }

        if let Err(err) = handle_connection(
            &mut stream,
            auth_token,
            &mut session_manager,
            port,
            &mut should_exit,
        ) {
            eprintln!("Repair host connection warning: {err}");
        }
    }

    Ok(())
}

/// Answers the first request of a handoff; true when it unlocked the session for the caller.
fn handle_handoff_claim(
    stream: &mut TcpStream,
    auth_token: &str,
    session_manager: &mut RepairSessionManager,
) -> Result<bool, String> {
    prepare_stream(stream)?;
    let request = read_request(stream)?;
    let (claimed, response) = match request.request {
        RepairServiceRequest::UnlockRepairSession(claim) if request.auth_token == auth_token => {
            session_manager.unlock(claim.app_instance_id, claim.connection_id);
            (
                true,
                RepairServiceResponse::UnlockRepairSession(UnlockRepairSessionResponse {
                    unlocked: true,
                    detail: None,
                }),
            )
        }
        other => (false, unauthorized_response(&other)),
    };
    write_response(stream, response)?;
    Ok(claimed)
}

fn prepare_stream(stream: &mut TcpStream) -> Result<(), String> {
    stream
        .set_nonblocking(false)
        .map_err(|err| format!("Unable to set repair host stream to blocking mode: {err}"))?;
    let _ = stream.set_read_timeout(Some(BROKER_STREAM_IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(BROKER_STREAM_IO_TIMEOUT));
    Ok(())
}

fn handle_connection(
    stream: &mut TcpStream,
    auth_token: &str,
    session_manager: &mut RepairSessionManager,
    port: u16,
    should_exit: &mut bool,
) -> Result<(), String> {
    prepare_stream(stream)?;

    let request = read_request(stream)?;
    let response = if request.auth_token != auth_token {
        unauthorized_response(&request.request)
    } else {
        handle_request(session_manager, port, request.request, should_exit)
    };
    write_response(stream, response)
}

fn write_response(stream: &mut TcpStream, response: RepairServiceResponse) -> Result<(), String> {
    let framed = encode_message(&RepairIpcResponse { response })?;
    stream
        .write_all(&framed)
        .map_err(|err| format!("Repair host response write failed: {err}"))?;
    stream
        .flush()
        .map_err(|err| format!("Repair host response flush failed: {err}"))?;
    Ok(())
}

fn read_request(stream: &mut std::net::TcpStream) -> Result<RepairIpcRequest, String> {
    let mut len_bytes = [0_u8; 4];
    stream
        .read_exact(&mut len_bytes)
        .map_err(|err| format!("Repair host request length read failed: {err}"))?;
    let payload_len = u32::from_le_bytes(len_bytes) as usize;

    let mut payload = vec![0_u8; payload_len];
    stream
        .read_exact(&mut payload)
        .map_err(|err| format!("Repair host request payload read failed: {err}"))?;

    let mut framed = len_bytes.to_vec();
    framed.extend(payload);
    decode_message(&framed)
}

fn unauthorized_response(request: &RepairServiceRequest) -> RepairServiceResponse {
    match request {
        RepairServiceRequest::GetServiceHealth => {
            RepairServiceResponse::ServiceHealth(RepairServiceHealth {
                connected: false,
                requires_unlock: true,
                detail: Some("Unauthorized repair host request.".to_string()),
            })
        }
        RepairServiceRequest::GetRepairSessionStatus
        | RepairServiceRequest::UnlockRepairSession(_)
        | RepairServiceRequest::LockRepairSession
        | RepairServiceRequest::Shutdown
        | RepairServiceRequest::RunMachineAction(_)
        | RepairServiceRequest::RunProfileCleanup(_)
        | RepairServiceRequest::RunAppxRemoval(_) => {
            RepairServiceResponse::RepairAction(RepairCommandResult {
                success: false,
                output: "Unauthorized repair host request.".to_string(),
                requires_unlock: true,
            })
        }
    }
}

fn handle_request(
    session_manager: &mut RepairSessionManager,
    port: u16,
    request: RepairServiceRequest,
    should_exit: &mut bool,
) -> RepairServiceResponse {
    match request {
        RepairServiceRequest::GetServiceHealth => {
            RepairServiceResponse::ServiceHealth(RepairServiceHealth {
                connected: true,
                requires_unlock: session_manager.status().locked,
                detail: Some(format!(
                    "Elevated repair host is active on 127.0.0.1:{port}."
                )),
            })
        }
        RepairServiceRequest::GetRepairSessionStatus => {
            RepairServiceResponse::RepairSessionStatus(session_manager.status())
        }
        RepairServiceRequest::UnlockRepairSession(request) => {
            RepairServiceResponse::UnlockRepairSession(
                session_manager.unlock_with_request(&request),
            )
        }
        RepairServiceRequest::LockRepairSession => {
            session_manager.lock();
            RepairServiceResponse::RepairSessionStatus(session_manager.status())
        }
        RepairServiceRequest::Shutdown => {
            session_manager.lock();
            *should_exit = true;
            RepairServiceResponse::RepairSessionStatus(session_manager.status())
        }
        RepairServiceRequest::RunMachineAction(action) => RepairServiceResponse::RepairAction(
            run_machine_action_blocking(&session_manager.status(), action)
                .unwrap_or_else(repair_action_error),
        ),
        RepairServiceRequest::RunProfileCleanup(request) => RepairServiceResponse::RepairAction(
            clear_profile_caches_blocking(&session_manager.status(), request)
                .unwrap_or_else(repair_action_error),
        ),
        RepairServiceRequest::RunAppxRemoval(request) => RepairServiceResponse::RepairAction(
            remove_appx_for_target_blocking(&session_manager.status(), request)
                .unwrap_or_else(repair_action_error),
        ),
    }
}

fn repair_action_error(err: String) -> RepairCommandResult {
    RepairCommandResult {
        success: false,
        output: err,
        requires_unlock: false,
    }
}

#[cfg(test)]
pub(crate) fn test_unauthorized_response(
    request: &RepairServiceRequest,
) -> RepairServiceResponse {
    unauthorized_response(request)
}

#[cfg(test)]
pub(crate) fn test_handle_request(
    session_manager: &mut RepairSessionManager,
    port: u16,
    request: RepairServiceRequest,
    should_exit: &mut bool,
) -> RepairServiceResponse {
    handle_request(session_manager, port, request, should_exit)
}

#[cfg(target_os = "windows")]
struct ParentProcessMonitor {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(target_os = "windows")]
impl ParentProcessMonitor {
    fn attach(parent_process_id: u32) -> Result<Self, String> {
        use windows_sys::Win32::Storage::FileSystem::SYNCHRONIZE;
        use windows_sys::Win32::System::Threading::OpenProcess;

        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, parent_process_id) };
        if handle.is_null() {
            return Err(format!(
                "Unable to monitor launching app process {parent_process_id}."
            ));
        }

        Ok(Self { handle })
    }

    fn is_running(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_TIMEOUT;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;

        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ParentProcessMonitor {
    fn drop(&mut self) {
        unsafe {
            let _ = windows_sys::Win32::Foundation::CloseHandle(self.handle);
        }
    }
}

#[cfg(not(target_os = "windows"))]
struct ParentProcessMonitor;

#[cfg(not(target_os = "windows"))]
impl ParentProcessMonitor {
    fn attach(_parent_process_id: u32) -> Result<Self, String> {
        Ok(Self)
    }

    fn is_running(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::{handle_connection, ParentProcessMonitor};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::process::Command;
    use std::thread;
    use super_route_pro_lib::repair_ipc::{decode_message, encode_message};
    use super_route_pro_lib::repair_protocol::{
        RepairIpcRequest, RepairIpcResponse, RepairServiceRequest, RepairServiceResponse,
    };
    use super_route_pro_lib::repair_session::RepairSessionManager;

    #[test]
    fn parent_process_monitor_treats_the_current_process_as_alive() {
        let monitor =
            ParentProcessMonitor::attach(std::process::id()).expect("current process should open");
        assert!(
            monitor.is_running(),
            "the broker should keep serving while the launching app is still alive"
        );
    }

    #[test]
    fn parent_process_monitor_detects_when_a_child_process_has_exited() {
        let mut child = Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("test child should spawn");
        let child_pid = child.id();
        let monitor = ParentProcessMonitor::attach(child_pid)
            .expect("exited child should still be observable via its process handle");
        let status = child.wait().expect("child should exit cleanly");
        assert!(status.success(), "test child should exit successfully");
        assert!(
            !monitor.is_running(),
            "the broker should self-terminate once the launching app process has exited"
        );
    }

    #[test]
    fn handoff_claim_unlocks_only_with_the_token_and_an_unlock_request() {
        use super::handle_handoff_claim;
        use super_route_pro_lib::repair_protocol::UnlockRepairSessionRequest;

        let attempt = |auth_token: &str, unlock: bool| {
            let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
            let port = listener.local_addr().expect("listener address").port();
            let mut client = TcpStream::connect(("127.0.0.1", port)).expect("client connects");
            let request = RepairIpcRequest {
                auth_token: auth_token.to_string(),
                request: if unlock {
                    RepairServiceRequest::UnlockRepairSession(UnlockRepairSessionRequest {
                        app_instance_id: "app-1".to_string(),
                        connection_id: "conn-1".to_string(),
                        nonce: auth_token.to_string(),
                        port,
                        parent_process_id: std::process::id(),
                    })
                } else {
                    RepairServiceRequest::GetServiceHealth
                },
            };
            client
                .write_all(&encode_message(&request).expect("request should encode"))
                .expect("request should write");

            let (mut stream, _) = listener.accept().expect("connection should be accepted");
            let mut session_manager = RepairSessionManager::new();
            let claimed = handle_handoff_claim(&mut stream, "handoff-token", &mut session_manager)
                .expect("claim should be answered");
            (claimed, session_manager.status().locked)
        };

        assert_eq!(attempt("handoff-token", true), (true, false));
        assert_eq!(attempt("wrong-token", true), (false, true));
        assert_eq!(attempt("handoff-token", false), (false, true));
    }

    #[test]
    fn broker_survives_empty_aborted_connection_and_serves_next_health_request() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
        listener
            .set_nonblocking(true)
            .expect("listener should enter nonblocking mode");
        let port = listener
            .local_addr()
            .expect("listener should have local addr")
            .port();

        let server = thread::spawn(move || {
            let mut session_manager = RepairSessionManager::new();
            session_manager.unlock("app-1".to_string(), "conn-1".to_string());
            let mut should_exit = false;
            let mut handled = 0;

            while handled < 2 {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let result = handle_connection(
                            &mut stream,
                            "secret-token",
                            &mut session_manager,
                            port,
                            &mut should_exit,
                        );
                        if handled == 0 {
                            assert!(
                                result.is_err(),
                                "empty aborted connection should return an error without crashing the loop"
                            );
                        } else {
                            assert!(
                                result.is_ok(),
                                "subsequent valid request should succeed: {result:?}"
                            );
                        }
                        handled += 1;
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(err) => panic!("unexpected accept error: {err}"),
                }
            }
        });

        // 1. Connect and immediately close without sending any bytes.
        let aborted = TcpStream::connect(("127.0.0.1", port)).expect("aborted client should connect");
        drop(aborted);

        // 2. Follow up with a valid GetServiceHealth request.
        let mut client =
            TcpStream::connect(("127.0.0.1", port)).expect("health client should connect");
        let request = RepairIpcRequest {
            auth_token: "secret-token".to_string(),
            request: RepairServiceRequest::GetServiceHealth,
        };
        let encoded = encode_message(&request).expect("request should encode");
        client.write_all(&encoded).expect("request should write");
        client.flush().expect("request should flush");

        let mut len_bytes = [0_u8; 4];
        client
            .read_exact(&mut len_bytes)
            .expect("response length should read");
        let payload_len = u32::from_le_bytes(len_bytes) as usize;
        let mut payload = vec![0_u8; payload_len];
        client
            .read_exact(&mut payload)
            .expect("response payload should read");
        let mut framed = len_bytes.to_vec();
        framed.extend(payload);

        let decoded: RepairIpcResponse = decode_message(&framed).expect("response should decode");
        match decoded.response {
            RepairServiceResponse::ServiceHealth(health) => {
                assert!(health.connected, "broker should remain connected and healthy");
            }
            other => panic!("expected ServiceHealth response, got: {other:?}"),
        }

        server.join().expect("server thread should finish cleanly");
    }
}
