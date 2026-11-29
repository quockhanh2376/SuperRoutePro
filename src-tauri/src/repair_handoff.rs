//! One-time handoff of the installer's elevation to the first app launch.
//!
//! The installer (already elevated) starts the repair broker with `--handoff`. The broker
//! writes a small file with its port and token, then waits a few minutes for the installed
//! app to claim the session. The file is not a secret: the broker only accepts a claim whose
//! TCP peer is the installed app executable.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long the broker waits for the app to claim the session after an install.
pub const HANDOFF_TTL: Duration = Duration::from_secs(5 * 60);
const HANDOFF_FILE_NAME: &str = "repair-handoff.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairHandoff {
    pub port: u16,
    pub token: String,
    pub created_at_unix: u64,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

impl RepairHandoff {
    pub fn new(port: u16, token: String) -> Self {
        Self {
            port,
            token,
            created_at_unix: unix_now(),
        }
    }

    /// A handoff is only usable while its broker can still be waiting.
    fn is_fresh_at(&self, now_unix: u64) -> bool {
        now_unix >= self.created_at_unix
            && now_unix - self.created_at_unix <= HANDOFF_TTL.as_secs()
    }
}

fn handoff_path() -> Result<PathBuf, String> {
    Ok(crate::route_persist::config_dir()?.join(HANDOFF_FILE_NAME))
}

pub fn write_handoff(handoff: &RepairHandoff) -> Result<(), String> {
    let path = handoff_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("Failed to create {}: {err}", dir.display()))?;
    }
    let json = serde_json::to_string(handoff).map_err(|err| err.to_string())?;
    std::fs::write(&path, json).map_err(|err| format!("Failed to write {}: {err}", path.display()))
}

/// The pending handoff, if a broker may still be waiting for it.
pub fn read_fresh_handoff() -> Option<RepairHandoff> {
    let content = std::fs::read_to_string(handoff_path().ok()?).ok()?;
    let handoff: RepairHandoff = serde_json::from_str(&content).ok()?;
    handoff.is_fresh_at(unix_now()).then_some(handoff)
}

pub fn remove_handoff() {
    if let Ok(path) = handoff_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// True when `image` is the app executable installed next to the broker.
pub fn is_installed_app_image(image: &Path, expected_app: &Path) -> bool {
    let normalize = |path: &Path| {
        path.to_string_lossy()
            .trim_start_matches(r"\\?\")
            .replace('/', "\\")
            .to_lowercase()
    };
    normalize(image) == normalize(expected_app)
}

/// Process that owns the client end of a loopback TCP connection to `server_port`.
pub fn tcp_peer_process_id(client_port: u16, server_port: u16) -> Option<u32> {
    use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    let mut size: u32 = 0;
    // u32 elements keep the buffer aligned for MIB_TCPTABLE_OWNER_PID.
    let mut buffer: Vec<u32> = Vec::new();
    let mut status = ERROR_INSUFFICIENT_BUFFER;
    for _ in 0..4 {
        status = unsafe {
            GetExtendedTcpTable(
                buffer.as_mut_ptr().cast(),
                &mut size,
                0,
                u32::from(AF_INET),
                TCP_TABLE_OWNER_PID_CONNECTIONS,
                0,
            )
        };
        if status != ERROR_INSUFFICIENT_BUFFER {
            break;
        }
        buffer.resize((size as usize).div_ceil(4), 0);
    }
    if status != NO_ERROR || buffer.is_empty() {
        return None;
    }

    // SAFETY: on success the buffer holds `dwNumEntries` rows written by the API.
    let rows = unsafe {
        let table = buffer.as_ptr() as *const MIB_TCPTABLE_OWNER_PID;
        std::slice::from_raw_parts(
            (*table).table.as_ptr() as *const MIB_TCPROW_OWNER_PID,
            (*table).dwNumEntries as usize,
        )
    };
    // Ports sit in the low 16 bits in network byte order.
    let port_of = |raw: u32| u16::from_be(raw as u16);
    rows.iter()
        .find(|row| port_of(row.dwLocalPort) == client_port && port_of(row.dwRemotePort) == server_port)
        .map(|row| row.dwOwningPid)
}

/// Full path of a running process's executable.
pub fn process_image_path(process_id: u32) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id) };
    if handle.is_null() {
        return None;
    }
    let mut buffer = [0u16; 1024];
    let mut length = buffer.len() as u32;
    let ok = unsafe { QueryFullProcessImageNameW(handle, 0, buffer.as_mut_ptr(), &mut length) };
    unsafe { CloseHandle(handle) };
    (ok != 0).then(|| PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize])))
}

#[cfg(test)]
mod tests {
    use super::{
        is_installed_app_image, process_image_path, tcp_peer_process_id, RepairHandoff, HANDOFF_TTL,
    };
    use std::net::{TcpListener, TcpStream};
    use std::path::Path;

    #[test]
    fn handoff_is_only_fresh_within_its_ttl() {
        let handoff = RepairHandoff {
            port: 50000,
            token: "token".to_string(),
            created_at_unix: 1_000,
        };
        assert!(handoff.is_fresh_at(1_000));
        assert!(handoff.is_fresh_at(1_000 + HANDOFF_TTL.as_secs()));
        assert!(!handoff.is_fresh_at(1_001 + HANDOFF_TTL.as_secs()));
        assert!(!handoff.is_fresh_at(999), "a timestamp from the future is not trusted");
    }

    #[test]
    fn installed_app_image_match_ignores_case_and_path_prefix() {
        let expected = Path::new(r"C:\Program Files\Super Route Pro\SuperRoute.exe");
        assert!(is_installed_app_image(
            Path::new(r"\\?\c:\program files\super route pro\superroute.exe"),
            expected
        ));
        assert!(!is_installed_app_image(
            Path::new(r"C:\Users\demo\Downloads\SuperRoute.exe"),
            expected
        ));
    }

    #[test]
    fn tcp_peer_lookup_finds_the_connecting_process() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("listener should bind");
        let server_port = listener.local_addr().expect("listener address").port();
        let client = TcpStream::connect(("127.0.0.1", server_port)).expect("client should connect");
        let (_accepted, peer) = listener.accept().expect("connection should be accepted");

        let process_id = tcp_peer_process_id(peer.port(), server_port)
            .expect("the client end of the connection should be listed");
        assert_eq!(process_id, std::process::id());

        let image = process_image_path(process_id).expect("own image path should resolve");
        let current = std::env::current_exe().expect("current exe");
        assert!(is_installed_app_image(&image, &current));
        drop(client);
    }
}
