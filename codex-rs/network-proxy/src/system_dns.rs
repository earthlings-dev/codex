//! Use the OS resolver for macOS split DNS and to avoid explicit UDP port
//! binds that trigger Windows Firewall prompts during outbound lookups.

use rama_core::bytes::Bytes;
use rama_core::futures::Stream;
use rama_core::futures::TryStreamExt as _;
use rama_core::futures::stream;
use rama_dns::client::resolver::DnsAddressResolver;
use rama_dns::client::resolver::DnsResolver;
use rama_dns::client::resolver::DnsTxtResolver;
use rama_net::address::Domain;
use std::io;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use tokio::net::lookup_host;

#[derive(Clone)]
pub(crate) struct SystemDnsResolver;

fn lookup<T: Send + 'static>(
    domain: Domain,
    select: impl Fn(IpAddr) -> Option<T> + Send + 'static,
) -> impl Stream<Item = io::Result<T>> + Send {
    stream::once(async move {
        let addresses = lookup_host((lookup_name(&domain), 0)).await?;
        Ok::<_, io::Error>(stream::iter(
            addresses.filter_map(move |addr| select(addr.ip()).map(Ok)),
        ))
    })
    .try_flatten()
}

impl DnsAddressResolver for SystemDnsResolver {
    type Error = io::Error;

    fn lookup_ipv4(&self, domain: Domain) -> impl Stream<Item = io::Result<Ipv4Addr>> + Send + '_ {
        lookup(domain, |addr| match addr {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
    }

    fn lookup_ipv6(&self, domain: Domain) -> impl Stream<Item = io::Result<Ipv6Addr>> + Send + '_ {
        lookup(domain, |addr| match addr {
            IpAddr::V4(_) => None,
            IpAddr::V6(ip) => Some(ip),
        })
    }
}

impl DnsTxtResolver for SystemDnsResolver {
    type Error = io::Error;

    fn lookup_txt(&self, _domain: Domain) -> impl Stream<Item = io::Result<Bytes>> + Send + '_ {
        // TCP connectors only need address lookups. Do not silently fall back to
        // a resolver with different DNS routing for unsupported record types.
        stream::once(std::future::ready(Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "the system address resolver does not support TXT lookups",
        ))))
    }
}

impl DnsResolver for SystemDnsResolver {}

#[cfg(windows)]
fn lookup_name(domain: &Domain) -> String {
    // Hickory queried absolute names. A Windows search suffix could turn an
    // allowed short name into a denied host after the proxy checked policy.
    format!("{}.", domain.as_str().trim_end_matches('.'))
}

#[cfg(target_os = "macos")]
fn lookup_name(domain: &Domain) -> &str {
    domain.as_str()
}

#[cfg(test)]
#[path = "system_dns_tests.rs"]
mod tests;
