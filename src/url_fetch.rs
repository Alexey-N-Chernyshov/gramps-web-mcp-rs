// Copyright 2026 Alexey Chernyshov
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Downloads from caller-supplied URLs (`create_media`'s `url` mode), kept apart from
//! `GrampsClient`: its own HTTP client, never a Gramps credential, http/https only, a size
//! cap applied while streaming, and — unless `MCP_MEDIA_URL_ALLOW_PRIVATE=true` — no
//! connection to anything but a public address.
//!
//! The address check runs where the connection is made, not on a lookup of its own (which
//! a hostile DNS server could answer differently the second time): hostnames go through
//! [`GuardedResolver`], whose answer is the list the connector then dials, and IP literals,
//! which never reach a resolver, are checked on the URL itself. Both apply again to every
//! redirect hop.

use std::{
    fmt,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs as _},
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    redirect,
};
use url::{Host, Url};

use crate::client::{Error, Result};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// From the first connection attempt to the last byte of the body, redirects included.
const TOTAL_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_REDIRECTS: usize = 5;

/// Says why `ip` must not be fetched, or `None` when it may be.
type AddressRule = fn(IpAddr) -> Option<&'static str>;

fn allow_any(_: IpAddr) -> Option<&'static str> {
    None
}

/// Names the kind of non-public address `ip` is, or returns `None` for a public one.
pub(crate) fn non_public_reason(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => non_public_v4(v4),
        IpAddr::V6(v6) => non_public_v6(v6),
    }
}

fn non_public_v4(ip: Ipv4Addr) -> Option<&'static str> {
    let [a, b, c, _] = ip.octets();
    match (a, b, c) {
        // 0.0.0.0/8: "this network"; Linux routes 0.0.0.0 itself to the local host.
        (0, ..) => Some("an unspecified"),
        (10, ..) | (172, 16..=31, _) | (192, 168, _) => Some("a private"),
        // 100.64.0.0/10, carrier-grade NAT (also Tailscale and some cloud metadata).
        (100, 64..=127, _) => Some("a shared (carrier-grade NAT)"),
        (127, ..) => Some("a loopback"),
        // 169.254.0.0/16, which holds the cloud metadata address 169.254.169.254.
        (169, 254, _) => Some("a link-local"),
        (192, 0, 0) | (192, 88, 99) | (240..=255, ..) => Some("a reserved"),
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113) => Some("a documentation"),
        (198, 18..=19, _) => Some("a benchmarking"),
        (224..=239, ..) => Some("a multicast"),
        _ => None,
    }
}

fn non_public_v6(ip: Ipv6Addr) -> Option<&'static str> {
    let s = ip.segments();
    let embedded_v4 = |hi: u16, lo: u16| {
        let [a, b] = hi.to_be_bytes();
        let [c, d] = lo.to_be_bytes();
        Ipv4Addr::new(a, b, c, d)
    };
    match s {
        [0, 0, 0, 0, 0, 0, 0, 0] => Some("an unspecified"),
        [0, 0, 0, 0, 0, 0, 0, 1] => Some("a loopback"),
        // ::ffff:a.b.c.d (IPv4-mapped) and 64:ff9b::a.b.c.d (NAT64) reach the IPv4 address
        // they carry, so that address decides.
        [0, 0, 0, 0, 0, 0xffff, hi, lo] | [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => {
            non_public_v4(embedded_v4(hi, lo))
        }
        // 2002:AABB:CCDD::/48 (6to4) is routed to the IPv4 address a.b.c.d.
        [0x2002, hi, lo, ..] => non_public_v4(embedded_v4(hi, lo)),
        // 2001::/23 (IETF protocol assignments: Teredo, ORCHID, ...).
        [0x2001, second, ..] if second < 0x0200 => Some("a reserved"),
        [0x2001, 0x0db8, ..] => Some("a documentation"),
        // 3fff::/20, the second documentation prefix.
        [0x3fff, second, ..] if second < 0x1000 => Some("a documentation"),
        [first, ..] if first & 0xfe00 == 0xfc00 => Some("a unique local"),
        [first, ..] if first & 0xffc0 == 0xfe80 => Some("a link-local"),
        [first, ..] if first & 0xffc0 == 0xfec0 => Some("a site-local"),
        [first, ..] if first & 0xff00 == 0xff00 => Some("a multicast"),
        // Every public IPv6 address is in 2000::/3 (global unicast). Whatever is left
        // outside it (IPv4-compatible ::a.b.c.d, 64:ff9b:1::/48, 100::/64, ...) is not.
        [first, ..] if first & 0xe000 != 0x2000 => Some("a reserved"),
        _ => None,
    }
}

/// A refusal raised from inside reqwest (the resolver, the redirect policy), found again
/// in the `source()` chain of the `reqwest::Error` it ends up wrapped in.
#[derive(Debug)]
struct Refused(String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

#[derive(Clone, Copy)]
struct AddressGuard {
    rule: AddressRule,
}

impl AddressGuard {
    /// `subject` names what was refused, without the address unless the caller wrote it.
    fn refuse(subject: std::fmt::Arguments<'_>) -> Refused {
        Refused(format!(
            "{subject}, and this server only downloads from public addresses (the operator \
             can set MCP_MEDIA_URL_ALLOW_PRIVATE=true to lift this). Send the file with \
             data_base64 instead"
        ))
    }

    /// An address the caller wrote in the URL: it can be named back.
    fn check_literal(self, ip: IpAddr) -> std::result::Result<(), Refused> {
        match (self.rule)(ip) {
            Some(kind) => Err(Self::refuse(format_args!("{ip} is {kind} address"))),
            None => Ok(()),
        }
    }

    /// An address a host name resolved to. The refusal only says what kind it is: giving
    /// the address back would turn the tool into a lookup service for the server's own
    /// network.
    fn check_resolved(self, host: &str, ip: IpAddr) -> std::result::Result<(), Refused> {
        match (self.rule)(ip) {
            Some(kind) => {
                tracing::debug!(host, %ip, "refusing a download from {kind} address");
                Err(Self::refuse(format_args!(
                    "\"{host}\" resolves to {kind} address"
                )))
            }
            None => Ok(()),
        }
    }

    /// The address a response actually came from, for the same reason not named.
    fn check_peer(self, ip: IpAddr) -> std::result::Result<(), Refused> {
        match (self.rule)(ip) {
            Some(kind) => {
                tracing::debug!(%ip, "refusing a response from {kind} address");
                Err(Self::refuse(format_args!(
                    "the response came from {kind} address"
                )))
            }
            None => Ok(()),
        }
    }

    /// Checks what can be known before connecting: the scheme, and the address when the
    /// host is an IP literal (those are dialed as they are, no resolver involved). The `url`
    /// crate has already folded the other spellings of an IPv4 address (`2130706433`,
    /// `0x7f.1`, `127.1`) into a plain one.
    fn check_url(self, url: &Url) -> std::result::Result<(), Refused> {
        if !matches!(url.scheme(), "http" | "https") {
            return Err(Refused(format!(
                "only http:// and https:// URLs can be downloaded, not {}:",
                url.scheme()
            )));
        }
        match url.host() {
            Some(Host::Ipv4(ip)) => self.check_literal(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => self.check_literal(IpAddr::V6(ip)),
            Some(Host::Domain(name)) => match name.parse::<IpAddr>() {
                Ok(ip) => self.check_literal(ip),
                Err(_) => Ok(()),
            },
            None => Err(Refused("the URL has no host".to_string())),
        }
    }
}

/// The system resolver, with every answer passed through the address rule. One non-public
/// address among several refuses the whole name, rather than being filtered out: a public
/// name has no reason to also point inside.
struct GuardedResolver {
    guard: AddressGuard,
}

impl Resolve for GuardedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let guard = self.guard;
        Box::pin(async move {
            let host = name.as_str().to_owned();
            let lookup = host.clone();
            let addrs: Vec<SocketAddr> = tokio::task::spawn_blocking(move || {
                (lookup.as_str(), 0)
                    .to_socket_addrs()
                    .map(Iterator::collect)
            })
            .await??;
            for addr in &addrs {
                guard.check_resolved(&host, addr.ip())?;
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

/// A downloaded file, with the `Content-Type` its server announced (parameters stripped,
/// lower-cased).
#[derive(Debug)]
pub struct Download {
    pub bytes: Vec<u8>,
    pub content_type: Option<String>,
}

#[derive(Clone)]
pub struct UrlFetcher {
    http: reqwest::Client,
    guard: AddressGuard,
}

impl UrlFetcher {
    /// `allow_private` is `MCP_MEDIA_URL_ALLOW_PRIVATE`: when set, any address may be
    /// fetched (still http/https only) and the proxy named by the environment, if any, is
    /// used. When unset, proxies are bypassed: through one, the proxy resolves the name and
    /// makes the connection, so no address could be checked here.
    pub fn new(allow_private: bool) -> std::result::Result<Self, reqwest::Error> {
        let rule: AddressRule = if allow_private {
            allow_any
        } else {
            non_public_reason
        };
        Self::build(rule, allow_private, CONNECT_TIMEOUT, TOTAL_TIMEOUT)
    }

    fn build(
        rule: AddressRule,
        use_env_proxy: bool,
        connect_timeout: Duration,
        total_timeout: Duration,
    ) -> std::result::Result<Self, reqwest::Error> {
        let guard = AddressGuard { rule };
        let mut builder = reqwest::Client::builder()
            .user_agent(concat!("gramps-web-mcp-rs/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(connect_timeout)
            .timeout(total_timeout)
            // A redirect target has no business learning the original URL, whose query
            // string may be a signature or a token.
            .referer(false)
            .dns_resolver(std::sync::Arc::new(GuardedResolver { guard }))
            .redirect(redirect::Policy::custom(move |attempt| {
                // `previous()` starts with the original URL, so its length is the number
                // of the hop being decided.
                if attempt.previous().len() > MAX_REDIRECTS {
                    return attempt.error(Refused(format!(
                        "the URL redirects more than {MAX_REDIRECTS} times"
                    )));
                }
                match guard.check_url(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(Refused(reason)) => {
                        attempt.error(Refused(format!("the URL redirects elsewhere: {reason}")))
                    }
                }
            }));
        if !use_env_proxy {
            builder = builder.no_proxy();
        }
        Ok(Self {
            http: builder.build()?,
            guard,
        })
    }

    /// Downloads `url`, giving up as soon as the body is known to exceed `max_bytes`. Any
    /// non-2xx answer is an error: its body (an error page) is never returned as a file.
    pub async fn fetch(&self, url: &str, max_bytes: u64) -> Result<Download> {
        let url = Url::parse(url)
            .map_err(|e| Error::Download(format!("the url is not a valid URL ({e})")))?;
        self.guard
            .check_url(&url)
            .map_err(|r| Error::Download(r.0))?;

        let mut resp = self.http.get(url).send().await.map_err(describe)?;

        // The resolver and the URL checks already keep a refused address from being
        // dialed; this confirms it on the connection the response came from.
        if let Some(peer) = resp.remote_addr() {
            self.guard
                .check_peer(peer.ip())
                .map_err(|r| Error::Download(r.0))?;
        }

        let status = resp.status();
        if !status.is_success() {
            return Err(Error::Download(format!(
                "the URL answered HTTP {status} instead of the file. Check the link, or send \
                 the file with data_base64"
            )));
        }

        let too_large = || {
            Error::Download(format!(
                "the file is larger than the configured limit of {max_bytes} bytes \
                 (MCP_MAX_MEDIA_BYTES)"
            ))
        };
        if resp.content_length().is_some_and(|len| len > max_bytes) {
            return Err(too_large());
        }

        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(';').next().unwrap_or(s).trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut bytes = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(describe)? {
            if (bytes.len() + chunk.len()) as u64 > max_bytes {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        if bytes.is_empty() {
            return Err(Error::Download(
                "the URL answered with an empty body".to_string(),
            ));
        }

        Ok(Download {
            bytes,
            content_type,
        })
    }
}

/// Turns a transport error into a message for the caller: the refusal that caused it when
/// there is one, otherwise the whole cause chain (reqwest's own `Display` stops at "error
/// sending request"), without the URL, which may carry credentials.
fn describe(err: reqwest::Error) -> Error {
    let err = err.without_url();
    let mut causes = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(&err);
    while let Some(e) = current {
        if let Some(refused) = e.downcast_ref::<Refused>() {
            return Error::Download(refused.0.clone());
        }
        let text = e.to_string();
        if !causes.contains(&text) {
            causes.push(text);
        }
        current = e.source();
    }
    if err.is_timeout() {
        return Error::Download(format!(
            "timed out (limits: {} s to connect, {} s in total)",
            CONNECT_TIMEOUT.as_secs(),
            TOTAL_TIMEOUT.as_secs()
        ));
    }
    Error::Download(causes.join(": "))
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    use axum::{
        http::{header, StatusCode},
        response::{IntoResponse, Redirect},
        routing::get,
        Router,
    };

    use super::*;

    const LIMIT: u64 = 1024 * 1024;

    fn reason(ip: &str) -> Option<&'static str> {
        non_public_reason(ip.parse().unwrap())
    }

    #[test]
    fn public_ipv4_addresses_are_allowed() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.215.14",
            "9.255.255.255",
            "11.0.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "126.255.255.255",
            "128.0.0.0",
            "169.253.255.255",
            "169.255.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.1.0",
            "192.0.3.0",
            "192.167.255.255",
            "192.169.0.0",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
        ] {
            assert_eq!(reason(ip), None, "{ip} should be allowed");
        }
    }

    #[test]
    fn non_public_ipv4_addresses_are_refused() {
        for (ip, kind) in [
            ("0.0.0.0", "unspecified"),
            ("0.1.2.3", "unspecified"),
            ("10.0.0.1", "private"),
            ("10.255.255.255", "private"),
            ("172.16.0.1", "private"),
            ("172.31.255.255", "private"),
            ("192.168.0.1", "private"),
            ("192.168.255.255", "private"),
            ("100.64.0.1", "carrier-grade"),
            ("100.127.255.255", "carrier-grade"),
            ("127.0.0.1", "loopback"),
            ("127.255.255.254", "loopback"),
            ("169.254.0.1", "link-local"),
            ("169.254.169.254", "link-local"),
            ("192.0.0.192", "reserved"),
            ("192.88.99.1", "reserved"),
            ("192.0.2.1", "documentation"),
            ("198.51.100.1", "documentation"),
            ("203.0.113.1", "documentation"),
            ("198.18.0.1", "benchmarking"),
            ("198.19.255.255", "benchmarking"),
            ("224.0.0.1", "multicast"),
            ("239.255.255.255", "multicast"),
            ("240.0.0.1", "reserved"),
            ("255.255.255.255", "reserved"),
        ] {
            let got = reason(ip);
            assert!(
                got.is_some_and(|r| r.contains(kind)),
                "{ip} should be refused as {kind}, got {got:?}"
            );
        }
    }

    #[test]
    fn public_ipv6_addresses_are_allowed() {
        for ip in [
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2a00:1450:4007:80c::200e",
            "2001:200::1",
            "2001:db7::1",
            "2001:db9::1",
            "3ffe::1",
            // IPv4-mapped, NAT64 and 6to4 forms of a public IPv4 address.
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert_eq!(reason(ip), None, "{ip} should be allowed");
        }
    }

    #[test]
    fn non_public_ipv6_addresses_are_refused() {
        for (ip, kind) in [
            ("::", "unspecified"),
            ("::1", "loopback"),
            ("fc00::1", "unique local"),
            ("fd12:3456:789a::1", "unique local"),
            ("fdff:ffff:ffff:ffff:ffff:ffff:ffff:ffff", "unique local"),
            // The IPv6 cloud metadata address.
            ("fd00:ec2::254", "unique local"),
            ("fe80::1", "link-local"),
            ("febf::1", "link-local"),
            ("fec0::1", "site-local"),
            ("ff02::1", "multicast"),
            ("2001:db8::1", "documentation"),
            ("3fff:0abc::1", "documentation"),
            // Teredo and the rest of 2001::/23.
            ("2001::1", "reserved"),
            ("2001:10::1", "reserved"),
            ("2001:1ff::1", "reserved"),
            // IPv4-compatible, discard-only, local-use NAT64, unallocated space.
            ("::7f00:1", "reserved"),
            ("::808:808", "reserved"),
            ("100::1", "reserved"),
            ("64:ff9b:1::a00:1", "reserved"),
            ("4000::1", "reserved"),
            ("e000::1", "reserved"),
        ] {
            let got = reason(ip);
            assert!(
                got.is_some_and(|r| r.contains(kind)),
                "{ip} should be refused as {kind}, got {got:?}"
            );
        }
    }

    #[test]
    fn ipv6_forms_carrying_an_ipv4_address_are_judged_by_it() {
        for (ip, kind) in [
            ("::ffff:127.0.0.1", "loopback"),
            ("::ffff:7f00:1", "loopback"),
            ("::ffff:10.0.0.1", "private"),
            ("::ffff:192.168.1.1", "private"),
            ("::ffff:169.254.169.254", "link-local"),
            ("::ffff:100.64.0.1", "carrier-grade"),
            ("::ffff:0.0.0.0", "unspecified"),
            ("64:ff9b::7f00:1", "loopback"),
            ("64:ff9b::a9fe:a9fe", "link-local"),
            ("2002:7f00:1::1", "loopback"),
            ("2002:c0a8:101::1", "private"),
        ] {
            let got = reason(ip);
            assert!(
                got.is_some_and(|r| r.contains(kind)),
                "{ip} should be refused as {kind}, got {got:?}"
            );
        }
    }

    fn public_only() -> AddressGuard {
        AddressGuard {
            rule: non_public_reason,
        }
    }

    #[test]
    fn check_url_accepts_public_hosts_and_names() {
        for url in [
            "http://example.com/photo.jpg",
            "https://example.com:8443/photo.jpg",
            "https://8.8.8.8/photo.jpg",
            "https://[2606:4700:4700::1111]/photo.jpg",
            // A name is not judged here: the resolver sees its addresses.
            "http://localhost/photo.jpg",
        ] {
            let url = Url::parse(url).unwrap();
            assert!(public_only().check_url(&url).is_ok(), "{url}");
        }
    }

    #[test]
    fn check_url_refuses_other_schemes() {
        for url in [
            "ftp://example.com/photo.jpg",
            "file:///etc/passwd",
            "gopher://example.com/",
            "data:image/jpeg;base64,AAAA",
        ] {
            let url = Url::parse(url).unwrap();
            let err = public_only().check_url(&url).unwrap_err();
            assert!(err.0.contains("only http:// and https://"), "{url}: {err}");
        }
    }

    #[test]
    fn check_url_refuses_every_spelling_of_a_non_public_literal() {
        for url in [
            "http://127.0.0.1/",
            "http://127.0.0.1:8080/",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f000001/",
            "http://0x7f.0.0.1/",
            "http://0177.0.0.1/",
            "http://0/",
            "http://0.0.0.0/",
            "http://10.0.0.1/",
            "http://192.168.1.1/",
            "http://100.64.0.1/",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/",
            "http://[::]/",
            "http://[::ffff:127.0.0.1]/",
            "http://[::ffff:7f00:1]/",
            "http://[0:0:0:0:0:ffff:a00:1]/",
            "http://[fe80::1]/",
            "http://[fd00:ec2::254]/",
            // Credentials that look like a public host do not change the real one.
            "http://example.com@127.0.0.1/",
            "http://example.com:80@[::1]/",
        ] {
            let url = Url::parse(url).unwrap();
            let err = public_only().check_url(&url);
            assert!(err.is_err(), "{url} should be refused");
        }
    }

    #[test]
    fn check_url_allows_everything_when_private_addresses_are_allowed() {
        let guard = AddressGuard { rule: allow_any };
        for url in ["http://127.0.0.1/", "http://[::1]/", "http://10.0.0.1/"] {
            assert!(guard.check_url(&Url::parse(url).unwrap()).is_ok(), "{url}");
        }
        // The scheme rule does not depend on the address rule.
        assert!(guard
            .check_url(&Url::parse("file:///etc/passwd").unwrap())
            .is_err());
    }

    /// Serves `app` on `ip`, returning its port.
    async fn serve_on(ip: &str, app: Router) -> u16 {
        let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        port
    }

    /// A router that serves a small JPEG-looking file at `/photo.jpg` and counts its hits.
    fn counting_file_server() -> (Router, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app = Router::new().route(
            "/photo.jpg",
            get(move || {
                counter.fetch_add(1, Ordering::SeqCst);
                async { ([(header::CONTENT_TYPE, "image/jpeg")], "not really a jpeg") }
            }),
        );
        (app, hits)
    }

    fn message(err: Error) -> String {
        assert!(matches!(err, Error::Download(_)), "got: {err:?}");
        err.to_string()
    }

    #[tokio::test]
    async fn loopback_literal_is_refused_without_connecting() {
        let (app, hits) = counting_file_server();
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(false).unwrap();

        let err = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/photo.jpg"), LIMIT)
            .await
            .unwrap_err();

        let msg = message(err);
        assert!(
            msg.contains("127.0.0.1 is a loopback address"),
            "got: {msg}"
        );
        assert!(msg.contains("MCP_MEDIA_URL_ALLOW_PRIVATE"), "got: {msg}");
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn name_resolving_to_loopback_is_refused_without_connecting() {
        let (app, hits) = counting_file_server();
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(false).unwrap();

        let err = fetcher
            .fetch(&format!("http://localhost:{port}/photo.jpg"), LIMIT)
            .await
            .unwrap_err();

        let msg = message(err);
        assert!(
            msg.contains("\"localhost\" resolves to a loopback address"),
            "got: {msg}"
        );
        // The address a name resolves to is not given back.
        assert!(
            !msg.contains("127.0.0.1") && !msg.contains("::1"),
            "got: {msg}"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn other_schemes_are_refused() {
        let fetcher = UrlFetcher::new(true).unwrap();
        let msg = message(
            fetcher
                .fetch("file:///etc/passwd", LIMIT)
                .await
                .unwrap_err(),
        );
        assert!(msg.contains("only http:// and https://"), "got: {msg}");
        let msg = message(fetcher.fetch("not a url", LIMIT).await.unwrap_err());
        assert!(msg.contains("not a valid URL"), "got: {msg}");
    }

    // The redirect tests need a first hop the guard accepts and a second one it refuses,
    // both on this machine. Linux answers on all of 127.0.0.0/8, so a test-only rule that
    // treats 127.0.0.2 as public gives exactly that; other systems have no such address
    // without configuration.
    #[cfg(target_os = "linux")]
    mod redirects {
        use super::*;

        const STAND_IN_PUBLIC: &str = "127.0.0.2";

        fn all_but_stand_in(ip: IpAddr) -> Option<&'static str> {
            if ip == STAND_IN_PUBLIC.parse::<IpAddr>().ok()? {
                return None;
            }
            non_public_reason(ip)
        }

        fn fetcher() -> UrlFetcher {
            UrlFetcher::build(all_but_stand_in, false, CONNECT_TIMEOUT, TOTAL_TIMEOUT).unwrap()
        }

        async fn redirector(target: String) -> u16 {
            let app = Router::new().route(
                "/photo.jpg",
                get(move || {
                    let target = target.clone();
                    async move { Redirect::temporary(&target) }
                }),
            );
            serve_on(STAND_IN_PUBLIC, app).await
        }

        #[tokio::test]
        async fn stand_in_public_address_is_fetched() {
            let (app, hits) = counting_file_server();
            let port = serve_on(STAND_IN_PUBLIC, app).await;

            let download = fetcher()
                .fetch(&format!("http://{STAND_IN_PUBLIC}:{port}/photo.jpg"), LIMIT)
                .await
                .unwrap();

            assert_eq!(download.bytes, b"not really a jpeg");
            assert_eq!(hits.load(Ordering::SeqCst), 1);
        }

        #[tokio::test]
        async fn redirect_to_loopback_literal_is_refused_without_connecting() {
            let (app, hits) = counting_file_server();
            let inner = serve_on("127.0.0.1", app).await;
            let outer = redirector(format!("http://127.0.0.1:{inner}/photo.jpg")).await;

            let err = fetcher()
                .fetch(
                    &format!("http://{STAND_IN_PUBLIC}:{outer}/photo.jpg"),
                    LIMIT,
                )
                .await
                .unwrap_err();

            let msg = message(err);
            assert!(msg.contains("redirects elsewhere"), "got: {msg}");
            assert!(
                msg.contains("127.0.0.1 is a loopback address"),
                "got: {msg}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn redirect_to_name_resolving_to_loopback_is_refused_without_connecting() {
            let (app, hits) = counting_file_server();
            let inner = serve_on("127.0.0.1", app).await;
            let outer = redirector(format!("http://localhost:{inner}/photo.jpg")).await;

            let err = fetcher()
                .fetch(
                    &format!("http://{STAND_IN_PUBLIC}:{outer}/photo.jpg"),
                    LIMIT,
                )
                .await
                .unwrap_err();

            let msg = message(err);
            assert!(
                msg.contains("\"localhost\" resolves to a loopback address"),
                "got: {msg}"
            );
            assert!(
                !msg.contains("127.0.0.1") && !msg.contains("::1"),
                "got: {msg}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0);
        }

        #[tokio::test]
        async fn redirect_to_ipv4_mapped_loopback_is_refused() {
            let outer = redirector("http://[::ffff:127.0.0.1]:9/photo.jpg".to_string()).await;

            let err = fetcher()
                .fetch(
                    &format!("http://{STAND_IN_PUBLIC}:{outer}/photo.jpg"),
                    LIMIT,
                )
                .await
                .unwrap_err();

            let msg = message(err);
            assert!(msg.contains("loopback address"), "got: {msg}");
        }

        #[tokio::test]
        async fn redirect_to_another_scheme_is_not_followed() {
            let outer = redirector("file:///etc/passwd".to_string()).await;

            let err = fetcher()
                .fetch(
                    &format!("http://{STAND_IN_PUBLIC}:{outer}/photo.jpg"),
                    LIMIT,
                )
                .await
                .unwrap_err();

            // reqwest does not offer such a Location to the redirect policy at all: the
            // redirect response itself comes back, and fails the status check.
            let msg = message(err);
            assert!(msg.contains("HTTP 307"), "got: {msg}");
        }
    }

    #[tokio::test]
    async fn redirect_target_is_not_told_the_original_url() {
        let seen_referer = Arc::new(std::sync::Mutex::new(None::<Option<String>>));
        let seen = seen_referer.clone();
        let app = Router::new()
            .route("/signed", get(|| async { Redirect::temporary("/file") }))
            .route(
                "/file",
                get(move |headers: axum::http::HeaderMap| {
                    let referer = headers
                        .get(header::REFERER)
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    *seen.lock().unwrap() = Some(referer);
                    async { "the file" }
                }),
            );
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        let download = fetcher
            .fetch(
                &format!("http://127.0.0.1:{port}/signed?signature=secret"),
                LIMIT,
            )
            .await
            .unwrap();

        assert_eq!(download.bytes, b"the file");
        assert_eq!(*seen_referer.lock().unwrap(), Some(None));
    }

    #[tokio::test]
    async fn redirects_are_followed_up_to_the_limit() {
        // /hop/N redirects to /hop/N-1; /hop/0 is the file.
        let app = Router::new().route(
            "/hop/{n}",
            get(
                |axum::extract::Path(n): axum::extract::Path<usize>| async move {
                    if n == 0 {
                        "the file".into_response()
                    } else {
                        Redirect::temporary(&format!("/hop/{}", n - 1)).into_response()
                    }
                },
            ),
        );
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        let download = fetcher
            .fetch(
                &format!("http://127.0.0.1:{port}/hop/{MAX_REDIRECTS}"),
                LIMIT,
            )
            .await
            .unwrap();
        assert_eq!(download.bytes, b"the file");

        let err = fetcher
            .fetch(
                &format!("http://127.0.0.1:{port}/hop/{}", MAX_REDIRECTS + 1),
                LIMIT,
            )
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(msg.contains("redirects more than"), "got: {msg}");
    }

    #[tokio::test]
    async fn non_success_status_is_an_error() {
        let app = Router::new()
            .route(
                "/forbidden",
                get(|| async { (StatusCode::FORBIDDEN, "<html>Access denied</html>") }),
            )
            .route(
                "/unavailable",
                get(|| async { (StatusCode::SERVICE_UNAVAILABLE, "try later") }),
            )
            .route("/unchanged", get(|| async { StatusCode::NOT_MODIFIED }));
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        for (path, status) in [
            ("forbidden", "403"),
            ("unavailable", "503"),
            ("unchanged", "304"),
            ("missing", "404"),
        ] {
            let err = fetcher
                .fetch(&format!("http://127.0.0.1:{port}/{path}"), LIMIT)
                .await
                .unwrap_err();
            let msg = message(err);
            assert!(msg.contains(&format!("HTTP {status}")), "got: {msg}");
        }
    }

    #[tokio::test]
    async fn announced_length_over_the_limit_is_refused() {
        let app = Router::new().route("/big", get(|| async { vec![0u8; 2048] }));
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        let err = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/big"), 1024)
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(
            msg.contains("larger than the configured limit of 1024"),
            "got: {msg}"
        );

        let download = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/big"), 2048)
            .await
            .unwrap();
        assert_eq!(download.bytes.len(), 2048);
    }

    #[tokio::test]
    async fn unannounced_length_is_cut_off_at_the_limit() {
        use tokio::io::AsyncWriteExt as _;

        // A chunked body with no Content-Length that never ends: only the running count
        // can stop it.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let _ = sock
                    .write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
                    .await;
                let mut chunk = b"200\r\n".to_vec();
                chunk.extend_from_slice(&[0u8; 512]);
                chunk.extend_from_slice(b"\r\n");
                while sock.write_all(&chunk).await.is_ok() {}
            }
        });
        let fetcher = UrlFetcher::new(true).unwrap();

        let err = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/endless"), 4096)
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(
            msg.contains("larger than the configured limit of 4096"),
            "got: {msg}"
        );
    }

    #[tokio::test]
    async fn stalled_download_times_out() {
        let app = Router::new().route(
            "/stalled",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                "too late"
            }),
        );
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::build(
            allow_any,
            false,
            Duration::from_millis(200),
            Duration::from_millis(400),
        )
        .unwrap();

        let started = std::time::Instant::now();
        let err = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/stalled"), LIMIT)
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(msg.contains("timed out"), "got: {msg}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[tokio::test]
    async fn empty_body_is_an_error() {
        let app = Router::new().route("/empty", get(|| async { StatusCode::OK }));
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        let err = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/empty"), LIMIT)
            .await
            .unwrap_err();
        let msg = message(err);
        assert!(msg.contains("empty body"), "got: {msg}");
    }

    #[tokio::test]
    async fn content_type_is_normalized() {
        let app = Router::new().route(
            "/photo",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "Image/JPEG; charset=binary")],
                    "abc",
                )
            }),
        );
        let port = serve_on("127.0.0.1", app).await;
        let fetcher = UrlFetcher::new(true).unwrap();

        let download = fetcher
            .fetch(&format!("http://127.0.0.1:{port}/photo"), LIMIT)
            .await
            .unwrap();
        assert_eq!(download.content_type.as_deref(), Some("image/jpeg"));
        assert_eq!(download.bytes, b"abc");
    }
}
