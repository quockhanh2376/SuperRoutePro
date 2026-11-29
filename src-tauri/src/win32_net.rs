//! Native network adapter and route enumeration through the Windows IP Helper API
//! (`GetAdaptersAddresses`, `GetIpForwardTable2`). No child processes, no output parsing.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetAdaptersAddresses, GetIpForwardTable2, GetIpInterfaceEntry,
    GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
    GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IPFORWARD_TABLE2, MIB_IPINTERFACE_ROW,
    SendARP,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR, SOCKADDR_INET};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeNic {
    pub interface_index: u32,
    pub description: String,
    pub mac_address: String,
    pub friendly_name: String,
    pub ip_addresses: Vec<String>,
    pub gateways: Vec<String>,
    pub oper_status_up: bool,
}

/// One active IPv4 route. `metric` is the effective metric (route + interface),
/// the same number `route print` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NativeRoute {
    pub destination: Ipv4Addr,
    pub prefix_length: u8,
    pub next_hop: Ipv4Addr,
    pub metric: u32,
    pub interface_index: u32,
}

#[derive(Debug, Clone)]
struct CachedAdapterSnapshot {
    captured_at: Instant,
    adapters: Vec<NativeNic>,
}

const ADAPTER_CACHE_TTL: Duration = Duration::from_secs(10);

fn adapter_cache() -> &'static Mutex<Option<CachedAdapterSnapshot>> {
    static CACHE: OnceLock<Mutex<Option<CachedAdapterSnapshot>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(None))
}

pub fn is_valid_ipv4_address(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return false;
    }

    let Ok(address) = trimmed.parse::<Ipv4Addr>() else {
        return false;
    };
    let octets = address.octets();

    !address.is_unspecified() && !(octets[0] == 169 && octets[1] == 254)
}

fn cache_adapters(adapters: &[NativeNic]) {
    let mut cache = adapter_cache()
        .lock()
        .expect("adapter cache mutex should not be poisoned");
    *cache = Some(CachedAdapterSnapshot {
        captured_at: Instant::now(),
        adapters: adapters.to_vec(),
    });
}

fn recent_cached_adapters() -> Option<Vec<NativeNic>> {
    let mut cache = adapter_cache()
        .lock()
        .expect("adapter cache mutex should not be poisoned");
    let snapshot = cache.as_ref()?;
    if snapshot.captured_at.elapsed() > ADAPTER_CACHE_TTL {
        *cache = None;
        return None;
    }
    Some(snapshot.adapters.clone())
}

pub fn invalidate_adapter_cache() {
    let mut cache = adapter_cache()
        .lock()
        .expect("adapter cache mutex should not be poisoned");
    *cache = None;
}

/// Reads the IPv4 address out of a `SOCKADDR`/`SOCKADDR_INET`; both start with
/// `sockaddr_in` (family: u16, port: u16, addr: 4 bytes in network order).
unsafe fn ipv4_from_sockaddr(sockaddr: *const SOCKADDR) -> Option<Ipv4Addr> {
    if sockaddr.is_null() || (*sockaddr).sa_family != AF_INET {
        return None;
    }
    let octets = std::ptr::read_unaligned((sockaddr as *const u8).add(4) as *const [u8; 4]);
    Some(Ipv4Addr::from(octets))
}

unsafe fn string_from_pwstr(text: *const u16) -> String {
    if text.is_null() {
        return String::new();
    }
    let mut length = 0;
    while *text.add(length) != 0 {
        length += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(text, length))
}

fn format_mac_address(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join("-")
}

fn enumerate_adapters_inner() -> Result<Vec<NativeNic>, String> {
    let flags = GAA_FLAG_INCLUDE_GATEWAYS
        | GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size: u32 = 16 * 1024;
    // u64 elements keep the buffer aligned for IP_ADAPTER_ADDRESSES_LH.
    let mut buffer: Vec<u64> = Vec::new();

    let mut status = ERROR_BUFFER_OVERFLOW;
    for _ in 0..4 {
        buffer.resize((size as usize).div_ceil(8), 0);
        status = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buffer.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        if status != ERROR_BUFFER_OVERFLOW {
            break;
        }
    }
    if status != NO_ERROR {
        return Err(format!("GetAdaptersAddresses failed with error {status}"));
    }

    let mut adapters = Vec::new();
    let mut current = buffer.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    while !current.is_null() {
        // SAFETY: `current` walks the linked list the API wrote into `buffer`, which outlives the loop.
        let adapter = unsafe { &*current };
        current = adapter.Next;

        let interface_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        if interface_index == 0 {
            // IPv4 is not bound to this adapter.
            continue;
        }

        let mut ip_addresses = Vec::new();
        let mut unicast = adapter.FirstUnicastAddress;
        while !unicast.is_null() {
            let entry = unsafe { &*unicast };
            if let Some(ip) = unsafe { ipv4_from_sockaddr(entry.Address.lpSockaddr) } {
                ip_addresses.push(ip.to_string());
            }
            unicast = entry.Next;
        }

        let mut gateways = Vec::new();
        let mut gateway = adapter.FirstGatewayAddress;
        while !gateway.is_null() {
            let entry = unsafe { &*gateway };
            if let Some(ip) = unsafe { ipv4_from_sockaddr(entry.Address.lpSockaddr) } {
                gateways.push(ip.to_string());
            }
            gateway = entry.Next;
        }

        let mac_length = (adapter.PhysicalAddressLength as usize).min(adapter.PhysicalAddress.len());
        adapters.push(NativeNic {
            interface_index,
            description: unsafe { string_from_pwstr(adapter.Description) },
            mac_address: format_mac_address(&adapter.PhysicalAddress[..mac_length]),
            friendly_name: unsafe { string_from_pwstr(adapter.FriendlyName) },
            ip_addresses,
            gateways,
            oper_status_up: adapter.OperStatus == IfOperStatusUp,
        });
    }

    Ok(adapters)
}

/// Enumerate network adapters (description, MAC, IPv4 addresses, gateways, link state).
pub fn enumerate_adapters() -> Result<Vec<NativeNic>, String> {
    if let Some(cached) = recent_cached_adapters() {
        return Ok(cached);
    }

    let adapters = enumerate_adapters_inner()?;
    cache_adapters(&adapters);
    Ok(adapters)
}

/// MAC address of an on-link IPv4 host (ARP), formatted like adapter MACs.
/// `None` when the host is not on a connected subnet or does not answer.
pub fn resolve_mac_address(ip: Ipv4Addr) -> Option<String> {
    // ARP for an off-subnet address waits ~3 s for nothing, so ask only when on-link.
    let on_link = read_ipv4_routes().ok()?.iter().any(|route| {
        route.next_hop.is_unspecified()
            && (1..32).contains(&route.prefix_length)
            && (u32::from(ip) ^ u32::from(route.destination)) >> (32 - route.prefix_length) == 0
    });
    if !on_link {
        return None;
    }

    let mut mac = [0u8; 8];
    let mut mac_length = mac.len() as u32;
    let status = unsafe {
        SendARP(
            u32::from_ne_bytes(ip.octets()),
            0,
            mac.as_mut_ptr().cast(),
            &mut mac_length,
        )
    };
    let mac = &mac[..(mac_length as usize).min(mac.len())];
    (status == NO_ERROR && mac.iter().any(|byte| *byte != 0)).then(|| format_mac_address(mac))
}

/// Interface metric, or `None` when the interface is disconnected or gone.
fn connected_ipv4_interface_metric(interface_index: u32) -> Option<u32> {
    let mut row: MIB_IPINTERFACE_ROW = unsafe { std::mem::zeroed() };
    row.Family = AF_INET;
    row.InterfaceIndex = interface_index;
    (unsafe { GetIpInterfaceEntry(&mut row) } == NO_ERROR && row.Connected != 0)
        .then_some(row.Metric)
}

/// Read the active IPv4 routing table, in the order the system returns it.
/// Routes on disconnected interfaces are left out, as `route print` does.
pub fn read_ipv4_routes() -> Result<Vec<NativeRoute>, String> {
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    let status = unsafe { GetIpForwardTable2(AF_INET, &mut table) };
    if status != NO_ERROR || table.is_null() {
        return Err(format!("GetIpForwardTable2 failed with error {status}"));
    }

    // SAFETY: on success the table holds `NumEntries` rows and stays valid until FreeMibTable.
    let rows = unsafe {
        std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize)
    };
    let mut interface_metrics: HashMap<u32, Option<u32>> = HashMap::new();
    let mut routes = Vec::with_capacity(rows.len());
    for row in rows {
        let destination = &row.DestinationPrefix.Prefix as *const SOCKADDR_INET as *const SOCKADDR;
        let next_hop = &row.NextHop as *const SOCKADDR_INET as *const SOCKADDR;
        let Some(destination) = (unsafe { ipv4_from_sockaddr(destination) }) else {
            continue;
        };
        let Some(interface_metric) = *interface_metrics
            .entry(row.InterfaceIndex)
            .or_insert_with(|| connected_ipv4_interface_metric(row.InterfaceIndex))
        else {
            continue;
        };

        routes.push(NativeRoute {
            destination,
            prefix_length: row.DestinationPrefix.PrefixLength,
            next_hop: unsafe { ipv4_from_sockaddr(next_hop) }.unwrap_or(Ipv4Addr::UNSPECIFIED),
            metric: row.Metric.saturating_add(interface_metric),
            interface_index: row.InterfaceIndex,
        });
    }
    unsafe { FreeMibTable(table as *const _) };

    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::{
        cache_adapters, enumerate_adapters_inner, format_mac_address, invalidate_adapter_cache,
        is_valid_ipv4_address, read_ipv4_routes, recent_cached_adapters, NativeNic,
    };

    #[test]
    fn valid_ipv4_filter_rejects_unspecified_link_local_and_non_ipv4_values() {
        assert!(is_valid_ipv4_address("192.168.1.25"));
        assert!(!is_valid_ipv4_address(""));
        assert!(!is_valid_ipv4_address("0.0.0.0"));
        assert!(!is_valid_ipv4_address("169.254.10.20"));
        assert!(!is_valid_ipv4_address("fe80::1"));
    }

    #[test]
    fn format_mac_address_uses_uppercase_dash_separated_hex() {
        assert_eq!(
            format_mac_address(&[0xaa, 0xbb, 0x0c, 0xdd, 0xee, 0xff]),
            "AA-BB-0C-DD-EE-FF"
        );
        assert_eq!(format_mac_address(&[]), "");
    }

    #[test]
    fn native_enumeration_returns_loopback_adapter_and_loopback_route() {
        let adapters = enumerate_adapters_inner().expect("adapter enumeration should succeed");
        let loopback = adapters
            .iter()
            .find(|nic| nic.ip_addresses.iter().any(|ip| ip == "127.0.0.1"))
            .expect("loopback adapter should be listed");
        assert!(loopback.oper_status_up);
        assert!(!loopback.friendly_name.is_empty());

        let routes = read_ipv4_routes().expect("route table read should succeed");
        assert!(routes.iter().any(|route| {
            route.destination.octets() == [127, 0, 0, 0]
                && route.prefix_length == 8
                && route.interface_index == loopback.interface_index
        }));
    }

    #[test]
    fn invalidate_adapter_cache_clears_recent_snapshot() {
        let adapters = vec![NativeNic {
            interface_index: 7,
            description: "Intel(R) Wi-Fi".to_string(),
            mac_address: "AA-BB-CC-DD-EE-FF".to_string(),
            friendly_name: "Wi-Fi".to_string(),
            ip_addresses: vec!["192.168.1.25".to_string()],
            gateways: vec!["192.168.1.1".to_string()],
            oper_status_up: true,
        }];

        cache_adapters(&adapters);
        assert!(recent_cached_adapters().is_some());

        invalidate_adapter_cache();

        assert!(recent_cached_adapters().is_none());
    }
}
