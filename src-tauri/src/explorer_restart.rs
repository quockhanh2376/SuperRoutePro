//! Restart the Windows shell (taskbar, Start menu, desktop) of the signed-in user.
//!
//! Works for any account without elevation: the app runs in the user's own session and only
//! touches the `explorer.exe` processes of that session.

use crate::network::CommandResult;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

/// Command label the UI sends through `run_network_command`.
pub const RESTART_EXPLORER_COMMAND: &str = "restart explorer";
const SHELL_RETURN_WAIT: Duration = Duration::from_secs(6);
// Winlogon restarts the shell with the user's own token unless it exited with code 1
// (which is what `taskkill` and Task Manager use).
const SHELL_RESTART_EXIT_CODE: u32 = 2;

fn session_of(process_id: u32) -> Option<u32> {
    let mut session_id = 0u32;
    (unsafe { ProcessIdToSessionId(process_id, &mut session_id) } != 0).then_some(session_id)
}

/// Process ids of `explorer.exe` running in `session_id`.
fn explorer_process_ids(session_id: u32) -> Vec<u32> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return Vec::new();
    }
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    let mut process_ids = Vec::new();
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while has_entry {
        let name_length = entry
            .szExeFile
            .iter()
            .position(|unit| *unit == 0)
            .unwrap_or(entry.szExeFile.len());
        let name = String::from_utf16_lossy(&entry.szExeFile[..name_length]);
        if name.eq_ignore_ascii_case("explorer.exe")
            && session_of(entry.th32ProcessID) == Some(session_id)
        {
            process_ids.push(entry.th32ProcessID);
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    unsafe { CloseHandle(snapshot) };
    process_ids
}

fn terminate(process_id: u32) -> bool {
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, process_id) };
    if handle.is_null() {
        return false;
    }
    let terminated = unsafe { TerminateProcess(handle, SHELL_RESTART_EXIT_CODE) } != 0;
    unsafe { CloseHandle(handle) };
    terminated
}

pub fn restart_explorer_blocking() -> Result<CommandResult, String> {
    let session_id = session_of(std::process::id())
        .ok_or_else(|| "Unable to determine the current Windows session.".to_string())?;
    let before = explorer_process_ids(session_id);
    let stopped = before.iter().filter(|process_id| terminate(**process_id)).count();
    if stopped < before.len() {
        return Ok(CommandResult {
            success: false,
            output: format!(
                "Stopped {stopped} of {} Explorer process(es) in this session; access was denied for the rest.",
                before.len()
            ),
        });
    }

    let shell_is_back =
        |before: &[u32]| explorer_process_ids(session_id).iter().any(|id| !before.contains(id));
    let deadline = Instant::now() + SHELL_RETURN_WAIT;
    let mut returned = shell_is_back(&before);
    while !returned && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(250));
        returned = shell_is_back(&before);
    }

    // Windows did not bring the shell back (AutoRestartShell off, or it was not running).
    // Starting it from an elevated app would run the user's desktop elevated, so only do it
    // when this app runs with the user's normal token.
    let mut started_manually = false;
    if !returned && !crate::privilege::is_process_elevated().unwrap_or(true) {
        started_manually = std::process::Command::new("explorer.exe").spawn().is_ok();
        returned = started_manually;
    }

    Ok(CommandResult {
        success: returned,
        output: if !returned {
            "Explorer was stopped but did not start again. Press Ctrl+Shift+Esc, then File > Run new task > explorer.exe.".to_string()
        } else if started_manually {
            format!("Stopped {stopped} Explorer process(es) and started Explorer again.")
        } else {
            format!("Stopped {stopped} Explorer process(es); Windows restarted the shell.")
        },
    })
}

#[cfg(test)]
mod tests {
    use super::{explorer_process_ids, session_of};

    /// Manual check, it really restarts the desktop shell:
    /// `cargo test --lib restarts_the_real_shell -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn restarts_the_real_shell() {
        let session_id = session_of(std::process::id()).expect("current session should resolve");
        let before = explorer_process_ids(session_id);
        let result = super::restart_explorer_blocking().expect("restart should run");
        println!(
            "elevated={:?} before={before:?} after={:?} -> {}",
            crate::privilege::is_process_elevated(),
            explorer_process_ids(session_id),
            result.output
        );
        assert!(result.success, "{}", result.output);
    }

    #[test]
    fn current_session_is_known_and_lists_only_explorer_of_that_session() {
        let session_id = session_of(std::process::id()).expect("current session should resolve");
        for process_id in explorer_process_ids(session_id) {
            assert_eq!(session_of(process_id), Some(session_id));
        }
        // No interactive shell lives in a session id that does not exist.
        assert!(explorer_process_ids(u32::MAX - 1).is_empty());
    }
}
