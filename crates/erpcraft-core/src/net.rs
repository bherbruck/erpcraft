//! Which addresses are on the public internet. A module that connects
//! somewhere a user names (a webhook's URL, an SFTP host) refuses every
//! other address, so that whoever may name one cannot make the server
//! reach its own loopback, the private network or a cloud's metadata
//! service.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Inside the IPv4 unicast space (1.0.0.0 to 223.255.255.255), the blocks
/// that are not globally reachable: the special-purpose address registry.
/// Outside that space nothing is public: "this network" (0/8), multicast
/// (224/4) and the reserved top (240/4, broadcast with it).
const NOT_GLOBAL_V4: &[(Ipv4Addr, u32)] = &[
    (Ipv4Addr::new(10, 0, 0, 0), 8),      // private
    (Ipv4Addr::new(100, 64, 0, 0), 10),   // shared by carriers
    (Ipv4Addr::new(127, 0, 0, 0), 8),     // loopback
    (Ipv4Addr::new(169, 254, 0, 0), 16),  // link-local, cloud metadata
    (Ipv4Addr::new(172, 16, 0, 0), 12),   // private
    (Ipv4Addr::new(192, 0, 0, 0), 24),    // protocol assignments
    (Ipv4Addr::new(192, 0, 2, 0), 24),    // documentation
    (Ipv4Addr::new(192, 88, 99, 0), 24),  // 6to4 relays, retired
    (Ipv4Addr::new(192, 168, 0, 0), 16),  // private
    (Ipv4Addr::new(198, 18, 0, 0), 15),   // benchmarking
    (Ipv4Addr::new(198, 51, 100, 0), 24), // documentation
    (Ipv4Addr::new(203, 0, 113, 0), 24),  // documentation
];

/// Inside the IPv6 global unicast block, `2000::/3`, the parts that are not
/// globally reachable, as `(first 32 bits, prefix length)`. 6to4,
/// `2002::/16`, is judged by the IPv4 address it carries before this.
const NOT_GLOBAL_V6: &[(u32, u32)] = &[
    (0x2001_0000, 23), // protocol assignments: Teredo, benchmarking, ORCHID
    (0x2001_0db8, 32), // documentation
    (0x3fff_0000, 20), // documentation
];

/// Whether `ip` is an address on the public internet.
///
/// Public is decided by what is allowed, not by what is known to be
/// private: an address must lie in the global unicast space of its family
/// (IPv4 1.0.0.0 to 223.255.255.255, IPv6 `2000::/3`) and outside the
/// blocks of that space the special-purpose registries mark as not
/// globally reachable. Anything else is refused, known or not. An IPv6
/// address that carries an IPv4 address a router or translator will use
/// is judged by that IPv4 address. Teredo (`2001::/32`) carries one too,
/// in a form only a Teredo relay reads; it is refused whole, whatever it
/// carries.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => match embedded_v4(ip) {
            Some(inside) => is_public_v4(inside),
            None => is_public_v6(ip),
        },
    }
}

/// Whether `bits` lies in the block `network/length`.
fn within(bits: u32, network: u32, length: u32) -> bool {
    (bits ^ network) >> (32 - length) == 0
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let bits = ip.to_bits();
    matches!(ip.octets()[0], 1..=223)
        && !NOT_GLOBAL_V4
            .iter()
            .any(|(network, length)| within(bits, network.to_bits(), *length))
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let top = (ip.to_bits() >> 96) as u32;
    within(top, 0x2000_0000, 3)
        && !NOT_GLOBAL_V6
            .iter()
            .any(|(network, length)| within(top, *network, *length))
}

/// The IPv4 address an IPv6 address stands for, in the forms that carry
/// one where a router or a translator will use it: IPv4-mapped
/// (`::ffff:a.b.c.d`), IPv4-compatible (`::a.b.c.d`), IPv4-translated
/// (`::ffff:0:a.b.c.d`), NAT64 (`64:ff9b::a.b.c.d`) and 6to4
/// (`2002:AABB:CCDD::/48`). Teredo is left out: [`is_public`] refuses it
/// whole.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = ip.to_bits();
    let low = Ipv4Addr::from_bits(bits as u32);
    match bits >> 32 {
        // ::/96 holds the unspecified address and loopback as well; as
        // IPv4 they are 0.0.0.0 and 0.0.0.1, refused either way.
        0 | 0xffff | 0xffff_0000 | 0x0064_ff9b_0000_0000_0000_0000 => Some(low),
        _ if bits >> 112 == 0x2002 => Some(Ipv4Addr::from_bits((bits >> 80) as u32)),
        _ => None,
    }
}
