//! Which addresses a server may have, and from where it is reached: this
//! computer's in private networks, and nothing else.

use std::net::{IpAddr, Ipv4Addr, UdpSocket};

/// An address of this computer that a server can be on.
#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub address: IpAddr,
    /// As the system calls the connection.
    pub name: String,
}

/// The one the computer's traffic goes through comes first. `local`: with the
/// computer itself, for tests.
pub fn networks(local: bool) -> Vec<Network> {
    let all = if_addrs::get_if_addrs().inspect_err(|error| tracing::warn!(%error, "no list of networks"));
    let up = all.unwrap_or_default().into_iter().filter(if_addrs::Interface::is_oper_up);
    let mut found: Vec<Network> = up
        .filter(|own| is_private(own.ip()) || local && is_this(own.ip()))
        .map(|own| Network { address: own.ip(), name: own.name })
        .collect();
    let usual = usual();
    found.sort_by_key(|own| (Some(own.address) != usual, own.address.is_ipv6()));
    found.dedup();
    found
}

/// Nothing is sent: the system only says where it would send from.
fn usual() -> Option<IpAddr> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    Some(socket.local_addr().ok()?.ip())
}

/// Ranges that belong to no one on the internet. Without `fe80::`, which needs a
/// zone that no address in a browser has.
fn is_private(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.is_private() || address.is_link_local(),
        IpAddr::V6(address) => address.is_unique_local(),
    }
}

/// Whether a connection may come from there.
pub(super) fn is_near(address: IpAddr, local: bool) -> bool {
    let link = matches!(address, IpAddr::V6(address) if address.is_unicast_link_local());
    is_private(address) || link || local && is_this(address)
}

/// Not all of 127/8, so that a test has an address that is refused.
fn is_this(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => matches!(address.octets(), [127, 0, 0, 1 | 3]),
        IpAddr::V6(address) => address.is_loopback(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_private_ranges_are_near() {
        let near = |text: &str| is_near(text.parse().unwrap(), false);
        for good in ["10.1.2.3", "172.16.0.1", "172.31.9.9", "192.168.1.5", "169.254.3.3", "fd00::5", "fe80::1"] {
            assert!(near(good), "{good}");
        }
        let far = ["8.8.8.8", "172.32.0.1", "192.169.0.1", "100.64.0.1", "127.0.0.1", "0.0.0.0", "2001:db8::1", "::1"];
        for bad in far {
            assert!(!near(bad), "{bad}");
        }
        assert!(!is_private("fe80::1".parse().unwrap()) && !is_near("127.0.0.2".parse().unwrap(), true));
    }

    #[test]
    fn what_is_offered_is_private() {
        assert!(networks(false).iter().all(|own| is_private(own.address)));
        assert!(networks(true).iter().any(|own| own.address.is_loopback()));
    }
}
