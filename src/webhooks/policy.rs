//! The SSRF guard of webhook targets (`WebhookUrlPolicy`, `WebhookAddressRules`). Applied when
//! a subscription is created or updated and again right before every delivery, which then
//! connects to exactly the addresses it vetted, so a DNS answer that changes between the checks
//! cannot redirect a delivery into the internal network.
//!
//! A URL is accepted only when it is http(s) (http can be switched off), has no user info,
//! targets port 80, 443 or a configured extra port, names a host with at least one dot that is
//! not `localhost`, `*.localhost`, `*.local` or `*.internal`, and every address the host
//! resolves to is public.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use reqwest::Url;

use crate::config::WebhookConfig;

const MAX_URL_LENGTH: usize = 2048;
const BLOCKED_SUFFIXES: [&str; 3] = [".localhost", ".local", ".internal"];

/// A vetted target: the URL, its host, and the addresses (with the port) to connect to.
#[derive(Debug, Clone)]
pub(crate) struct Target {
    pub url: Url,
    pub host: String,
    pub addresses: Vec<SocketAddr>,
}

/// `WebhookUrlPolicy.check`: the target, or why it is refused.
pub(crate) async fn check(config: &WebhookConfig, url: &str) -> Result<Target, String> {
    if url.trim().is_empty() {
        return Err("URL is required".into());
    }
    if url.encode_utf16().count() > MAX_URL_LENGTH {
        return Err(format!("URL must be at most {MAX_URL_LENGTH} characters"));
    }
    let trimmed = crate::validation::java_trim(url);
    if trimmed.contains(|c: char| c.is_whitespace() || c.is_control()) {
        return Err("URL is not valid".into());
    }
    let Ok(parsed) = Url::parse(trimmed) else {
        return Err(if trimmed.contains("://") {
            "URL is not valid".into()
        } else {
            "URL must be absolute, for example https://example.com/hook".into()
        });
    };
    let scheme = parsed.scheme().to_ascii_lowercase();
    if parsed.cannot_be_a_base() || !trimmed.contains("://") {
        return Err("URL must be absolute, for example https://example.com/hook".into());
    }
    if scheme != "https" && scheme != "http" {
        return Err("URL must use http or https".into());
    }
    if scheme == "http" && !config.allow_http {
        return Err("URL must use https".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain credentials".into());
    }
    let host = host(&parsed, trimmed)?;
    let https = scheme == "https";
    let port = parsed.port().unwrap_or(if https { 443 } else { 80 });
    let addresses = resolve(&host, port).await?;
    if port != 80 && port != 443 && !config.allowed_ports.contains(&port) {
        return Err(format!("URL port {port} is not allowed; use 80 or 443"));
    }
    for address in &addresses {
        if let Some(reason) = blocked_reason(address.ip()) {
            return Err(format!(
                "Host {host} resolves to {reason}; webhooks can only call public addresses"
            ));
        }
    }
    Ok(Target {
        url: parsed,
        host,
        addresses,
    })
}

/// The host as written (`URI.getHost`), lower-cased: the parser would rewrite IPv6 and
/// numeric forms (`::ffff:10.0.0.1` to `::ffff:a00:1`), which Java's messages do not.
fn raw_host(url: &str) -> Option<&str> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host_port.starts_with('[') {
        return host_port.find(']').map(|end| &host_port[..=end]);
    }
    Some(host_port.split(':').next().unwrap_or(host_port))
}

fn host(url: &Url, text: &str) -> Result<String, String> {
    let Some(host) = url.host_str().filter(|host| !host.is_empty()) else {
        return Err("URL must name a host".into());
    };
    let mut host = raw_host(text)
        .filter(|raw| !raw.is_empty())
        .unwrap_or(host)
        .to_lowercase();
    if host.starts_with('[') && host.ends_with(']') {
        return Ok(host[1..host.len() - 1].to_owned());
    }
    while host.ends_with('.') {
        host.pop();
    }
    if host == "localhost" || BLOCKED_SUFFIXES.iter().any(|suffix| host.ends_with(suffix)) {
        return Err(format!(
            "Host {host} is internal; webhooks can only call public hosts"
        ));
    }
    if !host.contains('.') {
        return Err(format!(
            "Host {host} is not a fully qualified domain name; webhooks can only call public hosts"
        ));
    }
    Ok(host)
}

async fn resolve(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    let unresolved = || format!("Host {host} cannot be resolved");
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let found: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| unresolved())?
        .collect();
    if found.is_empty() {
        return Err(unresolved());
    }
    Ok(found)
}

/// `WebhookAddressRules.blockedReason`.
#[must_use]
pub(crate) fn blocked_reason(address: IpAddr) -> Option<&'static str> {
    match address {
        IpAddr::V4(v4) => ipv4_reason(v4),
        IpAddr::V6(v6) => ipv6_reason(v6),
    }
}

fn in_v4(address: Ipv4Addr, network: [u8; 4], prefix: u32) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix)
    };
    u32::from(address) & mask == u32::from(Ipv4Addr::from(network)) & mask
}

fn ipv4_reason(address: Ipv4Addr) -> Option<&'static str> {
    const RANGES: [([u8; 4], u32, &str); 14] = [
        ([0, 0, 0, 0], 8, "an unspecified address"),
        ([10, 0, 0, 0], 8, "a private address"),
        ([100, 64, 0, 0], 10, "a carrier-grade NAT address"),
        ([127, 0, 0, 0], 8, "a loopback address"),
        ([169, 254, 0, 0], 16, "a link-local address"),
        ([172, 16, 0, 0], 12, "a private address"),
        ([192, 0, 0, 0], 24, "a reserved address"),
        ([192, 0, 2, 0], 24, "a documentation address"),
        ([192, 168, 0, 0], 16, "a private address"),
        ([198, 18, 0, 0], 15, "a reserved address"),
        ([198, 51, 100, 0], 24, "a documentation address"),
        ([203, 0, 113, 0], 24, "a documentation address"),
        ([224, 0, 0, 0], 4, "a multicast address"),
        ([240, 0, 0, 0], 4, "a reserved address"),
    ];
    if address == Ipv4Addr::BROADCAST {
        return Some("a broadcast address");
    }
    RANGES
        .iter()
        .find(|(network, prefix, _)| in_v4(address, *network, *prefix))
        .map(|(_, _, reason)| *reason)
}

fn in_v6(address: Ipv6Addr, network: &str, prefix: u32) -> bool {
    let network: Ipv6Addr = network.parse().expect("a built-in range");
    let mask = if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - prefix)
    };
    u128::from(address) & mask == u128::from(network) & mask
}

fn ipv6_reason(address: Ipv6Addr) -> Option<&'static str> {
    const RANGES: [(&str, u32, &str); 10] = [
        ("::", 128, "an unspecified address"),
        ("::1", 128, "a loopback address"),
        ("100::", 64, "a reserved address"),
        ("64:ff9b:1::", 48, "a reserved address"),
        ("2001::", 32, "a reserved address"),
        ("2001:db8::", 32, "a documentation address"),
        ("fc00::", 7, "a unique-local address"),
        ("fe80::", 10, "a link-local address"),
        ("fec0::", 10, "a site-local address"),
        ("ff00::", 8, "a multicast address"),
    ];
    if let Some((_, _, reason)) = RANGES
        .iter()
        .find(|(network, prefix, _)| in_v6(address, network, *prefix))
    {
        return Some(reason);
    }
    let octets = address.octets();
    let embedded = |start: usize| {
        Ipv4Addr::new(
            octets[start],
            octets[start + 1],
            octets[start + 2],
            octets[start + 3],
        )
    };
    if in_v6(address, "::ffff:0:0", 96)
        || in_v6(address, "::", 96)
        || in_v6(address, "64:ff9b::", 96)
    {
        return ipv4_reason(embedded(12));
    }
    if in_v6(address, "2002::", 16) {
        return ipv4_reason(embedded(2));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_follow_the_java_rules() {
        let reason = |text: &str| blocked_reason(text.parse().unwrap());
        assert_eq!(reason("10.1.2.3"), Some("a private address"));
        assert_eq!(reason("169.254.169.254"), Some("a link-local address"));
        assert_eq!(reason("255.255.255.255"), Some("a broadcast address"));
        assert_eq!(reason("93.184.216.34"), None);
        assert_eq!(reason("::1"), Some("a loopback address"));
        assert_eq!(reason("::ffff:127.0.0.1"), Some("a loopback address"));
        assert_eq!(reason("2002:7f00:1::"), Some("a loopback address"));
        assert_eq!(reason("fd00::1"), Some("a unique-local address"));
        assert_eq!(reason("2606:4700::1111"), None);
    }

    #[tokio::test]
    async fn urls_follow_the_java_rules() {
        let config = WebhookConfig {
            enabled: true,
            allow_http: false,
            allowed_ports: vec![],
            timeout: std::time::Duration::from_secs(5),
            max_attempts: 8,
            initial_backoff: std::time::Duration::from_secs(60),
            auto_disable_after: 20,
            max_subscriptions_per_user: 5,
            max_inboxes_per_user: 3,
            inbox_request_limit: 50,
            async_dispatch: true,
            retry_enabled: true,
            retry_interval: std::time::Duration::from_secs(30),
            retry_initial_delay: std::time::Duration::from_secs(30),
            retry_batch_size: 20,
        };
        let refused = |url: &'static str| {
            let config = config.clone();
            async move { check(&config, url).await.unwrap_err() }
        };
        assert_eq!(
            refused("ftp://example.com").await,
            "URL must use http or https"
        );
        assert_eq!(refused("http://example.com").await, "URL must use https");
        assert_eq!(
            refused("https://u:p@example.com").await,
            "URL must not contain credentials"
        );
        assert_eq!(
            refused("https://localhost/x").await,
            "Host localhost is internal; webhooks can only call public hosts"
        );
        assert_eq!(
            refused("https://intranet/x").await,
            "Host intranet is not a fully qualified domain name; webhooks can only call public hosts"
        );
        assert_eq!(
            refused("https://10.0.0.1/x").await,
            "Host 10.0.0.1 resolves to a private address; webhooks can only call public addresses"
        );
        assert_eq!(
            refused("https://1.1.1.1:8443/x").await,
            "URL port 8443 is not allowed; use 80 or 443"
        );
        assert_eq!(
            refused("example.com/hook").await,
            "URL must be absolute, for example https://example.com/hook"
        );
        assert_eq!(
            refused("https://[::ffff:10.0.0.1]/x").await,
            "Host ::ffff:10.0.0.1 resolves to a private address; webhooks can only call public addresses"
        );
        assert!(check(&config, "https://1.1.1.1/hook").await.is_ok());
    }

    fn config(allow_http: bool, allowed_ports: Vec<u16>) -> WebhookConfig {
        let config = crate::config::Config::from_vars(
            [("SPRING_PROFILES_ACTIVE".to_owned(), "local".to_owned())].into(),
        )
        .unwrap();
        WebhookConfig {
            allow_http,
            allowed_ports,
            ..config.webhooks
        }
    }

    #[test]
    fn ipv4_ranges_cover_their_edges() {
        let reason = |text: &str| blocked_reason(text.parse().unwrap());
        assert_eq!(reason("0.0.0.0"), Some("an unspecified address"));
        assert_eq!(reason("100.64.0.0"), Some("a carrier-grade NAT address"));
        assert_eq!(
            reason("100.127.255.255"),
            Some("a carrier-grade NAT address")
        );
        assert_eq!(reason("100.128.0.0"), None);
        assert_eq!(reason("172.15.255.255"), None);
        assert_eq!(reason("172.16.0.0"), Some("a private address"));
        assert_eq!(reason("172.31.255.255"), Some("a private address"));
        assert_eq!(reason("172.32.0.0"), None);
        assert_eq!(reason("192.0.0.8"), Some("a reserved address"));
        assert_eq!(reason("192.0.2.1"), Some("a documentation address"));
        assert_eq!(reason("198.19.255.255"), Some("a reserved address"));
        assert_eq!(reason("198.20.0.0"), None);
        assert_eq!(reason("203.0.113.9"), Some("a documentation address"));
        assert_eq!(reason("224.0.0.1"), Some("a multicast address"));
        assert_eq!(reason("239.255.255.255"), Some("a multicast address"));
        assert_eq!(reason("240.0.0.1"), Some("a reserved address"));
        assert_eq!(reason("127.255.255.254"), Some("a loopback address"));
        assert_eq!(reason("8.8.8.8"), None);
    }

    #[test]
    fn ipv6_ranges_and_embedded_ipv4_addresses() {
        let reason = |text: &str| blocked_reason(text.parse().unwrap());
        assert_eq!(reason("::"), Some("an unspecified address"));
        assert_eq!(reason("fe80::1"), Some("a link-local address"));
        assert_eq!(reason("febf::1"), Some("a link-local address"));
        assert_eq!(reason("fec0::1"), Some("a site-local address"));
        assert_eq!(reason("ff02::1"), Some("a multicast address"));
        assert_eq!(reason("2001:db8::1"), Some("a documentation address"));
        assert_eq!(reason("2001::1"), Some("a reserved address"));
        assert_eq!(reason("100::1"), Some("a reserved address"));
        assert_eq!(reason("fbff::1"), None);
        // IPv4-compatible, NAT64 and 6to4 forms are judged by their IPv4 address.
        assert_eq!(reason("::10.0.0.1"), Some("a private address"));
        assert_eq!(reason("64:ff9b::a9fe:a9fe"), Some("a link-local address"));
        assert_eq!(reason("64:ff9b::808:808"), None);
        assert_eq!(reason("2002:c0a8:101::"), Some("a private address"));
        assert_eq!(reason("2002:808:808::"), None);
        assert_eq!(reason("::ffff:8.8.8.8"), None);
    }

    #[test]
    fn raw_hosts_are_taken_as_written() {
        assert_eq!(raw_host("https://Example.COM:8443/x"), Some("Example.COM"));
        assert_eq!(raw_host("https://u:p@h.io/x"), Some("h.io"));
        assert_eq!(raw_host("https://[::1]:443/x"), Some("[::1]"));
        assert_eq!(raw_host("https://[::1"), None);
        assert_eq!(raw_host("https://h.io?x#y"), Some("h.io"));
        assert_eq!(raw_host("no-scheme"), None);
    }

    #[tokio::test]
    async fn internal_names_and_malformed_urls_are_refused() {
        let strict = config(false, vec![]);
        let refused = |url: &'static str| {
            let config = strict.clone();
            async move { check(&config, url).await.unwrap_err() }
        };
        assert_eq!(refused("  ").await, "URL is required");
        assert_eq!(
            refused("https://svc.internal/x").await,
            "Host svc.internal is internal; webhooks can only call public hosts"
        );
        assert_eq!(
            refused("https://printer.local./x").await,
            "Host printer.local is internal; webhooks can only call public hosts"
        );
        assert_eq!(
            refused("https://app.localhost/x").await,
            "Host app.localhost is internal; webhooks can only call public hosts"
        );
        assert_eq!(
            refused("https://LOCALHOST/x").await,
            "Host localhost is internal; webhooks can only call public hosts"
        );
        assert_eq!(refused("https://exa mple.com").await, "URL is not valid");
        assert_eq!(refused("https://a.com/\u{0007}x").await, "URL is not valid");
        assert_eq!(refused("https://").await, "URL is not valid");
        assert_eq!(
            refused("mailto:a@b.com").await,
            "URL must be absolute, for example https://example.com/hook"
        );
        assert_eq!(
            refused("https://user@example.com").await,
            "URL must not contain credentials"
        );
        let long: &'static str =
            Box::leak(format!("https://a.com/{}", "x".repeat(2040)).into_boxed_str());
        assert_eq!(refused(long).await, "URL must be at most 2048 characters");
    }

    #[tokio::test]
    async fn http_and_extra_ports_follow_the_configuration() {
        let relaxed = config(true, vec![8443]);
        let target = check(&relaxed, " http://1.1.1.1/hook ").await.unwrap();
        assert_eq!(target.host, "1.1.1.1");
        assert_eq!(target.addresses, vec!["1.1.1.1:80".parse().unwrap()]);
        let target = check(&relaxed, "https://1.1.1.1:8443/hook").await.unwrap();
        assert_eq!(target.addresses[0].port(), 8443);
        assert_eq!(
            check(&relaxed, "https://1.1.1.1:9000/").await.unwrap_err(),
            "URL port 9000 is not allowed; use 80 or 443"
        );
        let target = check(&relaxed, "https://[2606:4700::1111]/").await.unwrap();
        assert_eq!(target.host, "2606:4700::1111");
        assert_eq!(
            check(&relaxed, "http://127.0.0.1/").await.unwrap_err(),
            "Host 127.0.0.1 resolves to a loopback address; webhooks can only call public addresses"
        );
    }
}
