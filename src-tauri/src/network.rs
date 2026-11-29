use crate::bloatware_catalog::BLOATWARE_CANDIDATES;
use crate::connectivity_probe;
use crate::process_exec::{
    run_cmd_blocking, run_powershell, run_process_blocking, DEFAULT_CMD_TIMEOUT_SECS,
    NETWORK_COMMAND_TIMEOUT_SECS,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::process::Output;
use std::time::{Duration, Instant};

const ALLOWED_NETWORK_COMMAND_PREFIXES: [&str; 12] = [
    "ipconfig",
    "ipconfig /displaydns",
    "powercfg /batteryreport",
    "tracert",
    "nslookup",
    "netsh wlan show interface",
    "netsh winhttp reset proxy",
    "netsh int ip reset",
    "netsh winsock reset",
    "netsh interface ip delete arpcache",
    "netsh interface set interface",
    "netsh advfirewall reset",
];

const DHCP_RENEW_COMMAND_LABEL: &str = "ipconfig /release && ipconfig /renew";

// ======================== DATA TYPES ========================

#[derive(Debug, Serialize, Deserialize)]
pub struct CommandResult {
    pub success: bool,
    pub output: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct BloatwareItem {
    pub package_name: String,
    pub label: String,
    pub installed: bool,
}

// ======================== HELPERS ========================

fn collect_process_output(output: &Output) -> String {
    crate::process_exec::collect_output(output)
}

fn command_result_from_outputs(
    outputs: &[&Output],
    success: bool,
    success_fallback: &str,
    failure_fallback: &str,
) -> CommandResult {
    let combined_output = outputs
        .iter()
        .map(|output| collect_process_output(output))
        .filter(|output| !output.is_empty())
        .collect::<Vec<_>>()
        .join("\n");

    CommandResult {
        success,
        output: if combined_output.is_empty() {
            if success {
                success_fallback.to_string()
            } else {
                failure_fallback.to_string()
            }
        } else {
            combined_output
        },
    }
}

fn dhcp_timeout_message(total_timeout: Duration) -> String {
    format!(
        "Command timed out after {}s: {}",
        total_timeout.as_secs(),
        DHCP_RENEW_COMMAND_LABEL
    )
}

fn remaining_dhcp_timeout(started: Instant, total_timeout: Duration) -> Result<Duration, String> {
    total_timeout
        .checked_sub(started.elapsed())
        .filter(|timeout| !timeout.is_zero())
        .ok_or_else(|| dhcp_timeout_message(total_timeout))
}

fn normalize_dhcp_timeout_error(err: String, total_timeout: Duration) -> String {
    if err.starts_with("Command timed out after") {
        dhcp_timeout_message(total_timeout)
    } else {
        err
    }
}

fn adapter_enable_fallbacks(enabled: bool) -> (&'static str, &'static str) {
    if enabled {
        ("Adapter enabled.", "Adapter enable failed.")
    } else {
        ("Adapter disabled.", "Adapter disable failed.")
    }
}

pub fn add_route_blocking(
    destination: String,
    mask: String,
    gateway: String,
    metric: String,
    interface_index: Option<String>,
) -> Result<CommandResult, String> {
    add_route_blocking_with_persistence(
        destination,
        mask,
        gateway,
        metric,
        interface_index,
        true,
        true,
    )
}

pub(crate) fn add_route_blocking_with_persistence(
    destination: String,
    mask: String,
    gateway: String,
    metric: String,
    interface_index: Option<String>,
    persistent: bool,
    validate_gateway: bool,
) -> Result<CommandResult, String> {
    let routes = read_current_routes()?;
    if has_matching_connected_route(&routes, &destination, &mask, interface_index.as_deref()) {
        return Ok(CommandResult {
            success: false,
            output: format!(
                "Route not added: {destination}/{mask} is an OS-managed connected/on-link route. Use a more-specific route or choose a remote destination prefix."
            ),
        });
    }

    if validate_gateway {
        if let Err(reason) =
            validate_gateway_on_connected_subnet(&routes, &gateway, interface_index.as_deref())
        {
            return Ok(CommandResult {
                success: false,
                output: reason,
            });
        }
    }

    let delete_args =
        build_scoped_route_delete_args(&destination, &mask, &gateway, interface_index.as_deref());
    let delete_arg_refs: Vec<&str> = delete_args.iter().map(String::as_str).collect();
    let _ = run_cmd_blocking(
        "route",
        &delete_arg_refs,
        Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
    );

    let mut args = Vec::new();
    if persistent {
        args.push("-p");
    }
    args.extend([
        "add",
        &destination,
        "mask",
        &mask,
        &gateway,
        "metric",
        &metric,
    ]);

    let if_idx;
    if let Some(ref idx) = interface_index {
        if !idx.is_empty() {
            if_idx = idx.clone();
            args.push("if");
            args.push(&if_idx);
        }
    }

    let result = run_cmd_blocking(
        "route",
        &args,
        Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
    )?;

    Ok(CommandResult {
        success: true,
        output: result,
    })
}

fn is_on_link_gateway(gateway: &str) -> bool {
    matches!(
        gateway.trim().to_ascii_lowercase().as_str(),
        "on-link" | "0.0.0.0"
    )
}

fn read_current_routes() -> Result<Vec<crate::network_snapshot::RouteEntry>, String> {
    crate::network_snapshot::get_routing_table_blocking()
}

fn parse_contiguous_mask_prefix(mask: std::net::Ipv4Addr) -> Option<u32> {
    let bits = u32::from(mask);
    let prefix = bits.leading_ones();
    let expected = if prefix == 0 {
        0
    } else {
        !0u32 << (32 - prefix)
    };
    if bits == expected && (1..=31).contains(&prefix) {
        Some(prefix)
    } else {
        None
    }
}

fn validate_gateway_on_connected_subnet(
    routes: &[crate::network_snapshot::RouteEntry],
    gateway: &str,
    interface_index: Option<&str>,
) -> Result<(), String> {
    let trimmed_gw = gateway.trim();
    if is_on_link_gateway(trimmed_gw) {
        return Ok(());
    }

    let gw_ip = trimmed_gw
        .parse::<std::net::Ipv4Addr>()
        .map_err(|_| format!("Route not added: gateway '{trimmed_gw}' is not a valid IPv4 address."))?;
    let gw_bits = u32::from(gw_ip);
    let selected_if = interface_index.map(str::trim).filter(|idx| !idx.is_empty());

    let mut candidate_subnets: Vec<String> = Vec::new();
    for route in routes {
        if !is_on_link_gateway(&route.gateway) {
            continue;
        }
        if let Some(target_if) = selected_if {
            if route.interface_index.trim() != target_if {
                continue;
            }
        }
        if route.destination == "0.0.0.0" || route.netmask == "255.255.255.255" {
            continue;
        }

        let Ok(dest_ip) = route.destination.trim().parse::<std::net::Ipv4Addr>() else {
            continue;
        };
        if dest_ip.is_loopback() || dest_ip.is_multicast() || dest_ip.is_broadcast() {
            continue;
        }
        let Ok(mask_ip) = route.netmask.trim().parse::<std::net::Ipv4Addr>() else {
            continue;
        };
        let Some(prefix) = parse_contiguous_mask_prefix(mask_ip) else {
            continue;
        };

        let mask_bits = u32::from(mask_ip);
        let network_bits = u32::from(dest_ip) & mask_bits;
        if (gw_bits & mask_bits) == network_bits {
            return Ok(());
        }

        let subnet_label = format!("{}/{prefix}", std::net::Ipv4Addr::from(network_bits));
        if !candidate_subnets.contains(&subnet_label) {
            candidate_subnets.push(subnet_label);
        }
    }

    candidate_subnets.sort();
    let subnets_text = if candidate_subnets.is_empty() {
        "none found".to_string()
    } else {
        candidate_subnets.join(", ")
    };

    match selected_if {
        Some(target_if) => Err(format!(
            "Route not added: gateway {trimmed_gw} is not in any connected subnet of interface #{target_if} ({subnets_text}). Select the matching adapter or use a gateway within its subnet."
        )),
        None => Err(format!(
            "Route not added: gateway {trimmed_gw} is not in any connected subnet of any interface ({subnets_text})."
        )),
    }
}

fn has_matching_connected_route(
    routes: &[crate::network_snapshot::RouteEntry],
    destination: &str,
    mask: &str,
    interface_index: Option<&str>,
) -> bool {
    routes.iter().any(|route| {
        if route.destination != destination
            || route.netmask != mask
            || !is_on_link_gateway(&route.gateway)
        {
            return false;
        }

        match interface_index.filter(|index| !index.is_empty()) {
            Some(index) => route.interface_index.is_empty() || route.interface_index == index,
            None => true,
        }
    })
}

fn build_scoped_route_delete_args(
    destination: &str,
    mask: &str,
    gateway: &str,
    interface_index: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "delete".to_string(),
        destination.to_string(),
        "mask".to_string(),
        mask.to_string(),
        gateway.to_string(),
    ];

    if let Some(index) = interface_index.filter(|index| !index.is_empty()) {
        args.push("if".to_string());
        args.push(index.to_string());
    }

    args
}

/// Add a persistent route
#[tauri::command]
pub async fn add_route(
    destination: String,
    mask: String,
    gateway: String,
    metric: String,
    interface_index: Option<String>,
) -> Result<CommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        add_route_blocking(destination, mask, gateway, metric, interface_index)
    })
    .await
    .map_err(|err| format!("Route add task join error: {err}"))?
}

/// Delete a route
pub fn delete_route_blocking(destination: String, mask: String) -> Result<CommandResult, String> {
    let routes = read_current_routes()?;
    if has_matching_connected_route(&routes, &destination, &mask, None) {
        return Ok(CommandResult {
            success: false,
            output: format!(
                "Route not deleted: {destination}/{mask} is an OS-managed connected/on-link route."
            ),
        });
    }

    let result = run_cmd_blocking(
        "route",
        &["delete", &destination, "mask", &mask],
        Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
    )?;
    Ok(CommandResult {
        success: true,
        output: result,
    })
}

#[tauri::command]
pub async fn delete_route(destination: String, mask: String) -> Result<CommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || delete_route_blocking(destination, mask))
        .await
        .map_err(|err| format!("Route delete task join error: {err}"))?
}

/// Flush all routes
pub fn flush_routes_blocking() -> Result<CommandResult, String> {
    let result = run_cmd_blocking(
        "route",
        &["-f"],
        Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
    )?;
    Ok(CommandResult {
        success: true,
        output: result,
    })
}

#[tauri::command]
pub async fn flush_routes() -> Result<CommandResult, String> {
    tauri::async_runtime::spawn_blocking(flush_routes_blocking)
        .await
        .map_err(|err| format!("Route flush task join error: {err}"))?
}

pub fn set_default_gateway_blocking(
    gateway: String,
    interface_index: String,
) -> Result<CommandResult, String> {
    let target_interface_index = interface_index
        .trim()
        .parse::<u32>()
        .map_err(|_| "Invalid interface index".to_string())?;
    let interface_index = target_interface_index.to_string();

    let output_lines = crate::route_apply::apply_default_gateway_with_rollback(
        &gateway,
        "1",
        &interface_index,
        read_current_routes,
        crate::route_apply::clear_default_routes,
        |gw, metric, if_idx| {
            run_cmd_blocking(
                "route",
                &[
                    "-p", "add", "0.0.0.0", "mask", "0.0.0.0", gw, "metric", metric, "if", if_idx,
                ],
                Duration::from_secs(DEFAULT_CMD_TIMEOUT_SECS),
            )
        },
        |saved| crate::route_apply::restore_saved_default_route(saved, true),
    )?;

    Ok(CommandResult {
        success: true,
        output: output_lines
            .into_iter()
            .map(|line| line.trim().to_string())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
    })
}

/// Set a NIC as default internet gateway
#[tauri::command]
pub async fn set_default_gateway(
    gateway: String,
    interface_index: String,
) -> Result<CommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || {
        set_default_gateway_blocking(gateway, interface_index)
    })
    .await
    .map_err(|err| format!("Default gateway task join error: {err}"))?
}

fn run_typed_network_command(
    program: &str,
    args: &[&str],
    timeout: Duration,
    success_fallback: &str,
    failure_fallback: &str,
) -> Result<CommandResult, String> {
    let output = run_process_blocking(program, args, timeout)?;
    Ok(command_result_from_outputs(
        &[&output],
        output.status.success(),
        success_fallback,
        failure_fallback,
    ))
}

pub fn flush_dns_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "ipconfig",
        &["/flushdns"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "DNS cache flushed.",
        "DNS flush failed.",
    )
}

pub fn clear_arp_cache_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "netsh",
        &["interface", "ip", "delete", "arpcache"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "ARP cache cleared.",
        "ARP cache clear failed.",
    )
}

pub fn reset_tcp_ip_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "netsh",
        &["int", "ip", "reset"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "TCP/IP stack reset.",
        "TCP/IP reset failed.",
    )
}

pub fn reset_winsock_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "netsh",
        &["winsock", "reset"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "Winsock reset completed.",
        "Winsock reset failed.",
    )
}

pub fn reset_firewall_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "netsh",
        &["advfirewall", "reset"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "Firewall reset completed.",
        "Firewall reset failed.",
    )
}

pub fn reset_winhttp_proxy_blocking() -> Result<CommandResult, String> {
    run_typed_network_command(
        "netsh",
        &["winhttp", "reset", "proxy"],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        "WinHTTP proxy reset completed.",
        "WinHTTP proxy reset failed.",
    )
}

pub fn set_adapter_enabled_blocking(
    interface_name: &str,
    enabled: bool,
) -> Result<CommandResult, String> {
    let name_arg = format!(r#"name="{}""#, interface_name);
    let (success_fallback, failure_fallback) = adapter_enable_fallbacks(enabled);
    let admin_arg = if enabled {
        "admin=enabled"
    } else {
        "admin=disabled"
    };

    run_typed_network_command(
        "netsh",
        &["interface", "set", "interface", &name_arg, admin_arg],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
        success_fallback,
        failure_fallback,
    )
}

fn validate_network_command(command: &str) -> Result<(), String> {
    let trimmed = command.trim();
    let cmd_lower = trimmed.to_ascii_lowercase();
    let has_shell_metacharacters = contains_disallowed_shell_metacharacters(trimmed);

    if trimmed.is_empty() || has_shell_metacharacters {
        return Err("Command not allowed".to_string());
    }

    if ALLOWED_NETWORK_COMMAND_PREFIXES
        .iter()
        .any(|prefix| cmd_lower.starts_with(prefix))
    {
        Ok(())
    } else {
        Err("Command not allowed".to_string())
    }
}

fn contains_disallowed_shell_metacharacters(command: &str) -> bool {
    let mut in_double_quotes = false;

    for ch in command.chars() {
        match ch {
            '"' => in_double_quotes = !in_double_quotes,
            '&' | '|' | '>' | '<' | '^' | '%' | '\r' | '\n' => return true,
            '(' | ')' if !in_double_quotes => return true,
            _ => {}
        }
    }

    in_double_quotes
}

pub fn run_network_command_blocking(command: String) -> Result<CommandResult, String> {
    // Not a shell command: handled in-process so it works for standard users without PowerShell.
    if command.trim() == crate::explorer_restart::RESTART_EXPLORER_COMMAND {
        return crate::explorer_restart::restart_explorer_blocking();
    }
    validate_network_command(&command)?;
    let trimmed_command = command.trim().to_string();

    let output = run_process_blocking(
        "cmd",
        &["/C", &trimmed_command],
        Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS),
    )?;

    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();

    Ok(CommandResult {
        success: output.status.success(),
        output: if stdout.is_empty() { stderr } else { stdout },
    })
}

pub fn renew_dhcp_lease_blocking() -> Result<CommandResult, String> {
    let total_timeout = Duration::from_secs(NETWORK_COMMAND_TIMEOUT_SECS);
    let started = Instant::now();

    let release_output = run_process_blocking("ipconfig", &["/release"], total_timeout)
        .map_err(|err| normalize_dhcp_timeout_error(err, total_timeout))?;

    if !release_output.status.success() {
        return Ok(command_result_from_outputs(
            &[&release_output],
            false,
            "DHCP lease renewed.",
            "DHCP lease release failed.",
        ));
    }

    let renew_timeout = remaining_dhcp_timeout(started, total_timeout)?;
    let renew_output = run_process_blocking("ipconfig", &["/renew"], renew_timeout)
        .map_err(|err| normalize_dhcp_timeout_error(err, total_timeout))?;

    Ok(command_result_from_outputs(
        &[&release_output, &renew_output],
        renew_output.status.success(),
        "DHCP lease renewed.",
        "DHCP lease renew failed.",
    ))
}

/// Run a network fix command (flush DNS, renew IP, etc.)
#[tauri::command]
pub async fn run_network_command(command: String) -> Result<CommandResult, String> {
    tauri::async_runtime::spawn_blocking(move || run_network_command_blocking(command))
        .await
        .map_err(|err| format!("Network command task join error: {err}"))?
}

/// Test TCP port connectivity (replaces PowerShell Test-NetConnection)
#[tauri::command]
pub async fn test_tcp_port(host: String, port: u16) -> Result<CommandResult, String> {
    use std::net::{TcpStream, ToSocketAddrs};

    let h = host.clone();
    let p = port;
    tauri::async_runtime::spawn_blocking(move || {
        let addr_str = format!("{}:{}", h, p);
        let start = Instant::now();

        // Resolve DNS
        let addrs: Vec<_> = match addr_str.to_socket_addrs() {
            Ok(a) => a.collect(),
            Err(e) => {
                return Ok(CommandResult {
                    success: false,
                    output: format!(
                        "ComputerName     : {}\nRemotePort       : {}\nTcpTestSucceeded : False\nError            : DNS resolution failed: {}",
                        h, p, e
                    ),
                });
            }
        };

        if addrs.is_empty() {
            return Ok(CommandResult {
                success: false,
                output: format!(
                    "ComputerName     : {}\nRemotePort       : {}\nTcpTestSucceeded : False\nError            : No addresses resolved",
                    h, p
                ),
            });
        }

        let target = addrs[0];
        let timeout = Duration::from_secs(5);
        let result = TcpStream::connect_timeout(&target, timeout);
        let elapsed = start.elapsed().as_millis();

        match result {
            Ok(_stream) => Ok(CommandResult {
                success: true,
                output: format!(
                    "ComputerName     : {}\nRemoteAddress    : {}\nRemotePort       : {}\nTcpTestSucceeded : True\nLatency(ms)      : {}",
                    h, target.ip(), p, elapsed
                ),
            }),
            Err(e) => Ok(CommandResult {
                success: false,
                output: format!(
                    "ComputerName     : {}\nRemoteAddress    : {}\nRemotePort       : {}\nTcpTestSucceeded : False\nLatency(ms)      : {}\nError            : {}",
                    h, target.ip(), p, elapsed, e
                ),
            }),
        }
    })
    .await
    .map_err(|e| format!("TCP port test join error: {e}"))?
}

/// "Microsoft.BingWeather_4.53.1_x64__8wekyb3d8bbwe" -> "microsoft.bingweather"
fn appx_name_from_full_name(package_full_name: &str) -> String {
    package_full_name
        .split('_')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn list_registry_subkey_names(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
) -> Vec<String> {
    use windows_sys::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, KEY_READ,
    };

    let subkey_wide: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut names = Vec::new();
    unsafe {
        let mut hkey: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(root, subkey_wide.as_ptr(), 0, KEY_READ, &mut hkey) != 0 {
            return names;
        }

        // Registry key names are at most 255 characters.
        let mut name_buf = [0u16; 256];
        for index in 0.. {
            let mut name_len = name_buf.len() as u32;
            let status = RegEnumKeyExW(
                hkey,
                index,
                name_buf.as_mut_ptr(),
                &mut name_len,
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if status != 0 {
                break;
            }
            names.push(String::from_utf16_lossy(&name_buf[..name_len as usize]));
        }
        RegCloseKey(hkey);
    }
    names
}

/// Installed + provisioned Appx package names (lowercase), read from the package
/// repository in the registry: current user, all users, and provisioned packages.
/// shortcut: these keys are not a documented API, so an empty result falls back to PowerShell.
fn installed_appx_names_from_registry() -> HashSet<String> {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    [
        (
            HKEY_CURRENT_USER,
            r"Software\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\Repository\Packages",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Classes\Local Settings\Software\Microsoft\Windows\CurrentVersion\AppModel\PackageRepository\Packages",
        ),
        (
            HKEY_LOCAL_MACHINE,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Appx\AppxAllUserStore\Applications",
        ),
    ]
    .into_iter()
    .flat_map(|(root, subkey)| list_registry_subkey_names(root, subkey))
    .map(|full_name| appx_name_from_full_name(&full_name))
    .filter(|name| !name.is_empty())
    .collect()
}

async fn installed_appx_names_from_powershell() -> Result<HashSet<String>, String> {
    let ps_script = r#"
        $names = @()
        try {
            $names += Get-AppxPackage -AllUsers -ErrorAction Stop | Select-Object -ExpandProperty Name
        } catch {
            $names += Get-AppxPackage -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Name
        }
        try {
            $names += Get-AppxProvisionedPackage -Online -ErrorAction Stop | Select-Object -ExpandProperty DisplayName
        } catch {}
        $names |
            Where-Object { $_ -and $_.Trim().Length -gt 0 } |
            ForEach-Object { $_.ToLowerInvariant() } |
            Sort-Object -Unique |
            ConvertTo-Json -Compress
    "#;

    let output = run_powershell(ps_script).await?;
    let mut installed = HashSet::new();
    let parsed = serde_json::from_str::<serde_json::Value>(output.trim())
        .unwrap_or(serde_json::Value::Array(vec![]));

    match parsed {
        serde_json::Value::Array(arr) => {
            for item in arr {
                if let Some(name) = item.as_str() {
                    installed.insert(name.to_lowercase());
                }
            }
        }
        serde_json::Value::String(single_name) => {
            installed.insert(single_name.to_lowercase());
        }
        _ => {}
    }
    Ok(installed)
}

/// Get bloatware candidates and installation status
#[tauri::command]
pub async fn get_bloatware_candidates() -> Result<Vec<BloatwareItem>, String> {
    let mut installed = installed_appx_names_from_registry();
    if installed.is_empty() {
        installed = installed_appx_names_from_powershell().await?;
    }

    let mut items: Vec<BloatwareItem> = BLOATWARE_CANDIDATES
        .iter()
        .map(|(package_name, label)| BloatwareItem {
            package_name: (*package_name).to_string(),
            label: (*label).to_string(),
            installed: installed.contains(&package_name.to_lowercase()),
        })
        .collect();
    items.sort_by(|a, b| a.label.cmp(&b.label));
    Ok(items)
}

/// Check internet connectivity
#[tauri::command]
pub async fn check_internet() -> Result<bool, String> {
    connectivity_probe::check_connectivity().await
}

#[cfg(test)]
mod tests {
    use super::{
        build_scoped_route_delete_args, collect_process_output, command_result_from_outputs,
        contains_disallowed_shell_metacharacters, has_matching_connected_route,
        normalize_dhcp_timeout_error, validate_network_command,
    };
    use crate::network_snapshot::RouteEntry;
    use std::os::windows::process::ExitStatusExt;

    #[test]
    fn appx_name_is_the_lowercased_part_before_the_version() {
        assert_eq!(
            super::appx_name_from_full_name("Microsoft.BingWeather_4.53.1_x64__8wekyb3d8bbwe"),
            "microsoft.bingweather"
        );
        assert_eq!(super::appx_name_from_full_name("MicrosoftTeams"), "microsoftteams");
        assert_eq!(super::appx_name_from_full_name(""), "");
    }

    use std::process::{ExitStatus, Output};
    use std::time::Duration;

    fn fake_output(code: u32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn validate_network_command_allows_expected_diagnostic_commands() {
        assert!(validate_network_command("tracert -d 8.8.8.8").is_ok());
        assert!(validate_network_command("nslookup example.com 8.8.8.8").is_ok());
    }

    #[test]
    fn validate_network_command_rejects_shell_chaining_after_allowed_prefix() {
        assert!(validate_network_command("tracert -d 8.8.8.8 && whoami").is_err());
        assert!(validate_network_command("nslookup example.com | more").is_err());
    }

    #[test]
    fn validate_network_command_allows_quoted_parentheses_for_adapter_names() {
        assert!(validate_network_command(
            r#"netsh interface set interface "Ethernet (Corp)" disable"#
        )
        .is_ok());
        assert!(!contains_disallowed_shell_metacharacters(
            r#"netsh interface set interface "Ethernet (Corp)" disable"#
        ));
    }

    #[test]
    fn validate_network_command_rejects_unquoted_parentheses_and_unbalanced_quotes() {
        assert!(
            validate_network_command("netsh interface set interface Ethernet (Corp) disable")
                .is_err()
        );
        assert!(
            validate_network_command(r#"netsh interface set interface "Ethernet disable"#).is_err()
        );
    }

    #[test]
    fn collect_process_output_combines_stdout_and_stderr() {
        let output = fake_output(1, "line one\n", "line two\n");

        assert_eq!(collect_process_output(&output), "line one\nline two");
    }

    #[test]
    fn command_result_from_outputs_marks_failure_when_any_step_fails() {
        let release_output = fake_output(0, "released", "");
        let renew_output = fake_output(1, "", "renew failed");

        let result = command_result_from_outputs(
            &[&release_output, &renew_output],
            false,
            "DHCP lease renewed.",
            "DHCP lease renew failed.",
        );

        assert!(!result.success);
        assert_eq!(result.output, "released\nrenew failed");
    }

    #[test]
    fn command_result_from_outputs_uses_failure_fallback_without_output() {
        let renew_output = fake_output(1, "", "");

        let result = command_result_from_outputs(
            &[&renew_output],
            false,
            "DHCP lease renewed.",
            "DHCP lease renew failed.",
        );

        assert!(!result.success);
        assert_eq!(result.output, "DHCP lease renew failed.");
    }

    #[test]
    fn same_prefix_connected_route_is_preserved() {
        let routes = vec![RouteEntry {
            destination: "10.184.1.0".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "7".to_string(),
        }];

        assert!(has_matching_connected_route(
            &routes,
            "10.184.1.0",
            "255.255.255.0",
            Some("7")
        ));
    }

    #[test]
    fn remote_route_does_not_match_connected_route_guard() {
        let routes = vec![RouteEntry {
            destination: "10.184.1.0".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "7".to_string(),
        }];

        assert!(!has_matching_connected_route(
            &routes,
            "10.184.0.0",
            "255.255.255.0",
            Some("7")
        ));
    }

    #[test]
    fn custom_route_replacement_delete_is_scoped_to_gateway_and_interface() {
        assert_eq!(
            build_scoped_route_delete_args("10.184.0.0", "255.255.255.0", "10.184.1.1", Some("7")),
            vec![
                "delete",
                "10.184.0.0",
                "mask",
                "255.255.255.0",
                "10.184.1.1",
                "if",
                "7",
            ]
        );
    }

    #[test]
    fn unrelated_connected_route_is_not_selected_for_deletion_guard() {
        let routes = vec![RouteEntry {
            destination: "10.184.2.0".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "7".to_string(),
        }];

        assert!(!has_matching_connected_route(
            &routes,
            "10.184.0.0",
            "255.255.255.0",
            Some("7")
        ));
    }

    #[test]
    fn normalize_dhcp_timeout_error_rewrites_step_timeout_to_overall_budget() {
        let normalized = normalize_dhcp_timeout_error(
            "Command timed out after 12s: ipconfig /renew".to_string(),
            Duration::from_secs(90),
        );

        assert_eq!(
            normalized,
            "Command timed out after 90s: ipconfig /release && ipconfig /renew"
        );
    }

    #[test]
    fn validate_gateway_rejects_gateway_outside_selected_card_subnet() {
        let routes = vec![RouteEntry {
            destination: "192.168.88.0".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "12".to_string(),
        }];

        let err = super::validate_gateway_on_connected_subnet(&routes, "10.184.5.3", Some("12"))
            .expect_err("gateway outside card subnet must be rejected");
        assert!(err.contains("10.184.5.3"), "error should mention gateway: {err}");
        assert!(err.contains("#12"), "error should mention interface: {err}");
        assert!(
            err.contains("192.168.88.0/24"),
            "error should mention card subnet: {err}"
        );
    }

    #[test]
    fn validate_gateway_accepts_gateway_inside_selected_card_subnet() {
        let routes = vec![RouteEntry {
            destination: "192.168.88.0".to_string(),
            netmask: "255.255.255.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "12".to_string(),
        }];

        super::validate_gateway_on_connected_subnet(&routes, "192.168.88.1", Some("12"))
            .expect("gateway inside card subnet should be accepted");
    }

    #[test]
    fn validate_gateway_supports_non_24_subnet_masks() {
        let routes = vec![RouteEntry {
            destination: "10.184.4.0".to_string(),
            netmask: "255.255.254.0".to_string(),
            gateway: "On-link".to_string(),
            metric: "281".to_string(),
            interface_index: "7".to_string(),
        }];

        super::validate_gateway_on_connected_subnet(&routes, "10.184.5.3", Some("7"))
            .expect("10.184.5.3 is inside 10.184.4.0/23");
        let err = super::validate_gateway_on_connected_subnet(&routes, "10.184.6.1", Some("7"))
            .expect_err("10.184.6.1 is outside 10.184.4.0/23");
        assert!(err.contains("10.184.4.0/23"), "error should show /23 subnet: {err}");
    }

    #[test]
    fn validate_gateway_without_interface_checks_any_connected_card_and_allows_on_link() {
        let routes = vec![
            RouteEntry {
                destination: "192.168.88.0".to_string(),
                netmask: "255.255.255.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
            RouteEntry {
                destination: "10.184.4.0".to_string(),
                netmask: "255.255.254.0".to_string(),
                gateway: "0.0.0.0".to_string(),
                metric: "281".to_string(),
                interface_index: "7".to_string(),
            },
        ];

        super::validate_gateway_on_connected_subnet(&routes, "10.184.5.3", None)
            .expect("gateway matching any connected card should pass when interface is omitted");
        super::validate_gateway_on_connected_subnet(&routes, "0.0.0.0", Some("12"))
            .expect("0.0.0.0 gateway should not be blocked");
        super::validate_gateway_on_connected_subnet(&routes, "On-link", Some("12"))
            .expect("On-link gateway should not be blocked");

        let err = super::validate_gateway_on_connected_subnet(&routes, "172.16.0.1", None)
            .expect_err("gateway outside all connected subnets must be rejected");
        assert!(err.contains("172.16.0.1"));
        assert!(err.contains("10.184.4.0/23"));
        assert!(err.contains("192.168.88.0/24"));
    }

    #[test]
    fn validate_gateway_ignores_loopback_multicast_host_and_non_contiguous_routes() {
        let routes = vec![
            RouteEntry {
                destination: "127.0.0.0".to_string(),
                netmask: "255.0.0.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "331".to_string(),
                interface_index: "1".to_string(),
            },
            RouteEntry {
                destination: "224.0.0.0".to_string(),
                netmask: "240.0.0.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
            RouteEntry {
                destination: "192.168.88.63".to_string(),
                netmask: "255.255.255.255".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
            RouteEntry {
                destination: "10.20.30.0".to_string(),
                netmask: "255.0.255.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
            RouteEntry {
                destination: "192.168.88.0".to_string(),
                netmask: "255.255.255.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
        ];

        let loopback_err = super::validate_gateway_on_connected_subnet(&routes, "127.0.0.1", None)
            .expect_err("loopback gateway must be rejected");
        assert!(!loopback_err.contains("127.0.0.0/8"), "loopback must not appear in hints: {loopback_err}");
        assert!(!loopback_err.contains("224.0.0.0/4"), "multicast must not appear in hints: {loopback_err}");

        let multicast_err =
            super::validate_gateway_on_connected_subnet(&routes, "224.0.0.1", Some("12"))
                .expect_err("multicast gateway must be rejected");
        assert!(!multicast_err.contains("224.0.0.0/4"));
        assert!(multicast_err.contains("192.168.88.0/24"));

        let non_contiguous_err =
            super::validate_gateway_on_connected_subnet(&routes, "10.20.30.1", Some("12"))
                .expect_err("non-contiguous mask route must be ignored");
        assert!(non_contiguous_err.contains("192.168.88.0/24"));
    }

    #[test]
    fn validate_gateway_supports_multi_subnet_card_and_rejects_non_ipv4_gateway() {
        let routes = vec![
            RouteEntry {
                destination: "192.168.88.0".to_string(),
                netmask: "255.255.255.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
            RouteEntry {
                destination: "10.10.0.0".to_string(),
                netmask: "255.255.255.0".to_string(),
                gateway: "On-link".to_string(),
                metric: "281".to_string(),
                interface_index: "12".to_string(),
            },
        ];

        super::validate_gateway_on_connected_subnet(&routes, "192.168.88.1", Some("12"))
            .expect("first subnet on card should match");
        super::validate_gateway_on_connected_subnet(&routes, "10.10.0.1", Some("12"))
            .expect("second subnet on card should match");

        let outside_err =
            super::validate_gateway_on_connected_subnet(&routes, "172.16.1.1", Some("12"))
                .expect_err("gateway outside both subnets should be rejected");
        assert!(outside_err.contains("10.10.0.0/24"));
        assert!(outside_err.contains("192.168.88.0/24"));

        let invalid_err =
            super::validate_gateway_on_connected_subnet(&routes, "not-an-ip", Some("12"))
                .expect_err("non-IPv4 gateway must be rejected");
        assert!(invalid_err.contains("not a valid IPv4 address"));
    }
}
