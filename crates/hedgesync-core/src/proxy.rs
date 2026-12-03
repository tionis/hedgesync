//! The websocket through an HTTP proxy, as the environment says (the HTTP
//! requests go through reqwest, which reads the same variables).
//!
//! `HTTPS_PROXY` for `wss://`, `HTTP_PROXY` for `ws://`, else `ALL_PROXY`
//! (lower-case names too), unless `NO_PROXY` lists the host. Only
//! `http://` proxies: the socket is tunnelled with `CONNECT host:port`
//! (credentials in the proxy URL become `Proxy-Authorization: Basic`).
//! Other proxy schemes (`socks5://`) are not used, as before.
//!
//! Sandboxes that only let traffic out through a proxy (Claude Code's, for
//! one) need this for the realtime connection.

use std::net::IpAddr;

use crate::error::{Error, ErrorKind, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Proxy {
    pub host: String,
    pub port: u16,
    /// `user:password`, for Basic authentication.
    pub auth: Option<String>,
}

/// The proxy for a websocket to `host`, from the environment.
pub(crate) fn from_env(secure: bool, host: &str) -> Option<Proxy> {
    from_vars(|k| std::env::var(k).ok(), secure, host)
}

pub(crate) fn from_vars(get: impl Fn(&str) -> Option<String>, secure: bool, host: &str) -> Option<Proxy> {
    let var = |name: &str| get(name).or_else(|| get(&name.to_lowercase())).filter(|v| !v.trim().is_empty());
    let value = if secure { var("HTTPS_PROXY") } else { var("HTTP_PROXY") }.or_else(|| var("ALL_PROXY"))?;
    if var("NO_PROXY").is_some_and(|n| bypass(&n, host)) {
        return None;
    }
    let value = value.trim();
    let with_scheme = if value.contains("://") { value.to_owned() } else { format!("http://{value}") };
    let url = url::Url::parse(&with_scheme).ok()?;
    if url.scheme() != "http" {
        return None;
    }
    let auth = (!url.username().is_empty()).then(|| {
        let decode = |s: &str| percent_decode(s);
        format!("{}:{}", decode(url.username()), decode(url.password().unwrap_or("")))
    });
    let host = url.host_str()?.trim_start_matches('[').trim_end_matches(']').to_owned();
    Some(Proxy { host, port: url.port().unwrap_or(80), auth })
}

/// Whether `NO_PROXY` exempts `host`: `*`, a domain (and its subdomains;
/// a leading dot is the same), an address, or an address range (CIDR).
fn bypass(no_proxy: &str, host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']').to_lowercase();
    let ip: Option<IpAddr> = host.parse().ok();
    no_proxy.split(',').map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).any(|entry| {
        if entry == "*" {
            return true;
        }
        if let (Some(ip), Some((net, bits))) = (ip, entry.split_once('/')) {
            let (Ok(net), Ok(bits)) = (net.parse::<IpAddr>(), bits.parse::<u32>()) else { return false };
            return in_range(ip, net, bits);
        }
        let entry = entry.trim_start_matches('.');
        // A port (host:port, [v6]:port) is ignored; a bare IPv6 address has none.
        let entry = if entry.parse::<IpAddr>().is_ok() {
            entry
        } else {
            entry.rsplit_once(':').filter(|(_, p)| p.chars().all(|c| c.is_ascii_digit())).map_or(entry, |(h, _)| h)
        };
        let entry = entry.trim_start_matches('[').trim_end_matches(']');
        if let (Some(ip), Ok(e)) = (ip, entry.parse::<IpAddr>()) {
            return ip == e;
        }
        host == entry || host.ends_with(&format!(".{entry}"))
    })
}

fn in_range(ip: IpAddr, net: IpAddr, bits: u32) -> bool {
    match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) if bits <= 32 => {
            let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
            u32::from(a) & mask == u32::from(b) & mask
        }
        (IpAddr::V6(a), IpAddr::V6(b)) if bits <= 128 => {
            let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
            u128::from(a) & mask == u128::from(b) & mask
        }
        _ => false,
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn base64(input: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in input.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

impl Proxy {
    /// The request that opens the tunnel.
    pub fn connect_request(&self, host: &str, port: u16) -> String {
        let target = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
        let auth = self
            .auth
            .as_ref()
            .map(|a| format!("Proxy-Authorization: Basic {}\r\n", base64(a.as_bytes())))
            .unwrap_or_default();
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n{auth}\r\n")
    }
}

/// The longest proxy answer read before giving up.
pub(crate) const MAX_HEAD: usize = 16 * 1024;

/// Checks the proxy's answer to CONNECT (its head, up to the blank line).
pub(crate) fn check_response(head: &[u8], host: &str, proxy: &Proxy) -> Result<()> {
    let text = String::from_utf8_lossy(head);
    let status = text.lines().next().unwrap_or("");
    let code = status.split_whitespace().nth(1).unwrap_or("");
    if status.starts_with("HTTP/1.") && code.starts_with('2') {
        return Ok(());
    }
    let hint = if code == "407" { " (the proxy wants credentials: put them in the proxy URL)" } else { "" };
    Err(Error::new(
        ErrorKind::Transport,
        format!("the proxy {}:{} refused the connection to {host}: {status}{hint}", proxy.host, proxy.port),
    ))
}

/// Where a proxy answer's head ends, if it has.
pub(crate) fn head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|i| i + 4)
}

#[cfg(feature = "blocking")]
/// Opens the tunnel on a connected (blocking) stream.
pub(crate) fn tunnel_blocking(stream: &mut std::net::TcpStream, proxy: &Proxy, host: &str, port: u16) -> Result<()> {
    use std::io::{Read, Write};
    let io = |e: std::io::Error| Error::new(ErrorKind::Transport, format!("proxy {}:{}: {e}", proxy.host, proxy.port));
    stream.write_all(proxy.connect_request(host, port).as_bytes()).map_err(io)?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    // Byte by byte: what follows the head belongs to the TLS handshake.
    while head_end(&head).is_none() {
        if head.len() > MAX_HEAD || stream.read(&mut byte).map_err(io)? == 0 {
            return Err(Error::new(ErrorKind::Transport, "the proxy closed the connection"));
        }
        head.push(byte[0]);
    }
    check_response(&head, host, proxy)
}

#[cfg(feature = "tokio")]
/// Opens the tunnel on a connected (tokio) stream.
pub(crate) async fn tunnel_async(
    stream: &mut tokio::net::TcpStream,
    proxy: &Proxy,
    host: &str,
    port: u16,
) -> Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let io = |e: std::io::Error| Error::new(ErrorKind::Transport, format!("proxy {}:{}: {e}", proxy.host, proxy.port));
    stream.write_all(proxy.connect_request(host, port).as_bytes()).await.map_err(io)?;
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while head_end(&head).is_none() {
        if head.len() > MAX_HEAD || stream.read(&mut byte).await.map_err(io)? == 0 {
            return Err(Error::new(ErrorKind::Transport, "the proxy closed the connection"));
        }
        head.push(byte[0]);
    }
    check_response(&head, host, proxy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars<'a>(list: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| list.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn picks_the_proxy() {
        let env = [
            ("https_proxy", "http://u%40x:p%3Aw@proxy:3128"),
            ("HTTP_PROXY", "proxy2:8080"),
            ("no_proxy", "localhost,.internal,10.0.0.0/8,::1"),
        ];
        let p = from_vars(vars(&env), true, "md.example.com").unwrap();
        assert_eq!(p, Proxy { host: "proxy".into(), port: 3128, auth: Some("u@x:p:w".into()) });
        assert_eq!(from_vars(vars(&env), false, "md.example.com").unwrap().host, "proxy2");
        for host in ["localhost", "a.internal", "internal", "10.1.2.3", "[::1]"] {
            assert_eq!(from_vars(vars(&env), true, host), None, "{host}");
        }
        assert!(from_vars(vars(&[("ALL_PROXY", "socks5://p:1080")]), true, "h").is_none());
        assert_eq!(from_vars(vars(&[("ALL_PROXY", "http://p")]), true, "h").unwrap().port, 80);
        assert!(from_vars(vars(&[("HTTPS_PROXY", "http://p:1"), ("NO_PROXY", "*")]), true, "h").is_none());
        assert!(from_vars(vars(&[]), true, "h").is_none());
    }

    #[test]
    fn tunnel_request_and_answer() {
        let p = Proxy { host: "proxy".into(), port: 3128, auth: Some("Aladdin:open sesame".into()) };
        assert_eq!(
            p.connect_request("md.example.com", 443),
            "CONNECT md.example.com:443 HTTP/1.1\r\nHost: md.example.com:443\r\nProxy-Authorization: Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ==\r\n\r\n"
        );
        assert_eq!(base64(b"ab"), "YWI=");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(head_end(b"HTTP/1.1 200 OK\r\n\r\nrest"), Some(19));
        assert!(check_response(b"HTTP/1.1 200 Connection established\r\n\r\n", "h", &p).is_ok());
        let e = check_response(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n", "h", &p).unwrap_err();
        assert!(e.to_string().contains("wants credentials"), "{e}");
    }
}
