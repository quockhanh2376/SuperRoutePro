use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NetworkInterface {
    pub index: String,
    pub ip: String,
    pub gateway: String,
    pub description: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RouteEntry {
    pub destination: String,
    pub netmask: String,
    pub gateway: String,
    pub metric: String,
    pub interface_index: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct NetworkSnapshot {
    pub interfaces: Vec<NetworkInterface>,
    pub routes: Vec<RouteEntry>,
}

fn build_route_entries(routes: &[crate::win32_net::NativeRoute]) -> Vec<RouteEntry> {
    routes
        .iter()
        .map(|route| {
            let host_bits = 32u32.saturating_sub(u32::from(route.prefix_length));
            RouteEntry {
                destination: route.destination.to_string(),
                netmask: Ipv4Addr::from(u32::MAX.checked_shl(host_bits).unwrap_or(0)).to_string(),
                // Same wording as `route print`, which the frontend and route checks expect.
                gateway: if route.next_hop.is_unspecified() {
                    "On-link".to_string()
                } else {
                    route.next_hop.to_string()
                },
                metric: route.metric.to_string(),
                interface_index: route.interface_index.to_string(),
            }
        })
        .collect()
}

fn is_blacklisted_nic(nic: &crate::win32_net::NativeNic) -> bool {
    let blacklist = [
        "virtual",
        "vmware",
        "vbox",
        "loopback",
        "wintun",
        "kernel",
        "miniport",
        "wi-fi direct",
        "tap-",
        "pseudo",
        "ethernet adapter v",
        "tailscale",
        "hyper-v",
        "vethernet",
        "default switch",
        "wsl",
        "wireguard",
    ];

    let desc_lower = nic.description.to_lowercase();
    let friendly_name_lower = nic.friendly_name.to_lowercase();

    blacklist
        .iter()
        .any(|token| desc_lower.contains(token) || friendly_name_lower.contains(token))
}

fn build_network_interfaces(
    adapters: &[crate::win32_net::NativeNic],
    active_only: bool,
) -> Vec<NetworkInterface> {
    let mut interfaces: Vec<NetworkInterface> = Vec::new();

    for nic in adapters {
        if is_blacklisted_nic(nic) {
            continue;
        }

        let first_ipv4 = nic.ip_addresses.iter().find(|a| a.contains('.')).cloned();
        let valid_ipv4 = nic
            .ip_addresses
            .iter()
            .find(|ip| crate::win32_net::is_valid_ipv4_address(ip))
            .cloned();

        if active_only && (!nic.oper_status_up || valid_ipv4.is_none()) {
            continue;
        }

        let ip = if active_only {
            valid_ipv4.unwrap_or_else(|| "0.0.0.0".to_string())
        } else {
            valid_ipv4
                .or(first_ipv4)
                .unwrap_or_else(|| "0.0.0.0".to_string())
        };

        let gateway = nic
            .gateways
            .iter()
            .find(|g| g.contains('.'))
            .cloned()
            .unwrap_or_default();

        interfaces.push(NetworkInterface {
            index: nic.interface_index.to_string(),
            ip,
            gateway,
            description: nic.description.clone(),
        });
    }

    interfaces
}

pub(crate) fn get_routing_table_blocking() -> Result<Vec<RouteEntry>, String> {
    Ok(build_route_entries(&crate::win32_net::read_ipv4_routes()?))
}

#[tauri::command]
pub async fn get_network_interfaces(active_only: bool) -> Result<Vec<NetworkInterface>, String> {
    let adapters = tauri::async_runtime::spawn_blocking(crate::win32_net::enumerate_adapters)
        .await
        .map_err(|error| format!("Task join error: {error}"))??;
    Ok(build_network_interfaces(&adapters, active_only))
}

#[tauri::command]
pub async fn get_network_snapshot(active_only: bool) -> Result<NetworkSnapshot, String> {
    tauri::async_runtime::spawn_blocking(move || {
        Ok(NetworkSnapshot {
            interfaces: build_network_interfaces(
                &crate::win32_net::enumerate_adapters()?,
                active_only,
            ),
            routes: get_routing_table_blocking()?,
        })
    })
    .await
    .map_err(|error| format!("Network snapshot task join error: {error}"))?
}

#[tauri::command]
pub async fn get_routing_table() -> Result<Vec<RouteEntry>, String> {
    tauri::async_runtime::spawn_blocking(get_routing_table_blocking)
        .await
        .map_err(|error| format!("Route table task join error: {error}"))?
}

#[tauri::command]
pub fn invalidate_network_adapter_cache() {
    crate::win32_net::invalidate_adapter_cache();
}

#[cfg(test)]
mod tests {
    use super::{build_network_interfaces, build_route_entries, is_blacklisted_nic};
    use crate::win32_net::{NativeNic, NativeRoute};
    use std::net::Ipv4Addr;

    #[test]
    fn route_entries_use_route_print_netmask_and_on_link_wording() {
        let route = |destination: [u8; 4], prefix_length, next_hop: [u8; 4]| NativeRoute {
            destination: Ipv4Addr::from(destination),
            prefix_length,
            next_hop: Ipv4Addr::from(next_hop),
            metric: 25,
            interface_index: 7,
        };

        let entries = build_route_entries(&[
            route([0, 0, 0, 0], 0, [192, 168, 1, 1]),
            route([192, 168, 1, 0], 24, [0, 0, 0, 0]),
            route([192, 168, 1, 10], 32, [0, 0, 0, 0]),
        ]);

        assert_eq!(entries[0].netmask, "0.0.0.0");
        assert_eq!(entries[0].gateway, "192.168.1.1");
        assert_eq!(entries[0].metric, "25");
        assert_eq!(entries[0].interface_index, "7");
        assert_eq!(entries[1].destination, "192.168.1.0");
        assert_eq!(entries[1].netmask, "255.255.255.0");
        assert_eq!(entries[1].gateway, "On-link");
        assert_eq!(entries[2].netmask, "255.255.255.255");
    }

    #[test]
    fn build_network_interfaces_active_only_requires_up_nics_with_real_ipv4() {
        let adapters = vec![
            NativeNic {
                interface_index: 7,
                description: "Intel(R) Wi-Fi".to_string(),
                mac_address: "AA-BB-CC-DD-EE-FF".to_string(),
                friendly_name: "Wi-Fi".to_string(),
                ip_addresses: vec!["192.168.1.10".to_string()],
                gateways: vec!["192.168.1.1".to_string()],
                oper_status_up: true,
            },
            NativeNic {
                interface_index: 11,
                description: "USB Ethernet".to_string(),
                mac_address: "11-22-33-44-55-66".to_string(),
                friendly_name: "Ethernet 2".to_string(),
                ip_addresses: vec!["169.254.10.20".to_string()],
                gateways: vec![],
                oper_status_up: true,
            },
            NativeNic {
                interface_index: 12,
                description: "Dock Ethernet".to_string(),
                mac_address: "22-33-44-55-66-77".to_string(),
                friendly_name: "Ethernet 3".to_string(),
                ip_addresses: vec!["192.168.50.10".to_string()],
                gateways: vec!["192.168.50.1".to_string()],
                oper_status_up: false,
            },
        ];

        let interfaces = build_network_interfaces(&adapters, true);

        assert_eq!(interfaces.len(), 1);
        assert_eq!(interfaces[0].index, "7");
        assert_eq!(interfaces[0].ip, "192.168.1.10");
    }

    #[test]
    fn blacklisted_nic_detection_checks_friendly_name_and_virtual_tokens() {
        let tailscale = NativeNic {
            interface_index: 30,
            description: "Tunnel".to_string(),
            mac_address: "00-11-22-33-44-88".to_string(),
            friendly_name: "Tailscale Tunnel".to_string(),
            ip_addresses: vec!["100.115.14.41".to_string()],
            gateways: vec![],
            oper_status_up: true,
        };
        let hyper_v = NativeNic {
            interface_index: 31,
            description: "vEthernet (Default Switch)".to_string(),
            mac_address: "00-11-22-33-44-99".to_string(),
            friendly_name: "vEthernet (Default Switch)".to_string(),
            ip_addresses: vec!["172.18.224.1".to_string()],
            gateways: vec![],
            oper_status_up: true,
        };

        assert!(is_blacklisted_nic(&tailscale));
        assert!(is_blacklisted_nic(&hyper_v));
        assert!(build_network_interfaces(&[tailscale, hyper_v], true).is_empty());
    }
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn test_build_network_interfaces(
    adapters: &[crate::win32_net::NativeNic],
    active_only: bool,
) -> Vec<NetworkInterface> {
    build_network_interfaces(adapters, active_only)
}
