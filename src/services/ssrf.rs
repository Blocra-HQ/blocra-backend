//! Server-side request forgery guard for user-supplied sources.
//!
//! Every URL or database host a user connects goes through here:
//! - only `https` URLs (databases: any host, but the same address rules);
//! - the hostname is resolved once and every address is checked; private,
//!   loopback, link-local, CGNAT, multicast, unspecified, documentation,
//!   reserved, unique-local, IPv4-mapped/NAT64 forms of those, and cloud
//!   metadata addresses are refused;
//! - HTTP requests are pinned to the address that passed the check
//!   (`reqwest::ClientBuilder::resolve`), so a second DNS answer can't
//!   swap in an internal address; redirects are not followed; 10 s timeout;
//!   bodies are read in chunks and cut off at 2 MB.
//!
//! Operators can exempt exact hostnames (for example the demo merchant's
//! database inside docker compose) with `BLOCRA_PRIVATE_HOSTS_ALLOW`,
//! a comma-separated list. Nothing else bypasses the check.
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use crate::errors::AppError;

pub const HTTP_TIMEOUT: Duration = Duration::from_secs(10);
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Why an address is refused, or `None` if it is a public unicast address.
pub fn blocked_reason(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => blocked_v4(v4),
        IpAddr::V6(v6) => blocked_v6(v6),
    }
}

fn blocked_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let o = ip.octets();
    if ip.is_unspecified() || o[0] == 0 {
        return Some("unspecified or 'this network' address");
    }
    if ip.is_loopback() {
        return Some("loopback address");
    }
    if ip.is_private() {
        return Some("private network address");
    }
    if o[0] == 169 && o[1] == 254 {
        // Includes 169.254.169.254, the cloud metadata service.
        return Some("link-local or cloud metadata address");
    }
    if o[0] == 100 && (o[1] & 0xc0) == 64 {
        return Some("carrier-grade NAT address");
    }
    if o[0] == 192 && o[1] == 0 && o[2] == 0 {
        return Some("IETF protocol assignment address");
    }
    if ip.is_documentation() {
        return Some("documentation address");
    }
    if o[0] == 198 && (o[1] & 0xfe) == 18 {
        return Some("benchmarking address");
    }
    if ip.is_multicast() {
        return Some("multicast address");
    }
    if ip.is_broadcast() || o[0] >= 240 {
        return Some("reserved address");
    }
    None
}

fn blocked_v6(ip: Ipv6Addr) -> Option<&'static str> {
    if ip.is_unspecified() {
        return Some("unspecified address");
    }
    if ip.is_loopback() {
        return Some("loopback address");
    }
    if ip.is_multicast() {
        return Some("multicast address");
    }
    let s = ip.segments();
    // IPv4-mapped (::ffff:a.b.c.d) and IPv4-compatible (::a.b.c.d): judge the IPv4 address.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return blocked_v4(v4);
    }
    if s[0..6] == [0, 0, 0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        return blocked_v4(v4).or(Some("IPv4-compatible address"));
    }
    // NAT64 (64:ff9b::/96) carries an IPv4 address in the low 32 bits.
    if s[0] == 0x64 && s[1] == 0xff9b && s[2..6] == [0, 0, 0, 0] {
        let v4 = Ipv4Addr::new((s[6] >> 8) as u8, s[6] as u8, (s[7] >> 8) as u8, s[7] as u8);
        if let Some(r) = blocked_v4(v4) {
            return Some(r);
        }
    }
    if (s[0] & 0xfe00) == 0xfc00 {
        // fc00::/7, including AWS's metadata endpoint fd00:ec2::254.
        return Some("unique local address");
    }
    if (s[0] & 0xffc0) == 0xfe80 {
        return Some("link-local address");
    }
    if (s[0] & 0xffc0) == 0xfec0 {
        return Some("site-local address");
    }
    if s[0] == 0x2001 && s[1] == 0x0db8 {
        return Some("documentation address");
    }
    if s[0] == 0x2002 {
        // 6to4 embeds an IPv4 address in bits 16..48.
        let v4 = Ipv4Addr::new((s[1] >> 8) as u8, s[1] as u8, (s[2] >> 8) as u8, s[2] as u8);
        if let Some(r) = blocked_v4(v4) {
            return Some(r);
        }
    }
    if s[0] == 0x2001 && s[1] == 0 {
        return Some("Teredo address");
    }
    None
}

fn allowlisted(host: &str) -> bool {
    std::env::var("BLOCRA_PRIVATE_HOSTS_ALLOW")
        .ok()
        .map(|v| v.split(',').any(|h| !h.trim().is_empty() && h.trim().eq_ignore_ascii_case(host)))
        .unwrap_or(false)
}

/// Resolves `host:port` and returns the addresses, refusing the whole host if
/// any address is not public (unless the host is operator-allowlisted).
pub async fn resolve_public(host: &str, port: u16) -> Result<Vec<SocketAddr>, AppError> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err(AppError::BadRequest("Enter a host name".into()));
    }
    let lower = host.to_ascii_lowercase();
    let local_name = lower == "localhost" || lower.ends_with(".localhost") || lower.ends_with(".internal") || lower.ends_with(".local");
    if local_name && !allowlisted(host) {
        return Err(AppError::BadRequest(format!("{host} is a local name; BlocRA only connects to public hosts")));
    }
    let addrs: Vec<SocketAddr> = match host.parse::<IpAddr>() {
        Ok(ip) => vec![SocketAddr::new(ip, port)],
        Err(_) => tokio::time::timeout(Duration::from_secs(5), tokio::net::lookup_host((host, port)))
            .await
            .map_err(|_| AppError::BadRequest(format!("Looking up {host} timed out")))?
            .map_err(|_| AppError::BadRequest(format!("Couldn't find the host {host}")))?
            .collect(),
    };
    if addrs.is_empty() {
        return Err(AppError::BadRequest(format!("Couldn't find the host {host}")));
    }
    if !allowlisted(host) {
        for a in &addrs {
            if let Some(reason) = blocked_reason(a.ip()) {
                return Err(AppError::BadRequest(format!(
                    "{host} points to a {reason}; BlocRA only connects to public hosts"
                )));
            }
        }
    }
    Ok(addrs)
}

/// A checked `https` URL with the address the request must go to.
#[derive(Debug, Clone)]
pub struct CheckedUrl {
    pub url: reqwest::Url,
    pub host: String,
    pub addr: SocketAddr,
}

/// Parses and checks a user-supplied URL.
pub async fn check_url(raw: &str) -> Result<CheckedUrl, AppError> {
    let url = reqwest::Url::parse(raw.trim()).map_err(|_| AppError::BadRequest("That isn't a valid URL".into()))?;
    if url.scheme() != "https" {
        return Err(AppError::BadRequest("Only https:// URLs are allowed".into()));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(AppError::BadRequest("Put credentials in the secret field, not in the URL".into()));
    }
    let host = url.host_str().ok_or_else(|| AppError::BadRequest("The URL has no host".into()))?.to_string();
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs = resolve_public(&host, port).await?;
    Ok(CheckedUrl { url, host, addr: addrs[0] })
}

/// The response of a guarded request: status and up to
/// [`MAX_BODY_BYTES`] of body (`truncated` if there was more).
#[derive(Debug)]
pub struct Fetched {
    pub status: u16,
    pub body: Vec<u8>,
    pub truncated: bool,
}

/// GETs a checked URL, pinned to the checked address, without redirects.
pub async fn get(checked: &CheckedUrl, headers: &[(String, String)]) -> Result<Fetched, AppError> {
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        // A proxy would bypass the pinned address.
        .no_proxy()
        .timeout(HTTP_TIMEOUT)
        .connect_timeout(Duration::from_secs(5))
        .resolve(&checked.host, checked.addr)
        .user_agent("BlocRA-source-check/1")
        .build()
        .map_err(|e| AppError::Internal(format!("http client: {e}")))?;
    let mut req = client.get(checked.url.clone()).header("accept", "application/json");
    for (k, v) in headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let mut resp = req.send().await.map_err(|e| {
        if e.is_timeout() {
            AppError::BadRequest("The source took longer than 10 seconds to answer".into())
        } else {
            AppError::BadRequest(format!("Couldn't reach {}", checked.host))
        }
    })?;
    let status = resp.status().as_u16();
    let mut body = Vec::new();
    let mut truncated = false;
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| AppError::BadRequest(format!("{} stopped sending the response", checked.host)))?
    {
        if body.len() + chunk.len() > MAX_BODY_BYTES {
            body.extend_from_slice(&chunk[..MAX_BODY_BYTES - body.len()]);
            truncated = true;
            break;
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Fetched { status, body, truncated })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn blocks_every_non_public_ipv4_class() {
        for (ip, why) in [
            ("0.0.0.0", "unspecified"),
            ("0.1.2.3", "unspecified"),
            ("127.0.0.1", "loopback"),
            ("127.255.0.9", "loopback"),
            ("10.0.0.1", "private"),
            ("172.16.5.4", "private"),
            ("172.31.255.255", "private"),
            ("192.168.1.1", "private"),
            ("169.254.169.254", "metadata"),
            ("169.254.0.1", "link-local"),
            ("100.64.0.1", "carrier-grade"),
            ("100.127.255.254", "carrier-grade"),
            ("192.0.0.170", "IETF"),
            ("192.0.2.1", "documentation"),
            ("198.51.100.7", "documentation"),
            ("203.0.113.9", "documentation"),
            ("198.18.0.1", "benchmarking"),
            ("224.0.0.1", "multicast"),
            ("255.255.255.255", "reserved"),
            ("240.0.0.1", "reserved"),
        ] {
            let r = blocked_reason(v4(ip));
            assert!(r.is_some(), "{ip} should be blocked ({why})");
        }
    }

    #[test]
    fn blocks_every_non_public_ipv6_class() {
        for ip in [
            "::",
            "::1",
            "ff02::1",
            "fc00::1",
            "fd00:ec2::254", // AWS metadata over IPv6
            "fe80::1",
            "fec0::1",
            "2001:db8::1",
            "::ffff:127.0.0.1",
            "::ffff:10.1.2.3",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::a00:1", // NAT64 of 10.0.0.1
            "2002:a00:1::1",  // 6to4 of 10.0.0.1
            "2001:0::1",      // Teredo
        ] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert!(blocked_reason(parsed).is_some(), "{ip} should be blocked");
        }
    }

    #[test]
    fn allows_public_addresses() {
        for ip in ["1.1.1.1", "8.8.8.8", "100.128.0.1", "172.32.0.1", "2606:4700:4700::1111", "::ffff:8.8.8.8", "64:ff9b::808:808"] {
            let parsed: IpAddr = ip.parse().unwrap();
            assert_eq!(blocked_reason(parsed), None, "{ip} is public");
        }
    }

    #[tokio::test]
    async fn refuses_http_credentials_and_local_names() {
        assert!(check_url("http://example.com/").await.is_err(), "http");
        assert!(check_url("file:///etc/passwd").await.is_err(), "file");
        assert!(check_url("https://user:pw@example.com/").await.is_err(), "credentials in URL");
        assert!(check_url("https://localhost/").await.is_err(), "localhost");
        assert!(check_url("https://127.0.0.1/").await.is_err(), "loopback literal");
        assert!(check_url("https://[::1]/").await.is_err(), "v6 loopback literal");
        assert!(check_url("https://169.254.169.254/latest/meta-data/").await.is_err(), "metadata");
        assert!(check_url("https://2130706433/").await.is_err(), "decimal loopback");
        assert!(check_url("https://0x7f.1/").await.is_err(), "hex loopback");
    }

    #[tokio::test]
    async fn resolver_path_refuses_names_that_resolve_privately() {
        // "localhost" is refused by name; a name ending in .localhost resolves
        // to loopback on most systems and is refused either way.
        assert!(resolve_public("localhost", 5432).await.is_err());
        assert!(resolve_public("db.localhost", 5432).await.is_err());
        // The resolver path itself: an IP literal goes through the same check.
        assert!(resolve_public("10.0.0.5", 5432).await.is_err());
    }
}
