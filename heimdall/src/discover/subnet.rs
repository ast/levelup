//! Detect the local IPv4 subnet(s) to sweep, rootless via `if-addrs`.

use std::net::Ipv4Addr;

/// Don't sweep more than this many hosts from one interface. Every probed
/// address costs the kernel a neighbour-table entry while it resolves, and the
/// default table limit (`gc_thresh3`) is 1024 — a bigger sweep can overflow it
/// and evict entries the rest of the machine is using. A /22 fits whole; larger
/// networks get a window of this size around our own address.
const MAX_HOSTS: u32 = 1024;

pub struct LocalNet {
    /// e.g. `192.168.1.0/24` — for display. Carries a ` (partial)` suffix when
    /// the network is larger than the sweep window.
    pub cidr: String,
    /// The interface this network is on, e.g. `wlan0`.
    pub iface: String,
    net: u32,
    mask: u32,
    /// Inclusive range of addresses swept each cycle.
    window: (u32, u32),
}

impl LocalNet {
    fn new(iface: &str, ip: Ipv4Addr, netmask: Ipv4Addr) -> Self {
        let mask = u32::from(netmask);
        let net = u32::from(ip) & mask;
        let prefix = mask.count_ones();
        let window = sweep_window(net, mask, u32::from(ip));
        let whole = (net.wrapping_add(1), (net | !mask).wrapping_sub(1));
        let partial = if window == whole { "" } else { " (partial)" };
        Self {
            cidr: format!("{}/{prefix}{partial}", Ipv4Addr::from(net)),
            iface: iface.to_string(),
            net,
            mask,
            window,
        }
    }

    /// The host addresses to probe this cycle.
    pub fn hosts(&self) -> Vec<Ipv4Addr> {
        (self.window.0..=self.window.1)
            .map(Ipv4Addr::from)
            .collect()
    }

    /// Is `ip`, seen on interface `iface`, a neighbour on this network?
    pub fn owns(&self, iface: &str, ip: Ipv4Addr) -> bool {
        iface == self.iface && u32::from(ip) & self.mask == self.net
    }

    /// Is `ip` an address on this network (whatever interface it was heard on)?
    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        u32::from(ip) & self.mask == self.net
    }

    /// Is `ip` inside the range swept each cycle?
    pub fn in_window(&self, ip: Ipv4Addr) -> bool {
        (self.window.0..=self.window.1).contains(&u32::from(ip))
    }
}

/// Every non-loopback, non-virtual IPv4 interface with a sweepable prefix.
pub fn detect() -> Vec<LocalNet> {
    let mut nets = Vec::new();
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return nets;
    };
    for iface in ifaces {
        if iface.is_loopback() || is_virtual(&iface.name) {
            continue;
        }
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue; // IPv6 neighbours are a follow-up
        };
        // Point-to-point (/31, /32) ranges have no neighbours to find. Large
        // networks are no longer skipped: they get a partial sweep instead.
        if mask_to_prefix(v4.netmask) > 30 {
            continue;
        }
        nets.push(LocalNet::new(&iface.name, v4.ip, v4.netmask));
    }
    nets
}

/// The inclusive address range to sweep: every host (network+1 ..
/// broadcast-1) when that fits in [`MAX_HOSTS`], otherwise a `MAX_HOSTS`-wide
/// window centred on our own address — the part of a big network we are most
/// likely to share a room with — clamped to stay inside the network.
fn sweep_window(net: u32, mask: u32, own: u32) -> (u32, u32) {
    let first = net.wrapping_add(1);
    let last = (net | !mask).wrapping_sub(1);
    if last - first < MAX_HOSTS {
        return (first, last);
    }
    let start = own
        .saturating_sub(MAX_HOSTS / 2)
        .clamp(first, last - (MAX_HOSTS - 1));
    (start, start + (MAX_HOSTS - 1))
}

fn mask_to_prefix(mask: Ipv4Addr) -> u8 {
    u32::from(mask).count_ones() as u8
}

/// Skip virtual/container/VPN interfaces (docker bridges, veth, wireguard,
/// tailscale…) — their subnets are huge and irrelevant to "devices on my LAN".
fn is_virtual(name: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "docker",
        "br-",
        "veth",
        "virbr",
        "vmnet",
        "tailscale",
        "tun",
        "tap",
        "wg",
        "zt",
        "podman",
        "cni",
        "flannel",
        "kube",
        "lxc",
        "lxd",
    ];
    PREFIXES.iter().any(|p| name.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(ip: [u8; 4], mask: [u8; 4]) -> LocalNet {
        LocalNet::new("wlan0", Ipv4Addr::from(ip), Ipv4Addr::from(mask))
    }

    #[test]
    fn slash_24_is_swept_whole() {
        let n = net([192, 168, 1, 37], [255, 255, 255, 0]);
        let hosts = n.hosts();
        assert_eq!(n.cidr, "192.168.1.0/24");
        assert_eq!(hosts.len(), 254);
        assert_eq!(hosts[0], Ipv4Addr::new(192, 168, 1, 1));
        assert_eq!(hosts[253], Ipv4Addr::new(192, 168, 1, 254));
    }

    #[test]
    fn slash_22_still_fits_whole() {
        let n = net([10, 0, 1, 5], [255, 255, 252, 0]);
        assert_eq!(n.hosts().len(), 1022);
        assert_eq!(n.cidr, "10.0.0.0/22");
    }

    #[test]
    fn large_network_gets_a_window_around_our_address() {
        // A /8: previously skipped outright.
        let n = net([10, 0, 50, 7], [255, 0, 0, 0]);
        let hosts = n.hosts();
        assert_eq!(n.cidr, "10.0.0.0/8 (partial)");
        assert_eq!(hosts.len(), 1024);
        assert!(n.in_window(Ipv4Addr::new(10, 0, 50, 7)));
        assert!(n.in_window(Ipv4Addr::new(10, 0, 50, 200)));
        assert!(!n.in_window(Ipv4Addr::new(10, 9, 9, 9)));
        // Outside the window is still on the network.
        assert!(n.owns("wlan0", Ipv4Addr::new(10, 9, 9, 9)));
    }

    #[test]
    fn window_is_clamped_at_the_network_edges() {
        let low = net([10, 0, 0, 2], [255, 255, 0, 0]);
        assert_eq!(low.hosts()[0], Ipv4Addr::new(10, 0, 0, 1));
        assert_eq!(low.hosts().len(), 1024);

        let high = net([10, 0, 255, 250], [255, 255, 0, 0]);
        let hosts = high.hosts();
        assert_eq!(hosts.len(), 1024);
        assert_eq!(hosts[1023], Ipv4Addr::new(10, 0, 255, 254));
    }

    #[test]
    fn owns_requires_matching_interface_and_network() {
        let n = net([192, 168, 1, 37], [255, 255, 255, 0]);
        assert!(n.owns("wlan0", Ipv4Addr::new(192, 168, 1, 9)));
        assert!(!n.owns("docker0", Ipv4Addr::new(192, 168, 1, 9)));
        assert!(!n.owns("wlan0", Ipv4Addr::new(172, 17, 0, 2)));
    }

    #[test]
    fn prefix_from_mask() {
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 255, 0)), 24);
        assert_eq!(mask_to_prefix(Ipv4Addr::new(255, 255, 0, 0)), 16);
    }
}
