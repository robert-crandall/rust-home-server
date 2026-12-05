use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::Policy;
use url::{Host, Url};

pub const MAX_ENDPOINT_LEN: usize = 4096;

/// Validates that a push endpoint is an `https://` public URL without userinfo,
/// fragments, localhost/internal names, disallowed IP literals, or invalid ports.
///
/// This runs both at subscription save time (giving callers an immediate 422)
/// and before every outbound send (guarding IP literals, which bypass `reqwest`'s
/// custom DNS resolver).
pub fn validate_endpoint(raw: &str) -> Result<Url, String> {
    if raw.is_empty() || raw.len() > MAX_ENDPOINT_LEN {
        return Err("endpoint must be a non-empty https URL (max 4096 chars)".to_string());
    }
    if raw != raw.trim() || raw.bytes().any(|b| b.is_ascii_control()) {
        return Err(
            "endpoint must not contain leading/trailing whitespace or control characters"
                .to_string(),
        );
    }

    let url = Url::parse(raw).map_err(|_| "endpoint is not a valid URL".to_string())?;
    if url.scheme() != "https" {
        return Err("endpoint must be an https URL".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("endpoint must not contain userinfo".to_string());
    }
    if url.fragment().is_some() {
        return Err("endpoint must not contain a fragment".to_string());
    }
    if let Some(port) = url.port()
        && port == 0
    {
        return Err("endpoint port is out of range".to_string());
    }

    let Some(host) = url.host() else {
        return Err("endpoint must have a host".to_string());
    };
    match host {
        Host::Ipv4(v4) => {
            if is_disallowed_ip(IpAddr::V4(v4)) {
                return Err("endpoint host is not allowed".to_string());
            }
        }
        Host::Ipv6(v6) => {
            if is_disallowed_ip(IpAddr::V6(v6)) {
                return Err("endpoint host is not allowed".to_string());
            }
        }
        Host::Domain(domain) => {
            let trimmed = domain.trim_end_matches('.');
            if trimmed.is_empty() {
                return Err("endpoint must have a host".to_string());
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower == "localhost"
                || lower.ends_with(".localhost")
                || lower.ends_with(".local")
                || lower.ends_with(".internal")
                || !lower.contains('.')
            {
                return Err("endpoint host is not allowed".to_string());
            }
            if let Ok(ip) = trimmed.parse::<IpAddr>()
                && is_disallowed_ip(ip)
            {
                return Err("endpoint host is not allowed".to_string());
            }
        }
    }

    Ok(url)
}

/// Returns `true` for any non-public IP address (loopback, RFC 1918 private,
/// CGNAT/shared space, link-local / cloud metadata, unspecified, multicast,
/// documentation, benchmarking, reserved, NAT64, ULA, or non-global IPv6).
pub fn is_disallowed_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_disallowed_ipv4(v4),
        IpAddr::V6(v6) => is_disallowed_ipv6(v6),
    }
}

fn is_disallowed_ipv4(v4: Ipv4Addr) -> bool {
    let [a, b, c, _] = v4.octets();
    // 0.0.0.0/8 ("this network", includes 0.0.0.0)
    if a == 0 {
        return true;
    }
    // 10.0.0.0/8 (RFC 1918)
    if a == 10 {
        return true;
    }
    // 100.64.0.0/10 (RFC 6598 CGNAT / shared address space)
    if a == 100 && (64..=127).contains(&b) {
        return true;
    }
    // 127.0.0.0/8 (loopback)
    if a == 127 {
        return true;
    }
    // 169.254.0.0/16 (link-local, incl. cloud metadata 169.254.169.254)
    if a == 169 && b == 254 {
        return true;
    }
    // 172.16.0.0/12 (RFC 1918)
    if a == 172 && (16..=31).contains(&b) {
        return true;
    }
    // 192.0.0.0/24 (IETF protocol assignments)
    // 192.0.2.0/24 (TEST-NET-1)
    if a == 192 && b == 0 && (c == 0 || c == 2) {
        return true;
    }
    // 192.88.99.0/24 (deprecated 6to4 relay anycast)
    if a == 192 && b == 88 && c == 99 {
        return true;
    }
    // 192.168.0.0/16 (RFC 1918)
    if a == 192 && b == 168 {
        return true;
    }
    // 198.18.0.0/15 (benchmarking)
    if a == 198 && (b == 18 || b == 19) {
        return true;
    }
    // 198.51.100.0/24 (TEST-NET-2)
    if a == 198 && b == 51 && c == 100 {
        return true;
    }
    // 203.0.113.0/24 (TEST-NET-3)
    if a == 203 && b == 0 && c == 113 {
        return true;
    }
    // 224.0.0.0/4 (multicast) and 240.0.0.0/4 (reserved + 255.255.255.255 broadcast)
    if a >= 224 {
        return true;
    }
    false
}

fn is_disallowed_ipv6(v6: Ipv6Addr) -> bool {
    // Unwrap IPv4-mapped IPv6 (::ffff:a.b.c.d) and apply the IPv4 policy directly.
    if let Some(v4) = v6.to_ipv4_mapped() {
        return is_disallowed_ipv4(v4);
    }
    let s = v6.segments();
    // Require global unicast 2000::/3 (blocks ::, ::1, deprecated ::a.b.c.d,
    // NAT64 64:ff9b::/96 & 64:ff9b:1::/48, discard 100::/64, ULA fc00::/7,
    // link-local fe80::/10, deprecated site-local fec0::/10, multicast ff00::/8).
    if (s[0] & 0xe000) != 0x2000 {
        return true;
    }
    // 2001::/23 (IETF protocol assignments, Teredo 2001:0::/32, benchmarking 2001:2::/48, ORCHID)
    if s[0] == 0x2001 && (s[1] & 0xfe00) == 0x0000 {
        return true;
    }
    // 2001:db8::/32 (documentation)
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return true;
    }
    // 2002::/16 (6to4 embeds arbitrary IPv4)
    if s[0] == 0x2002 {
        return true;
    }
    false
}

trait HostLookup: Send + Sync {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'a>>;
}

struct SystemLookup;

impl HostLookup for SystemLookup {
    fn lookup<'a>(
        &'a self,
        host: &'a str,
    ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'a>> {
        Box::pin(async move {
            let addrs = tokio::net::lookup_host((host, 0)).await?;
            Ok(addrs.map(|sa| sa.ip()).collect())
        })
    }
}

/// `reqwest` DNS resolver that refuses to return any address if *any* resolved
/// IP falls in a disallowed range, then hands the exact vetted IPs to hyper so
/// a DNS rebind between lookup and connect cannot slip through.
pub struct SsrfSafeResolver {
    lookup: Arc<dyn HostLookup>,
}

impl SsrfSafeResolver {
    pub fn system() -> Self {
        Self {
            lookup: Arc::new(SystemLookup),
        }
    }

    async fn resolve_host(&self, host: &str) -> Result<Vec<SocketAddr>, io::Error> {
        let ips = self.lookup.lookup(host).await?;
        if ips.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("no addresses resolved for {host}"),
            ));
        }
        for &ip in &ips {
            if is_disallowed_ip(ip) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to connect to disallowed address {ip}"),
                ));
            }
        }
        Ok(ips.into_iter().map(|ip| SocketAddr::new(ip, 0)).collect())
    }
}

impl Resolve for SsrfSafeResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let lookup = Arc::clone(&self.lookup);
        Box::pin(async move {
            let resolver = SsrfSafeResolver { lookup };
            let addrs = resolver.resolve_host(name.as_str()).await?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

/// Builds an outbound HTTP client hardened for Web Push delivery:
/// - Dial-time SSRF DNS resolver blocking non-public resolved IPs.
/// - `.no_proxy()` so egress proxy env vars cannot bypass IP vetting.
/// - Redirects disabled (`Policy::none()`) to prevent redirect SSRF and VAPID header leaks.
/// - Bounded connect and total request timeouts.
pub fn build_hardened_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .dns_resolver(Arc::new(SsrfSafeResolver::system()))
        .no_proxy()
        .redirect(Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .timeout(Duration::from_secs(15))
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeLookup {
        ips: Vec<IpAddr>,
    }

    impl HostLookup for FakeLookup {
        fn lookup<'a>(
            &'a self,
            _host: &'a str,
        ) -> Pin<Box<dyn Future<Output = io::Result<Vec<IpAddr>>> + Send + 'a>> {
            let ips = self.ips.clone();
            Box::pin(async move { Ok(ips) })
        }
    }

    #[test]
    fn validates_public_https_endpoints_and_rejects_unsafe_urls() {
        for good in [
            "https://fcm.googleapis.com/fcm/send/abc123",
            "https://web.push.apple.com/QAA123",
            "https://updates.push.services.mozilla.com/wpush/v2/xyz",
            "https://push.example.com:8443/v1/sub",
            "https://93.184.216.34/push/sub",
            "https://[2606:2800:220:1:248:1893:25c8:1946]/push",
        ] {
            assert!(
                validate_endpoint(good).is_ok(),
                "expected valid endpoint: {good}"
            );
        }

        for bad in [
            "",
            "http://push.example.com/sub",
            "https://user:pass@push.example.com/sub",
            "https://push.example.com/sub#frag",
            "https://push.example.com:0/sub",
            "https://push.example.com:99999/sub",
            "https://localhost/sub",
            "https://localhost./sub",
            "https://foo.localhost/sub",
            "https://printer.local/sub",
            "https://service.internal/sub",
            "https://postgres/sub",
            "https://./sub",
            "https://127.0.0.1/sub",
            "https://10.0.0.5/sub",
            "https://100.64.0.1/sub",
            "https://169.254.169.254/latest/meta-data",
            "https://172.16.0.1/sub",
            "https://192.168.1.1/sub",
            "https://[::1]/sub",
            "https://[::ffff:127.0.0.1]/sub",
            "https://[::ffff:169.254.169.254]/sub",
            "https://[fc00::1]/sub",
            "https://[fe80::1]/sub",
            "https://[64:ff9b::1]/sub",
            "https://[2001:db8::1]/sub",
            " https://push.example.com/sub",
            "https://push.example.com/sub\n",
        ] {
            assert!(
                validate_endpoint(bad).is_err(),
                "expected rejected endpoint: {bad:?}"
            );
        }
    }

    #[test]
    fn ip_blocklist_covers_rfc6890_special_and_mapped_ranges() {
        for blocked in [
            "0.0.0.0",
            "0.1.2.3",
            "10.255.255.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.0.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:100.64.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::1",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(is_disallowed_ip(ip), "expected blocked IP: {blocked}");
        }

        for allowed in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.1",
            "::ffff:93.184.216.34",
            "2606:2800:220:1:248:1893:25c8:1946",
            "2001:4860:4860::8888",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(!is_disallowed_ip(ip), "expected allowed IP: {allowed}");
        }
    }

    #[tokio::test]
    async fn resolver_rejects_mixed_public_and_private_answers() {
        let mixed = SsrfSafeResolver {
            lookup: Arc::new(FakeLookup {
                ips: vec![
                    "93.184.216.34".parse().unwrap(),
                    "10.0.0.1".parse().unwrap(),
                ],
            }),
        };
        let err = mixed.resolve_host("rebind.example.com").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        let empty = SsrfSafeResolver {
            lookup: Arc::new(FakeLookup { ips: vec![] }),
        };
        let err = empty.resolve_host("missing.example.com").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let public_only = SsrfSafeResolver {
            lookup: Arc::new(FakeLookup {
                ips: vec![
                    "93.184.216.34".parse().unwrap(),
                    "2606:2800:220:1:248:1893:25c8:1946".parse().unwrap(),
                ],
            }),
        };
        let addrs = public_only.resolve_host("push.example.com").await.unwrap();
        assert_eq!(addrs.len(), 2);
        assert_eq!(addrs[0].ip().to_string(), "93.184.216.34");
        assert_eq!(
            addrs[1].ip().to_string(),
            "2606:2800:220:1:248:1893:25c8:1946"
        );
    }
}
