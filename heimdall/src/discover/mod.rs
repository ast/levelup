//! Discovery: three rootless sources (ARP sweep + mDNS + SSDP). `scan_once`
//! fuses them into a one-shot result for `heimdall scan`; `engine` runs the same
//! sources on periodic loops for the live picker.

pub mod arp;
pub mod engine;
pub mod mdns;
pub mod oui;
pub mod ssdp;
pub mod subnet;

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::time::Duration;

use crate::device::Device;

/// How long the passive discoverers (mDNS/SSDP) listen during a one-shot scan.
const LISTEN: Duration = Duration::from_secs(3);

/// Sweep + listen concurrently, then fuse everything by IP. ARP gives MAC +
/// vendor; mDNS gives hostname + service types; SSDP gives device types.
pub async fn scan_once() -> Vec<Device> {
    let nets = subnet::detect();
    let vendors = oui::Vendors::load();

    // mDNS and SSDP listen on blocking threads while the ARP sweep runs.
    let mdns_h = tokio::task::spawn_blocking(|| mdns::collect(LISTEN));
    let ssdp_h = tokio::task::spawn_blocking(|| ssdp::collect(LISTEN));
    let arp = sweep_and_read(&nets).await;
    let mdns = mdns_h.await.unwrap_or_default();
    let ssdp = ssdp_h.await.unwrap_or_default();

    let mut map: BTreeMap<Ipv4Addr, Device> = BTreeMap::new();
    for (ip, mac) in arp {
        let d = map.entry(ip).or_insert_with(|| Device::new(ip));
        d.vendor = vendors.as_ref().and_then(|v| v.lookup(&mac));
        d.mac = Some(mac);
    }
    for hit in mdns {
        if !on_local_net(&nets, hit.ip) {
            continue;
        }
        let d = map.entry(hit.ip).or_insert_with(|| Device::new(hit.ip));
        if d.hostname.is_none() {
            d.hostname = hit.hostname;
        }
        d.add_service(&hit.service);
    }
    for hit in ssdp {
        if !on_local_net(&nets, hit.ip) {
            continue;
        }
        let d = map.entry(hit.ip).or_insert_with(|| Device::new(hit.ip));
        d.add_service(&hit.service);
    }
    map.into_values().collect()
}

/// Is `ip` on one of the local networks? mDNS records and SSDP replies carry
/// whatever addresses the sender likes — a host advertising its `docker0`
/// address, or a spoofed datagram — and those must not become device rows.
/// With no detected network at all there is nothing to judge by, so accept.
pub fn on_local_net(nets: &[subnet::LocalNet], ip: Ipv4Addr) -> bool {
    nets.is_empty() || nets.iter().any(|n| n.contains(ip))
}

/// One ARP cycle: probe every swept network, then return the `(ip, mac)`
/// neighbours that belong to those networks.
///
/// The ARP cache is machine-wide, so it is filtered to the interfaces and
/// networks we actually sweep — otherwise a neighbour on `docker0` or a VM
/// bridge would be reported every cycle and, never being probed, never expire.
///
/// On a network too large to sweep whole, known neighbours outside the window
/// (the gateway, say) are probed too. That keeps them listed while alive and
/// lets the kernel fail their entry once they are gone.
pub async fn sweep_and_read(nets: &[subnet::LocalNet]) -> Vec<(Ipv4Addr, String)> {
    for net in nets {
        let mut hosts = net.hosts();
        hosts.extend(
            arp::read_arp_cache()
                .into_iter()
                .filter(|e| net.owns(&e.iface, e.ip) && !net.in_window(e.ip))
                .map(|e| e.ip),
        );
        arp::sweep(&hosts).await;
    }
    arp::read_arp_cache()
        .into_iter()
        .filter(|e| nets.iter().any(|n| n.owns(&e.iface, e.ip)))
        .map(|e| (e.ip, e.mac))
        .collect()
}

/// The CIDRs being scanned, for display.
pub fn local_cidrs() -> Vec<String> {
    // Two interfaces on one network (wired + wifi) are one CIDR to the user.
    let mut cidrs: Vec<String> = subnet::detect().into_iter().map(|n| n.cidr).collect();
    cidrs.sort();
    cidrs.dedup();
    cidrs
}
