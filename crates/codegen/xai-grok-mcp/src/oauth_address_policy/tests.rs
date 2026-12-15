//! One test per address class, the resolver rules, and the IP-literal check.

use std::collections::HashMap;
use std::net::SocketAddr;

use super::*;

/// Answers each name with a fixed list of addresses.
pub(crate) struct StaticLookup(HashMap<String, Vec<IpAddr>>);

impl StaticLookup {
    pub(crate) fn with(entries: &[(&str, &[&str])]) -> Arc<Self> {
        let map = entries
            .iter()
            .map(|(name, ips)| {
                (
                    name.to_string(),
                    ips.iter().map(|ip| ip.parse().unwrap()).collect(),
                )
            })
            .collect();
        Arc::new(Self(map))
    }
}

impl Resolve for StaticLookup {
    fn resolve(&self, name: Name) -> Resolving {
        let addrs: Vec<SocketAddr> = self
            .0
            .get(name.as_str())
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|ip| (ip, 0).into())
            .collect();
        Box::pin(async move { Ok(Box::new(addrs.into_iter()) as Addrs) })
    }
}

fn assert_class(want: AddressClass, ips: &[&str]) {
    for ip in ips {
        assert_eq!(AddressClass::of(ip.parse().unwrap()), want, "{ip}");
    }
}

#[test]
fn public_addresses_are_public() {
    assert_class(
        AddressClass::Public,
        &[
            "192.0.2.1",
            "198.51.100.7",
            "203.0.113.9",
            "172.15.255.255",
            "172.32.0.1",
            "2001:db8::1",
        ],
    );
}

#[test]
fn rfc1918_private_ranges_are_private() {
    assert_class(
        AddressClass::Private,
        &["10.0.0.9", "172.16.0.1", "172.31.255.254", "192.168.1.1"],
    );
}

#[test]
fn ipv4_loopback_is_loopback() {
    assert_class(AddressClass::Loopback, &["127.0.0.1", "127.255.255.254"]);
}

#[test]
fn ipv4_link_local_including_instance_metadata_is_blocked() {
    assert_class(
        AddressClass::Blocked,
        &["169.254.169.254", "169.254.0.1", "169.254.255.254"],
    );
}

#[test]
fn ipv4_broadcast_is_blocked() {
    assert_class(AddressClass::Blocked, &["255.255.255.255"]);
}

#[test]
fn unspecified_addresses_are_blocked() {
    assert_class(AddressClass::Blocked, &["0.0.0.0", "::"]);
}

#[test]
fn multicast_addresses_are_blocked() {
    assert_class(
        AddressClass::Blocked,
        &["224.0.0.1", "239.255.255.250", "ff02::1", "ff0e::1"],
    );
}

#[test]
fn zero_slash_eight_is_blocked() {
    assert_class(AddressClass::Blocked, &["0.1.2.3", "0.255.255.255"]);
}

#[test]
fn shared_address_space_100_64_slash_10_is_private() {
    assert_class(AddressClass::Private, &["100.64.0.1", "100.127.255.254"]);
    assert_class(AddressClass::Public, &["100.63.255.255", "100.128.0.1"]);
}

#[test]
fn benchmarking_range_198_18_slash_15_is_blocked() {
    assert_class(AddressClass::Blocked, &["198.18.0.1", "198.19.255.254"]);
    assert_class(AddressClass::Public, &["198.17.255.255", "198.20.0.1"]);
}

#[test]
fn ipv6_loopback_is_loopback() {
    assert_class(AddressClass::Loopback, &["::1"]);
}

#[test]
fn ipv6_link_local_is_blocked() {
    assert_class(AddressClass::Blocked, &["fe80::1", "febf::1"]);
}

#[test]
fn ipv6_unique_local_is_private() {
    assert_class(AddressClass::Private, &["fc00::1", "fd12:3456::1"]);
}

#[test]
fn teredo_is_blocked_whatever_it_embeds() {
    assert_class(
        AddressClass::Blocked,
        &["2001:0:4136:e378:8000:63bf:3fff:fdd2", "2001:0:c000:201::1"],
    );
}

#[test]
fn nat64_well_known_prefix_follows_the_embedded_ipv4() {
    assert_class(AddressClass::Blocked, &["64:ff9b::a9fe:a9fe"]);
    assert_class(AddressClass::Private, &["64:ff9b::a00:9"]);
    assert_class(AddressClass::Loopback, &["64:ff9b::7f00:1"]);
    assert_class(AddressClass::Public, &["64:ff9b::c000:201"]);
}

#[test]
fn nat64_local_use_prefix_is_blocked() {
    assert_class(
        AddressClass::Blocked,
        &["64:ff9b:1::a9fe:a9fe", "64:ff9b:1::c000:201"],
    );
}

#[test]
fn ipv4_mapped_ipv6_follows_the_embedded_ipv4() {
    assert_class(AddressClass::Loopback, &["::ffff:127.0.0.1"]);
    assert_class(AddressClass::Private, &["::ffff:10.0.0.9"]);
    assert_class(AddressClass::Blocked, &["::ffff:169.254.169.254"]);
    assert_class(AddressClass::Public, &["::ffff:192.0.2.1"]);
}

#[test]
fn ipv4_compatible_ipv6_follows_the_embedded_ipv4() {
    assert_class(AddressClass::Blocked, &["::169.254.169.254"]);
    assert_class(AddressClass::Private, &["::10.0.0.9"]);
    assert_class(AddressClass::Public, &["::192.0.2.1"]);
}

#[test]
fn six_to_four_follows_the_embedded_ipv4() {
    assert_class(AddressClass::Blocked, &["2002:a9fe:a9fe::"]);
    assert_class(AddressClass::Loopback, &["2002:7f00:1::"]);
    assert_class(AddressClass::Private, &["2002:a00:9::1"]);
    assert_class(AddressClass::Public, &["2002:c000:201::"]);
}

async fn resolve(resolver: &MetadataAddressResolver, name: &str) -> Result<Vec<IpAddr>, String> {
    resolver
        .resolve(name.parse().unwrap())
        .await
        .map(|addrs| addrs.map(|addr| addr.ip()).collect())
        .map_err(|error| error.to_string())
}

fn resolver(base_url: &str, lookup: Arc<StaticLookup>) -> MetadataAddressResolver {
    MetadataAddressResolver::with_lookup(&Url::parse(base_url).unwrap(), lookup)
}

#[tokio::test]
async fn public_base_resolves_public_hosts_and_rejects_internal_ones() {
    let lookup = StaticLookup::with(&[
        ("auth.example.com", &["192.0.2.35"]),
        ("loopback.example.com", &["127.0.0.1"]),
        ("private.example.com", &["10.0.0.9"]),
        ("cgnat.example.com", &["100.64.0.7"]),
        ("metadata.example.com", &["169.254.169.254"]),
        ("mapped.example.com", &["::ffff:169.254.169.254"]),
        ("ula.example.com", &["fd00::1"]),
        ("v6loopback.example.com", &["::1"]),
        ("bench.example.com", &["198.18.0.1"]),
        ("multicast.example.com", &["224.0.0.1"]),
        ("unspecified.example.com", &["0.0.0.0"]),
    ]);
    let resolver = resolver("https://mcp.example.com/mcp", lookup);

    assert_eq!(
        resolve(&resolver, "auth.example.com").await.unwrap(),
        vec!["192.0.2.35".parse::<IpAddr>().unwrap()]
    );
    for name in [
        "loopback.example.com",
        "private.example.com",
        "cgnat.example.com",
        "metadata.example.com",
        "mapped.example.com",
        "ula.example.com",
        "v6loopback.example.com",
        "bench.example.com",
        "multicast.example.com",
        "unspecified.example.com",
    ] {
        assert!(
            resolve(&resolver, name).await.is_err(),
            "{name} was allowed"
        );
    }
}

#[tokio::test]
async fn mixed_answers_keep_only_the_allowed_addresses() {
    let lookup = StaticLookup::with(&[(
        "mixed.example.com",
        &["127.0.0.1", "192.0.2.35", "169.254.169.254"],
    )]);
    let resolver = resolver("https://mcp.example.com/mcp", lookup);

    assert_eq!(
        resolve(&resolver, "mixed.example.com").await.unwrap(),
        vec!["192.0.2.35".parse::<IpAddr>().unwrap()]
    );
}

#[tokio::test]
async fn loopback_base_allows_loopback_but_not_private_or_link_local() {
    let lookup = StaticLookup::with(&[
        ("local.example.com", &["127.0.0.1"]),
        ("private.example.com", &["10.0.0.9"]),
        ("metadata.example.com", &["169.254.169.254"]),
    ]);
    let resolver = resolver("http://127.0.0.1:3000/mcp", lookup);

    assert!(resolve(&resolver, "local.example.com").await.is_ok());
    assert!(resolve(&resolver, "private.example.com").await.is_err());
    assert!(resolve(&resolver, "metadata.example.com").await.is_err());
}

#[tokio::test]
async fn localhost_base_counts_as_loopback() {
    let lookup = StaticLookup::with(&[
        ("localhost", &["127.0.0.1"]),
        ("private.example.com", &["10.0.0.9"]),
    ]);
    let resolver = resolver("https://localhost:3000/mcp", lookup);

    assert!(resolve(&resolver, "localhost").await.is_ok());
    assert!(resolve(&resolver, "private.example.com").await.is_err());
}

#[tokio::test]
async fn private_base_allows_private_but_not_loopback_or_link_local() {
    let lookup = StaticLookup::with(&[
        ("sso.example.com", &["10.0.0.9"]),
        ("loopback.example.com", &["127.0.0.1"]),
        ("metadata.example.com", &["169.254.169.254"]),
    ]);
    let resolver = resolver("https://10.0.0.4/mcp", lookup);

    assert!(resolve(&resolver, "sso.example.com").await.is_ok());
    assert!(resolve(&resolver, "loopback.example.com").await.is_err());
    assert!(resolve(&resolver, "metadata.example.com").await.is_err());
}

#[tokio::test]
async fn base_host_answers_do_not_widen_the_policy() {
    let lookup = StaticLookup::with(&[
        ("mcp.example.com", &["192.0.2.34", "127.0.0.1", "10.0.0.1"]),
        ("loopback.example.com", &["127.0.0.1"]),
        ("private.example.com", &["10.0.0.9"]),
    ]);
    let resolver = resolver("https://mcp.example.com/mcp", lookup);

    assert_eq!(
        resolve(&resolver, "mcp.example.com").await.unwrap(),
        vec!["192.0.2.34".parse::<IpAddr>().unwrap()],
        "the base host's own internal answers are filtered too"
    );
    assert!(resolve(&resolver, "loopback.example.com").await.is_err());
    assert!(resolve(&resolver, "private.example.com").await.is_err());
}

#[tokio::test]
async fn proxy_hosts_are_exempt_from_the_filter() {
    let lookup = StaticLookup::with(&[
        ("proxy.example.com", &["10.0.0.9"]),
        ("other.example.com", &["10.0.0.9"]),
        ("proxy2.example.com", &["127.0.0.1"]),
        ("proxy3.example.com", &["169.254.169.254"]),
    ]);
    let resolver = resolver("https://mcp.example.com/mcp", lookup).with_proxy_hosts([
        "http://proxy.example.com:3128".to_string(),
        "proxy2.example.com:8080".to_string(),
        "socks5://PROXY3.example.com.:1080".to_string(),
        "not a url".to_string(),
    ]);

    assert!(resolve(&resolver, "proxy.example.com").await.is_ok());
    assert!(resolve(&resolver, "proxy2.example.com").await.is_ok());
    assert!(resolve(&resolver, "proxy3.example.com").await.is_ok());
    assert!(
        resolve(&resolver, "other.example.com").await.is_err(),
        "only the proxy hosts are exempt"
    );
}

#[test]
fn ip_literal_urls_follow_the_policy() {
    let allows = |base: &str, url: &str| {
        resolver(base, StaticLookup::with(&[])).allows_url(&Url::parse(url).unwrap())
    };

    for url in [
        "http://127.0.0.1:6379/",
        "http://[::1]:6379/",
        "http://10.0.0.1/token",
        "http://100.64.0.1/token",
        "http://169.254.169.254/latest/meta-data/",
        "http://[::ffff:169.254.169.254]/",
        "http://[fe80::1]/",
        "http://0.0.0.0/",
        "http://255.255.255.255/",
        "http://198.18.0.1/",
    ] {
        assert!(
            !allows("https://mcp.example.com/mcp", url),
            "{url} was allowed"
        );
    }
    assert!(allows(
        "https://mcp.example.com/mcp",
        "https://192.0.2.35/token"
    ));
    assert!(allows(
        "https://mcp.example.com/mcp",
        "https://auth.example.com/token"
    ));
    assert!(allows(
        "http://127.0.0.1:3000/mcp",
        "http://127.0.0.2:8080/token"
    ));
    assert!(
        !allows("http://127.0.0.1:3000/mcp", "http://10.0.0.1/token"),
        "a loopback base does not admit private literals"
    );
    assert!(allows(
        "http://0.0.0.0:3000/mcp",
        "http://0.0.0.0:3000/register"
    ));
    assert!(
        !allows("http://0.0.0.0:3000/mcp", "http://169.254.169.254/"),
        "the base's own literal is the only exception to a blocked class"
    );
}
