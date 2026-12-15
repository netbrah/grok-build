//! Address policy for OAuth HTTP requests (stub: allows everything; the red commit's tests pin the real policy).

use std::net::IpAddr;
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddressClass {
    Public,
    Loopback,
    Private,
    Blocked,
}

impl AddressClass {
    pub(crate) fn of(_addr: IpAddr) -> Self {
        Self::Public
    }
}

#[derive(Clone)]
pub(crate) struct MetadataAddressResolver {
    lookup: Arc<dyn Resolve>,
}

impl MetadataAddressResolver {
    pub(crate) fn new(_base_url: &Url) -> Self {
        Self::with_lookup(_base_url, Arc::new(SystemResolver))
    }

    pub(crate) fn with_lookup(_base_url: &Url, lookup: Arc<dyn Resolve>) -> Self {
        Self { lookup }
    }

    pub(crate) fn with_proxy_hosts(self, _proxies: impl IntoIterator<Item = String>) -> Self {
        self
    }

    pub(crate) fn allows_url(&self, _url: &Url) -> bool {
        true
    }

    #[cfg(test)]
    pub(crate) fn with_base_classes(self, _classes: Vec<AddressClass>) -> Self {
        self
    }
}

impl Resolve for MetadataAddressResolver {
    fn resolve(&self, name: Name) -> Resolving {
        self.lookup.resolve(name)
    }
}

struct SystemResolver;

impl Resolve for SystemResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs = tokio::task::spawn_blocking(move || {
                std::net::ToSocketAddrs::to_socket_addrs(&(host.as_str(), 0))
            })
            .await??;
            Ok(Box::new(addrs) as Addrs)
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;
