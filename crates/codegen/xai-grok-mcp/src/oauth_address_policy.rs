// SPDX-License-Identifier: Apache-2.0
//
// Derived from rmcp 3.12.0 (https://github.com/modelcontextprotocol/rust-sdk), crate `rmcp`:
//   - src/transport/auth/metadata_resolver.rs (AddressClass, MetadataAddressResolver, SystemResolver, literal_ip, normalize_host)
//   - src/transport/auth.rs (is_disallowed_metadata_ipv4/ipv6, embedded_ipv4, is_loopback_metadata_host)
// rmcp is licensed under the Apache License, Version 2.0 (some earlier contributions remain under MIT); its LICENSE
// states the transition. The Apache-2.0 text ships in THIRD-PARTY-NOTICES, Part II. rmcp ships no NOTICE file.
//
// Changes from the original: the helpers are free functions instead of `AuthorizationManager` associated functions;
// octet and segment access uses slice patterns to satisfy the crate's `indexing_slicing` deny; `allowing_private_addresses`
// is omitted (this crate never opts in to private authorization servers); the visibility is `pub(crate)`.
//
//! Address policy for OAuth HTTP requests, so the extra-CA client keeps the SSRF guard of rmcp's default client.
//!
//! Hosts named by discovered metadata may resolve to any public address. A loopback or private address is allowed only when the
//! base URL itself names one: a loopback or private IP literal, or `localhost`. The base host's DNS answers never widen the
//! policy, since the resource may control them. Link-local (including cloud instance metadata), unspecified, broadcast, multicast
//! and reserved addresses are never allowed. The base URL's own host is filtered too, so it cannot be rebound to an internal
//! address. Hosts of proxies named in the environment are not filtered: a proxied request resolves only the proxy's name.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

const PROXY_ENV_VARS: [&str; 6] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

impl AddressClass {
    pub(crate) fn of(addr: IpAddr) -> Self {
        let addr = match addr {
            IpAddr::V6(v6) => embedded_ipv4(v6).map_or(IpAddr::V6(v6), IpAddr::V4),
            v4 => v4,
        };
        match addr {
            IpAddr::V4(v4) => {
                let [o0, o1, _, _] = v4.octets();
                if !is_disallowed_ipv4(v4) {
                    Self::Public
                } else if v4.is_loopback() {
                    Self::Loopback
                } else if v4.is_private() || (o0 == 100 && (64..=127).contains(&o1)) {
                    Self::Private
                } else {
                    Self::Blocked
                }
            }
            IpAddr::V6(v6) => {
                let [s0, ..] = v6.segments();
                if !is_disallowed_ipv6(v6) {
                    Self::Public
                } else if v6.is_loopback() {
                    Self::Loopback
                } else if (s0 & 0xfe00) == 0xfc00 {
                    Self::Private
                } else {
                    Self::Blocked
                }
            }
        }
    }

    fn is_allowed(self, base_classes: &[AddressClass]) -> bool {
        match self {
            Self::Public => true,
            Self::Loopback | Self::Private => base_classes.contains(&self),
            Self::Blocked => false,
        }
    }
}

fn is_disallowed_ipv4(addr: Ipv4Addr) -> bool {
    let [o0, o1, _, _] = addr.octets();
    addr.is_private()
        || addr.is_loopback()
        || addr.is_link_local()
        || addr.is_broadcast()
        || addr.is_unspecified()
        || addr.is_multicast()
        || o0 == 0
        || (o0 == 100 && (64..=127).contains(&o1))
        || (o0 == 198 && matches!(o1, 18 | 19))
}

/// The IPv4 address embedded by IPv4-mapped, IPv4-compatible, NAT64 (`64:ff9b::/96`) and 6to4 (`2002::/16`) addresses.
/// Teredo and local-use NAT64 addresses are blocked outright instead.
fn embedded_ipv4(addr: Ipv6Addr) -> Option<Ipv4Addr> {
    let [a, b, c, d, e, f, g, h] = addr.segments();
    let low = Ipv4Addr::from((u32::from(g) << 16) | u32::from(h));
    match [a, b, c, d, e, f] {
        [0, 0, 0, 0, 0, 0xffff] | [0x64, 0xff9b, 0, 0, 0, 0] => Some(low),
        [0, 0, 0, 0, 0, 0] if !addr.is_loopback() && !addr.is_unspecified() => Some(low),
        [0x2002, ..] => Some(Ipv4Addr::from((u32::from(b) << 16) | u32::from(c))),
        _ => None,
    }
}

/// Only meaningful for addresses that embed no IPv4 address; callers map those through [`embedded_ipv4`] first.
fn is_disallowed_ipv6(addr: Ipv6Addr) -> bool {
    let [s0, s1, s2, ..] = addr.segments();
    addr.is_loopback()
        || addr.is_unspecified()
        || addr.is_multicast()
        || (s0 & 0xffc0) == 0xfe80
        || (s0 & 0xfe00) == 0xfc00
        || [s0, s1] == [0x2001, 0]
        || [s0, s1, s2] == [0x64, 0xff9b, 1]
}

fn is_loopback_host(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Host::Ipv4(addr) => addr.is_loopback(),
        Host::Ipv6(addr) => addr.is_loopback(),
    }
}

/// Resolves names with the operating system resolver.
struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs =
                tokio::task::spawn_blocking(move || (host.as_str(), 0).to_socket_addrs()).await??;
            Ok(Box::new(addrs) as Addrs)
        })
    }
}

/// Filters resolved addresses by the class of the base URL's host.
#[derive(Clone)]
pub(crate) struct MetadataAddressResolver {
    base_ip: Option<IpAddr>,
    unfiltered_hosts: Arc<[String]>,
    base_classes: Arc<[AddressClass]>,
    lookup: Arc<dyn Resolve>,
}

impl MetadataAddressResolver {
    /// The resolver for `base_url`, exempting the hosts of the proxies named in the environment.
    pub(crate) fn new(base_url: &Url) -> Self {
        Self::with_lookup(base_url, Arc::new(SystemResolver)).with_proxy_hosts(
            PROXY_ENV_VARS
                .iter()
                .filter_map(|var| std::env::var(var).ok()),
        )
    }

    pub(crate) fn with_lookup(base_url: &Url, lookup: Arc<dyn Resolve>) -> Self {
        let base_ip = literal_ip(base_url);
        let base_classes = match base_url.host() {
            Some(Host::Ipv4(v4)) => vec![AddressClass::of(IpAddr::V4(v4))],
            Some(Host::Ipv6(v6)) => vec![AddressClass::of(IpAddr::V6(v6))],
            Some(Host::Domain(domain)) if is_loopback_host(Host::Domain(domain)) => {
                vec![AddressClass::Loopback]
            }
            _ => Vec::new(),
        };
        Self {
            base_ip,
            unfiltered_hosts: Arc::new([]),
            base_classes: base_classes.into(),
            lookup,
        }
    }

    /// Exempts the hosts of proxy URLs, since a proxied request resolves only the proxy's name and the proxy resolves the target.
    pub(crate) fn with_proxy_hosts(mut self, proxies: impl IntoIterator<Item = String>) -> Self {
        let proxy_hosts = proxies.into_iter().filter_map(|proxy| {
            let proxy = if proxy.contains("://") {
                proxy
            } else {
                format!("http://{proxy}")
            };
            Url::parse(&proxy).ok()?.host_str().map(normalize_host)
        });
        self.unfiltered_hosts = self
            .unfiltered_hosts
            .iter()
            .cloned()
            .chain(proxy_hosts)
            .collect();
        self
    }

    /// Applies the policy to an IP-literal host, which reqwest connects to without resolving. The base URL's own literal is always allowed.
    pub(crate) fn allows_url(&self, url: &Url) -> bool {
        match literal_ip(url) {
            Some(ip) => {
                self.base_ip == Some(ip) || AddressClass::of(ip).is_allowed(&self.base_classes)
            }
            None => true,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_classes(mut self, classes: Vec<AddressClass>) -> Self {
        self.base_classes = classes.into();
        self
    }
}

impl Resolve for MetadataAddressResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let this = self.clone();
        Box::pin(async move {
            let host = normalize_host(name.as_str());
            let resolved: Vec<SocketAddr> = this.lookup.resolve(name).await?.collect();
            if this.unfiltered_hosts.contains(&host) {
                return Ok(Box::new(resolved.into_iter()) as Addrs);
            }

            let allowed: Vec<SocketAddr> = resolved
                .into_iter()
                .filter(|addr| AddressClass::of(addr.ip()).is_allowed(&this.base_classes))
                .collect();
            if allowed.is_empty() {
                tracing::warn!("rejecting every resolved address of `{host}` for OAuth requests");
                return Err(format!(
                    "no address of `{host}` is allowed for OAuth requests from this resource"
                )
                .into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

fn literal_ip(url: &Url) -> Option<IpAddr> {
    match url.host()? {
        Host::Ipv4(v4) => Some(IpAddr::V4(v4)),
        Host::Ipv6(v6) => Some(IpAddr::V6(v6)),
        Host::Domain(_) => None,
    }
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

#[cfg(test)]
pub(crate) mod tests;
