use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::Arc,
    time::Duration,
};

use ipnet::IpNet;
use reqwest::{
    Client, Url,
    dns::{Addrs, Name, Resolve, Resolving},
};
use url::Host;

const BLOCKED: &str = "HTTP destination outside allowed networks; use HTTPS";

fn permitted(ip: IpAddr) -> bool {
    const PRIVATE: [IpNet; 4] = [
        IpNet::new_assert(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 0)), 8),
        IpNet::new_assert(IpAddr::V4(Ipv4Addr::new(172, 16, 0, 0)), 12),
        IpNet::new_assert(IpAddr::V4(Ipv4Addr::new(192, 168, 0, 0)), 16),
        IpNet::new_assert(IpAddr::V6(Ipv6Addr::new(0xfc00, 0, 0, 0, 0, 0, 0, 0)), 7),
    ];
    let ip = ip.to_canonical();
    ip.is_loopback() || PRIVATE.iter().any(|net| net.contains(&ip))
}

struct PrivateDns;

impl Resolve for PrivateDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(checked_addresses(addresses)?)
        })
    }
}

// Give reqwest exactly the answers we checked, without a second lookup.
fn checked_addresses(addresses: impl Iterator<Item = SocketAddr>) -> Result<Addrs, &'static str> {
    let addresses: Vec<_> = addresses.collect();
    if addresses.is_empty() || addresses.iter().any(|addr| !permitted(addr.ip())) {
        return Err(BLOCKED);
    }
    Ok(Box::new(addresses.into_iter()))
}

pub fn client(origin: &Url, allow_http: bool) -> Result<Client, &'static str> {
    let mut builder = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(120));
    if origin.scheme() == "http" && !allow_http {
        // IP literals bypass the connector's DNS resolver.
        match origin.host() {
            Some(Host::Domain(_)) => builder = builder.dns_resolver(Arc::new(PrivateDns)),
            Some(Host::Ipv4(ip)) if permitted(ip.into()) => (),
            Some(Host::Ipv6(ip)) if permitted(ip.into()) => (),
            _ => return Err(BLOCKED),
        }
    }
    builder.build().map_err(|_| "cannot initialize HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_loopback_and_private_addresses_allow_plaintext_by_default() {
        for host in [
            "127.0.0.2",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.254",
            "192.168.1.1",
            "[::1]",
            "[fc00::1]",
            "[fdff::1]",
            "[::ffff:10.1.2.3]",
        ] {
            client(&Url::parse(&format!("http://{host}")).unwrap(), false).unwrap();
        }
        for host in [
            "8.8.8.8",
            "172.15.255.255",
            "172.32.0.0",
            "169.254.1.1",
            "0.0.0.0",
            "[fe80::1]",
            "[2001:db8::1]",
            "[::ffff:8.8.8.8]",
        ] {
            let mut origin = Url::parse(&format!("http://{host}")).unwrap();
            assert_eq!(client(&origin, false).unwrap_err(), BLOCKED);
            client(&origin, true).unwrap();
            origin.set_scheme("https").unwrap();
            client(&origin, false).unwrap();
        }
    }

    #[test]
    fn reject_entire_dns_answer_if_any_address_is_disallowed() {
        let local = "10.0.0.1:0".parse().unwrap();
        let public = "[2606:4700:4700::1111]:0".parse().unwrap();
        assert!(checked_addresses([local].into_iter()).unwrap().eq([local]));
        assert!(checked_addresses([local, public].into_iter()).is_err());
        assert!(checked_addresses([public].into_iter()).is_err());
        assert!(checked_addresses(std::iter::empty()).is_err());
    }
}
