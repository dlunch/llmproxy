use std::net::IpAddr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

/// Whether an address is on the public internet rather than a local, private, or reserved network.
pub(crate) fn is_public(address: IpAddr) -> bool {
    match address.to_canonical() {
        IpAddr::V4(address) => {
            let [a, b, c, _] = address.octets();
            !(address.is_private()
                || address.is_loopback()
                || address.is_link_local()
                || address.is_documentation()
                || a == 0
                || (a == 100 && (64..128).contains(&b)) // Carrier-grade NAT, also used by Tailscale.
                || (a, b, c) == (192, 0, 0)
                || (a == 198 && (18..20).contains(&b)) // Benchmarking.
                || a >= 224)
        }
        IpAddr::V6(address) => {
            let [a, b, ..] = address.segments();
            // Only 2000::/3 is global unicast; Teredo and 6to4 inside it embed IPv4 addresses.
            (0x2000..0x4000).contains(&a) && a != 0x2002 && !(a == 0x2001 && (b == 0 || b == 0xdb8))
        }
    }
}

/// Resolves names to public addresses only, so a DNS change cannot redirect a saved URL inward.
/// Clients do not resolve IP literals, which must be checked before they are saved.
pub struct PublicResolver;

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|address| is_public(address.ip()))
                .collect();
            if addresses.is_empty() {
                return Err("Host has no public address".into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}
