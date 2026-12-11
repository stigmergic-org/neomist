use eyre::{Result, WrapErr, ensure};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;
use url::{Host, Url};

const MAX_GATEWAY_BODY_BYTES: usize = 2 * 1024 * 1024;

pub(crate) fn build_ccip_gateway_client() -> Result<reqwest::Client> {
    // Contract-provided URLs must not inherit redirects or system proxies, since
    // either may bypass the address checked by our DNS resolver.
    reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(PublicDns))
        .timeout(Duration::from_secs(10))
        .build()
        .wrap_err("Failed to build CCIP-Read gateway client")
}

pub(super) fn parse_gateway_url(url: &str) -> Result<Url> {
    let url = Url::parse(url).wrap_err("Invalid CCIP-Read gateway URL")?;
    let public_host = match url.host() {
        Some(Host::Domain(domain)) => is_public_domain(domain),
        Some(Host::Ipv4(ip)) => is_public_ip(ip.into()),
        Some(Host::Ipv6(ip)) => is_public_ip(ip.into()),
        None => false,
    };
    ensure!(
        url.scheme() == "https"
            && public_host
            && url.username().is_empty()
            && url.password().is_none(),
        "CCIP-Read gateway must use a public HTTPS URL without credentials"
    );
    Ok(url)
}

fn is_public_domain(domain: &str) -> bool {
    let domain = domain.trim_end_matches('.');
    domain.contains('.')
        && ![".localhost", ".local", ".internal", ".home.arpa"]
            .iter()
            .any(|suffix| domain.ends_with(suffix))
}

struct PublicDns;

impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let host = name.as_str();
            if !is_public_domain(host) {
                return Err(
                    io::Error::other("CCIP-Read gateway requires a public hostname").into(),
                );
            }
            // Return only the addresses checked here; the HTTP connector must
            // not look up the hostname again before connecting.
            let addresses: Vec<_> = tokio::net::lookup_host((host, 0))
                .await?
                .filter(|addr| is_public_ip(addr.ip()))
                .collect();
            if addresses.is_empty() {
                return Err(io::Error::other("CCIP-Read gateway has no public IP address").into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !ip.is_broadcast()
                && !matches!(
                    ip.octets(),
                    [0 | 224..=255, ..]
                        | [100, 64..=127, ..] // shared address space
                        | [192, 0, 0, _] | [192, 88, 99, _] // protocol assignments
                        | [198, 18 | 19, ..] // benchmarking
                )
        }
        IpAddr::V6(ip) => {
            let [first, second, ..] = ip.segments();
            first & 0xe000 == 0x2000 // global unicast
                && !(first == 0x2001 && (second <= 0x01ff || second == 0x0db8))
                && first != 0x2002 // 6to4 transition addresses
                && first != 0x3fff // documentation
        }
    }
}

pub(super) async fn read_gateway_body(mut response: reqwest::Response) -> Result<Vec<u8>> {
    ensure!(
        response
            .content_length()
            .is_none_or(|len| len <= MAX_GATEWAY_BODY_BYTES as u64),
        "CCIP-Read gateway response is too large"
    );
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .wrap_err("Failed to read CCIP-Read response")?
    {
        ensure!(
            chunk.len() <= MAX_GATEWAY_BODY_BYTES - body.len(),
            "CCIP-Read gateway response is too large"
        );
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_public_ip_addresses() {
        for ip in [
            "0.0.0.0",
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "224.0.0.1",
            "::",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.1.1.1", "2606:4700:4700::1111"] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn rejects_urls_that_bypass_public_https_policy() {
        for url in [
            "http://example.org",
            "x-batch-gateway:true",
            "https://127.1/",
            "https://[::ffff:127.0.0.1]/",
            "https://api.localhost./",
            "https://intranet/",
            "https://user:pass@example.org",
        ] {
            assert!(parse_gateway_url(url).is_err(), "{url}");
        }
        assert!(parse_gateway_url("https://ccip-v3.ens.xyz/").is_ok());
    }
}
