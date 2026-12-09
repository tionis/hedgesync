//! An OAuth 2.1 authorization server for `hedgesync mcp --http`, as the MCP
//! authorization spec asks for: authorization code with PKCE (S256),
//! resource indicators, refresh token rotation, clients identified by a
//! Client ID Metadata Document (an https URL) or by dynamic registration,
//! and the discovery documents (RFC 8414, RFC 9728).
//!
//! People sign in with IndieAuth: they name their website, their own
//! authorization server confirms it is them, and only the websites given
//! with --owner are let in. Everyone let in works as the HedgeDoc login of
//! the machine running the server, so owners should be the people that
//! login belongs to.
//!
//! Tokens are opaque; only their SHA-256 is stored, in mcp-oauth.json next
//! to the CLI's logins (the TypeScript CLI's format), so restarts keep
//! agents signed in.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const ACCESS_TTL_S: u64 = 60 * 60;
const REFRESH_TTL_S: u64 = 30 * 24 * 60 * 60;
const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// How long someone has to approve and sign in.
const PENDING_TTL: Duration = Duration::from_secs(15 * 60);
/// Client ID Metadata Documents: cached as their HTTP headers allow, 10
/// minutes without any, a day at most.
const CLIENT_DOC_DEFAULT_TTL: Duration = Duration::from_secs(10 * 60);
const CLIENT_DOC_MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// The CIMD draft suggests a limit of about 5 KB; a little more room for
/// long redirect URI lists.
const MAX_CLIENT_DOC_BYTES: usize = 16 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_DOC_BYTES: usize = 256 * 1024;
/// Anyone can start an authorization or name a client document: keep at
/// most this many of each.
const MAX_PENDING: usize = 500;

pub struct OAuthOptions {
    /// Where the server is reached, an origin such as https://mcp.example.com.
    pub issuer: String,
    /// The MCP endpoint, the resource tokens are for.
    pub resource: String,
    /// Websites (IndieAuth profile URLs) allowed to sign in.
    pub owners: Vec<String>,
    /// Scopes that can be granted (the tool groups the server offers).
    pub scopes: Vec<String>,
    /// The token store.
    pub store_path: PathBuf,
    /// Accept client ids on http://localhost and on private addresses. Only
    /// for a server that itself runs on loopback (development, tests):
    /// otherwise a client id could make the server fetch from the internal
    /// network.
    pub allow_local_clients: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct Client {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    uri: Option<String>,
    redirect_uris: Vec<String>,
    /// Identified by a metadata document at its client_id URL (else
    /// registered dynamically).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    document: bool,
    #[serde(default)]
    created: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredToken {
    kind: String,
    client_id: String,
    scopes: Vec<String>,
    me: String,
    resource: String,
    /// Seconds since the epoch.
    expires_at: u64,
}

#[derive(Serialize, Deserialize)]
struct StoreFile {
    version: u32,
    #[serde(default)]
    clients: BTreeMap<String, Client>,
    #[serde(default)]
    tokens: BTreeMap<String, StoredToken>,
}

impl Default for StoreFile {
    fn default() -> Self {
        StoreFile { version: 1, clients: BTreeMap::new(), tokens: BTreeMap::new() }
    }
}

struct IndieAuthStep {
    me: String,
    endpoint: String,
    issuer: Option<String>,
    verifier: String,
    state: String,
}

/// An authorization request waiting for its owner to approve and sign in.
struct Pending {
    client_id: String,
    client: Client,
    redirect_uri: String,
    state: Option<String>,
    code_challenge: String,
    scopes: Vec<String>,
    /// Random token bound to the browser via an HttpOnly SameSite=Lax cookie.
    csrf: String,
    created: Instant,
    /// Set once the person is sent to their IndieAuth server.
    indieauth: Option<IndieAuthStep>,
}

struct Code {
    client_id: String,
    redirect_uri: String,
    code_challenge: String,
    scopes: Vec<String>,
    me: String,
    expires: Instant,
}

#[derive(Default)]
struct State {
    store: StoreFile,
    pending: HashMap<String, Pending>,
    by_indieauth_state: HashMap<String, String>,
    codes: HashMap<String, Code>,
    client_docs: HashMap<String, (Client, Instant)>,
}

/// What an access token grants.
pub struct Grant {
    pub scopes: Vec<String>,
}

pub fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn b64url(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn random() -> String {
    let mut buf = [0u8; 32];
    getrandom::fill(&mut buf).expect("the system's random source works");
    b64url(&buf)
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// A profile URL as IndieAuth compares them: lower-case host, at least "/"
/// as path, no fragment.
pub fn canonical_profile(input: &str) -> Option<String> {
    let raw = input.trim();
    let lower = raw.to_ascii_lowercase();
    let raw = if lower.starts_with("http://") || lower.starts_with("https://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    let mut url = url::Url::parse(&raw).ok()?;
    url.set_fragment(None);
    url.host_str()?;
    // The url crate lower-cases hosts and gives "/" as the empty path.
    Some(url.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost") || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Addresses a client id must not make the server fetch from: loopback,
/// private, link-local, ... (SSRF).
pub fn is_private_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..32).contains(&b))
                || (a == 192 && b == 168)
                || (a == 198 && (b == 18 || b == 19))
                || (a == 192 && b == 0 && c == 0)
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_address(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_unspecified()
                || v6.is_loopback()
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first & 0xff00) == 0xff00
        }
    }
}

/// How long a response may be cached, from Cache-Control and Expires.
pub fn cache_lifetime(headers: &reqwest::header::HeaderMap) -> Duration {
    let get = |h: &str| headers.get(h).and_then(|v| v.to_str().ok()).unwrap_or("").to_ascii_lowercase();
    let cc = get("cache-control");
    let directives: Vec<&str> = cc.split(',').map(str::trim).collect();
    if directives.iter().any(|d| matches!(*d, "no-store" | "no-cache" | "private")) {
        return Duration::ZERO;
    }
    let ttl = directives
        .iter()
        .find_map(|d| d.strip_prefix("max-age=").and_then(|n| n.parse::<u64>().ok()))
        .map(Duration::from_secs)
        .or_else(|| {
            let expires = headers.get("expires")?.to_str().ok()?;
            let at = jiff::fmt::rfc2822::parse(expires).ok()?.timestamp();
            let secs = at.as_second() - jiff::Timestamp::now().as_second();
            Some(Duration::from_secs(secs.max(0) as u64))
        })
        .unwrap_or(CLIENT_DOC_DEFAULT_TTL);
    ttl.min(CLIENT_DOC_MAX_TTL)
}

const CSRF_COOKIE: &str = "hedgesync_oauth_csrf";

fn cookie_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for value in headers.get_all(header::COOKIE) {
        let Ok(raw) = value.to_str() else { continue };
        for part in raw.split(';') {
            if let Some((k, v)) = part.trim().split_once('=') {
                if k.trim() == name {
                    return Some(v.trim());
                }
            }
        }
    }
    None
}

fn check_redirect_uri(u: &str) -> Result<(), String> {
    let url = url::Url::parse(u).map_err(|_| format!("Not a URL: {u}"))?;
    let blocked = matches!(url.scheme(), "javascript" | "data" | "vbscript" | "file" | "blob" | "about");
    if blocked || url.fragment().is_some() || (url.scheme() == "http" && !url.host_str().is_some_and(is_loopback_host))
    {
        return Err(format!("{u}: use https, a loopback http URL, or a safe app scheme"));
    }
    Ok(())
}

/// Checks a Client ID Metadata Document for the URL it was fetched from.
fn parse_client_document(client_id: &str, text: &str) -> Result<Client, String> {
    let doc: Value = serde_json::from_str(text).map_err(|_| "The client's metadata document is not JSON".to_owned())?;
    let Some(doc) = doc.as_object() else {
        return Err("The client's metadata document is not a JSON object".into());
    };
    if doc.get("client_id").and_then(Value::as_str) != Some(client_id) {
        return Err("The client's metadata document names a different client_id".into());
    }
    let name = doc.get("client_name").and_then(Value::as_str).map(str::trim).filter(|n| !n.is_empty());
    let Some(name) = name else {
        return Err("The client's metadata document has no client_name".into());
    };
    let uris: Option<Vec<String>> = doc
        .get("redirect_uris")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .and_then(|a| a.iter().map(|u| u.as_str().map(str::to_owned)).collect());
    let Some(uris) = uris else {
        return Err("The client's metadata document has no redirect_uris".into());
    };
    for u in &uris {
        check_redirect_uri(u)
            .map_err(|e| format!("The client's metadata document lists an invalid redirect URI: {e}"))?;
    }
    match doc.get("token_endpoint_auth_method") {
        None => {}
        Some(Value::String(s)) if s == "none" => {}
        Some(other) => {
            let shown = other.as_str().map(str::to_owned).unwrap_or_else(|| other.to_string());
            return Err(format!(
                "The client wants to authenticate with {shown}; this server only supports public clients (none)"
            ));
        }
    }
    let lacks = |key: &str, value: &str| {
        doc.get(key).and_then(Value::as_array).is_some_and(|a| !a.iter().any(|v| v.as_str() == Some(value)))
    };
    if lacks("grant_types", "authorization_code") {
        return Err("The client does not use the authorization_code grant".into());
    }
    if lacks("response_types", "code") {
        return Err("The client does not use response_type code".into());
    }
    Ok(Client {
        name: Some(name.chars().take(200).collect()),
        uri: doc.get("client_uri").and_then(Value::as_str).map(|u| u.chars().take(500).collect()),
        redirect_uris: uris,
        document: true,
        created: 0,
    })
}

/// Redirect URIs match exactly, except that loopback ones may use any port
/// (RFC 8252).
pub fn redirect_matches(registered: &str, given: &str) -> bool {
    if registered == given {
        return true;
    }
    let (Ok(a), Ok(b)) = (url::Url::parse(registered), url::Url::parse(given)) else { return false };
    a.scheme() == "http"
        && b.scheme() == "http"
        && a.host_str().is_some_and(is_loopback_host)
        && a.host_str() == b.host_str()
        && a.path() == b.path()
        && a.query() == b.query()
}

fn pkce_challenge(verifier: &str) -> String {
    b64url(&Sha256::digest(verifier.as_bytes()))
}

fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn page(title: &str, body: &str, status: StatusCode) -> Response {
    let html = format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1">
<title>{}</title><style>
:root{{color-scheme:light dark;--bg:#f6f6f4;--fg:#1d1d1b;--muted:#6b6b66;--card:#fff;--line:#e2e2dc;--accent:#2f6f4f}}
@media (prefers-color-scheme:dark){{:root{{--bg:#161615;--fg:#ececea;--muted:#a3a39c;--card:#20201e;--line:#34342f;--accent:#7cc6a0}}}}
body{{margin:0;background:var(--bg);color:var(--fg);font:16px/1.5 system-ui,sans-serif;display:grid;place-items:center;min-height:100vh;padding:16px;box-sizing:border-box}}
main{{background:var(--card);border:1px solid var(--line);border-radius:12px;padding:28px;max-width:440px;width:100%}}
h1{{font-size:1.25rem;margin:0 0 12px}}p{{margin:8px 0}}.muted{{color:var(--muted);font-size:.9rem}}code{{font-size:.9em;word-break:break-all}}
ul{{padding-left:20px;margin:8px 0}}label{{display:block;margin:16px 0 4px;font-weight:600}}
input{{width:100%;box-sizing:border-box;padding:8px 10px;border:1px solid var(--line);border-radius:8px;background:var(--bg);color:var(--fg);font:inherit}}
.row{{display:flex;gap:8px;margin-top:20px}}button{{flex:1;padding:9px;border-radius:8px;border:1px solid var(--line);font:inherit;cursor:pointer;background:var(--bg);color:var(--fg)}}
button.primary{{background:var(--accent);border-color:var(--accent);color:var(--card);font-weight:600}}
</style></head><body><main>{body}</main></body></html>"#,
        escape_html(title)
    );
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'; style-src 'unsafe-inline'; frame-ancestors 'none'"),
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        html,
    )
        .into_response()
}

fn error_page(message: &str) -> Response {
    page("Cannot sign in", &format!("<h1>Cannot sign in</h1><p>{}</p>", escape_html(message)), StatusCode::BAD_REQUEST)
}

pub fn json_response(body: Value, status: StatusCode) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CACHE_CONTROL, "no-store"),
            (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
        ],
        body.to_string(),
    )
        .into_response()
}

fn oauth_error(error: &str, description: &str, status: StatusCode) -> Response {
    json_response(json!({ "error": error, "error_description": description }), status)
}

/// Back to the client with the result of an authorization request.
fn redirect_to(uri: &str, params: &[(&str, Option<&str>)]) -> Response {
    let Ok(mut url) = url::Url::parse(uri) else { return error_page("The app's redirect address is invalid.") };
    {
        let mut q = url.query_pairs_mut();
        for (k, v) in params {
            if let Some(v) = v {
                q.append_pair(k, v);
            }
        }
    }
    redirect(url.as_str())
}

fn redirect(location: &str) -> Response {
    (StatusCode::FOUND, [(header::LOCATION, location), (header::CACHE_CONTROL, "no-store")]).into_response()
}

/// Link targets with a rel, from Link headers and HTML <link>/<a> tags.
pub fn find_rels(html: &str, link_header: Option<&str>, base: &str) -> HashMap<String, String> {
    let mut rels = HashMap::new();
    let base = url::Url::parse(base).ok();
    let mut add = |rel: &str, href: &str| {
        for r in rel.to_ascii_lowercase().split_whitespace() {
            if rels.contains_key(r) {
                continue;
            }
            let joined = match &base {
                Some(b) => b.join(href).ok(),
                None => url::Url::parse(href).ok(),
            };
            if let Some(u) = joined {
                rels.insert(r.to_owned(), u.to_string());
            }
        }
    };
    if let Some(links) = link_header {
        let part_re = regex::Regex::new(r#"<([^>]*)>([^,]*(?:,\s*[^<\s][^,]*)*)"#).unwrap();
        let rel_re = regex::Regex::new(r#"(?i);\s*rel="?([^";]+)"?"#).unwrap();
        for m in part_re.captures_iter(links) {
            if let Some(rel) = rel_re.captures(&m[2]) {
                add(&rel[1], &m[1]);
            }
        }
    }
    let tag_re = regex::Regex::new(r"(?i)<(?:link|a)\b[^>]*>").unwrap();
    let attr =
        |name: &str| regex::Regex::new(&format!(r#"(?i)\b{name}\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))"#)).unwrap();
    let (rel_re, href_re) = (attr("rel"), attr("href"));
    let value = |c: regex::Captures<'_>| c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str().to_owned());
    for tag in tag_re.find_iter(html) {
        let rel = rel_re.captures(tag.as_str()).and_then(value);
        let href = href_re.captures(tag.as_str()).and_then(value);
        if let (Some(rel), Some(href)) = (rel, href) {
            add(&rel, &href.replace("&amp;", "&"));
        }
    }
    rels
}

/// A form body or query string as a map (first value wins).
fn form(text: &str) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for (k, v) in url::form_urlencoded::parse(text.as_bytes()) {
        m.entry(k.into_owned()).or_insert_with(|| v.into_owned());
    }
    m
}

/// A response body as text, or None once it passes `limit` bytes.
async fn read_limited(mut res: reqwest::Response, limit: usize) -> Result<Option<String>, String> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        body.extend_from_slice(&chunk);
        if body.len() > limit {
            return Ok(None);
        }
    }
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}

/// Up to `limit` bytes of a response body as text, stopping early on large pages.
async fn read_prefix(mut res: reqwest::Response, limit: usize) -> Result<String, String> {
    let mut body = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| e.to_string())? {
        let take = (limit.saturating_sub(body.len())).min(chunk.len());
        body.extend_from_slice(&chunk[..take]);
        if body.len() >= limit {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

pub struct OAuthServer {
    options: OAuthOptions,
    owners: Vec<String>,
    state: Mutex<State>,
    http: reqwest::Client,
    /// For client metadata documents: no redirects (they could lead anywhere).
    http_no_redirect: reqwest::Client,
}

impl OAuthServer {
    pub fn new(options: OAuthOptions) -> Result<Self, String> {
        let mut owners = Vec::new();
        for o in &options.owners {
            owners.push(canonical_profile(o).ok_or_else(|| format!("Invalid --owner \"{o}\""))?);
        }
        let store = std::fs::read(&options.store_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<StoreFile>(&b).ok())
            .unwrap_or_default();
        let agent = concat!("hedgesync/", env!("CARGO_PKG_VERSION"));
        let build = |redirects: reqwest::redirect::Policy| {
            reqwest::Client::builder().user_agent(agent).timeout(FETCH_TIMEOUT).redirect(redirects).build()
        };
        Ok(OAuthServer {
            owners,
            state: Mutex::new(State { store, ..Default::default() }),
            http: build(reqwest::redirect::Policy::limited(5)).map_err(|e| e.to_string())?,
            http_no_redirect: build(reqwest::redirect::Policy::none()).map_err(|e| e.to_string())?,
            options,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.options.issuer.trim_end_matches('/'))
    }

    /// The IndieAuth client id: this server's own client metadata document.
    fn indieauth_client_id(&self) -> String {
        self.url("/oauth/indieauth-client")
    }

    fn is_owner(&self, me: &str) -> bool {
        self.owners.iter().any(|o| o == me)
    }

    /// RFC 8414 metadata.
    pub fn metadata(&self) -> Value {
        json!({
            "issuer": self.options.issuer,
            "authorization_endpoint": self.url("/oauth/authorize"),
            "token_endpoint": self.url("/oauth/token"),
            "registration_endpoint": self.url("/oauth/register"),
            "revocation_endpoint": self.url("/oauth/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none"],
            "revocation_endpoint_auth_methods_supported": ["none"],
            "scopes_supported": self.options.scopes,
            "client_id_metadata_document_supported": true,
            "authorization_response_iss_parameter_supported": true,
        })
    }

    /// RFC 9728 protected resource metadata, for the MCP endpoint.
    pub fn resource_metadata(&self) -> Value {
        json!({
            "resource": self.options.resource,
            "authorization_servers": [self.options.issuer],
            "scopes_supported": self.options.scopes,
            "bearer_methods_supported": ["header"],
            "resource_name": "HedgeDoc notes (hedgesync)",
        })
    }

    /// Where clients find the resource metadata (sent with 401s).
    pub fn resource_metadata_url(&self) -> String {
        let path = url::Url::parse(&self.options.resource).map(|u| u.path().to_owned()).unwrap_or_default();
        self.url(&format!("/.well-known/oauth-protected-resource{}", path.trim_end_matches('/')))
    }

    fn save(&self, state: &mut State) {
        let t = now();
        state.store.tokens.retain(|_, tok| tok.expires_at >= t);
        let path = &self.options.store_path;
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
        let data = serde_json::to_vec_pretty(&state.store).unwrap_or_default();
        let written = {
            let mut o = std::fs::OpenOptions::new();
            o.write(true).create(true).truncate(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
            o.open(&tmp).and_then(|mut f| std::io::Write::write_all(&mut f, &data))
        };
        if written.is_ok() {
            let _ = std::fs::rename(&tmp, path);
        }
    }

    fn sweep(state: &mut State) {
        let t = Instant::now();
        let expired: Vec<String> =
            state.pending.iter().filter(|(_, p)| t - p.created > PENDING_TTL).map(|(k, _)| k.clone()).collect();
        for id in expired {
            if let Some(p) = state.pending.remove(&id) {
                if let Some(ia) = p.indieauth {
                    state.by_indieauth_state.remove(&ia.state);
                }
            }
        }
        state.codes.retain(|_, c| c.expires > t);
    }

    /// Verifies an access token for `resource`.
    pub fn verify(&self, token: &str) -> Option<Grant> {
        let state = self.state.lock().unwrap();
        let stored = state.store.tokens.get(&sha256_hex(token))?;
        // Owners removed from --owner lose access at once.
        let valid = stored.kind == "access"
            && stored.expires_at >= now()
            && self.is_owner(&stored.me)
            && self.resource_matches(Some(&stored.resource));
        valid.then(|| Grant { scopes: stored.scopes.clone() })
    }

    fn issue_tokens(&self, state: &mut State, client_id: &str, scopes: Vec<String>, me: &str, resource: &str) -> Value {
        let (access, refresh) = (random(), random());
        let t = now();
        let token = |kind: &str, ttl: u64| StoredToken {
            kind: kind.into(),
            client_id: client_id.into(),
            scopes: scopes.clone(),
            me: me.into(),
            resource: resource.into(),
            expires_at: t + ttl,
        };
        state.store.tokens.insert(sha256_hex(&access), token("access", ACCESS_TTL_S));
        state.store.tokens.insert(sha256_hex(&refresh), token("refresh", REFRESH_TTL_S));
        self.save(state);
        json!({
            "access_token": access, "token_type": "Bearer", "expires_in": ACCESS_TTL_S,
            "refresh_token": refresh, "scope": scopes.join(" "),
        })
    }

    /// A client by its id: a registered one, or a Client ID Metadata
    /// Document at that URL.
    async fn client(&self, client_id: &str) -> Result<Client, String> {
        {
            let state = self.state.lock().unwrap();
            if let Some(c) = state.store.clients.get(client_id) {
                return Ok(c.clone());
            }
            if let Some((c, expires)) = state.client_docs.get(client_id) {
                if Instant::now() < *expires {
                    return Ok(c.clone());
                }
            }
        }
        let url = url::Url::parse(client_id).map_err(|_| "Unknown client_id".to_owned())?;
        let local = self.options.allow_local_clients;
        let host = url.host_str().unwrap_or_default().trim_start_matches('[').trim_end_matches(']').to_owned();
        let scheme_ok = url.scheme() == "https" || (local && url.scheme() == "http" && is_loopback_host(&host));
        if !scheme_ok
            || url.path() == "/"
            || url.fragment().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(
                "client_id must be a registered id or an https URL with a path (a Client ID Metadata Document)".into(),
            );
        }
        // The URL comes from anyone: don't let it point the server at its own network,
        // and pin the validated IP(s) so DNS rebinding cannot happen before connect.
        let res = if !local {
            let port = url.port_or_known_default().unwrap_or(443);
            let addrs: Vec<std::net::SocketAddr> = match host.parse::<IpAddr>() {
                Ok(ip) => vec![std::net::SocketAddr::new(ip, port)],
                Err(_) => tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .map_err(|_| format!("Could not find the client's host {host}"))?
                    .collect(),
            };
            if addrs.is_empty() || addrs.iter().any(|a| is_private_address(a.ip())) {
                return Err(format!("The client's metadata document is on a private address ({host})"));
            }
            let pinned = reqwest::Client::builder()
                .user_agent(concat!("hedgesync/", env!("CARGO_PKG_VERSION")))
                .timeout(FETCH_TIMEOUT)
                .redirect(reqwest::redirect::Policy::none())
                .resolve_to_addrs(&host, &addrs)
                .build()
                .map_err(|e| format!("Could not fetch the client's metadata document: {e}"))?;
            pinned
                .get(client_id)
                .header(header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| format!("Could not fetch the client's metadata document: {e}"))?
        } else {
            self.http_no_redirect
                .get(client_id)
                .header(header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| format!("Could not fetch the client's metadata document: {e}"))?
        };
        if !res.status().is_success() {
            return Err(format!("Could not fetch the client's metadata document ({})", res.status().as_u16()));
        }
        if res.content_length().is_some_and(|n| n as usize > MAX_CLIENT_DOC_BYTES) {
            return Err("The client's metadata document is too large".into());
        }
        let headers = res.headers().clone();
        let text = read_limited(res, MAX_CLIENT_DOC_BYTES)
            .await
            .map_err(|e| format!("Could not fetch the client's metadata document: {e}"))?
            .ok_or_else(|| "The client's metadata document is too large".to_owned())?;
        let client = parse_client_document(client_id, &text)?;
        let ttl = cache_lifetime(&headers);
        let mut state = self.state.lock().unwrap();
        if ttl > Duration::ZERO {
            if state.client_docs.len() >= MAX_PENDING {
                if let Some(k) = state.client_docs.keys().next().cloned() {
                    state.client_docs.remove(&k);
                }
            }
            state.client_docs.insert(client_id.to_owned(), (client.clone(), Instant::now() + ttl));
        } else {
            state.client_docs.remove(client_id);
        }
        Ok(client)
    }

    /// POST /oauth/register: dynamic client registration (RFC 7591), public
    /// clients only.
    fn register(&self, body: &str) -> Response {
        let Ok(body) = serde_json::from_str::<Value>(body) else {
            return oauth_error("invalid_client_metadata", "Expected a JSON body", StatusCode::BAD_REQUEST);
        };
        let uris: Option<Vec<String>> = body["redirect_uris"]
            .as_array()
            .filter(|a| !a.is_empty())
            .and_then(|a| a.iter().map(|u| u.as_str().map(str::to_owned)).collect());
        let Some(uris) = uris else {
            return oauth_error(
                "invalid_redirect_uri",
                "redirect_uris must be a non-empty list of URLs",
                StatusCode::BAD_REQUEST,
            );
        };
        for u in &uris {
            if let Err(e) = check_redirect_uri(u) {
                return oauth_error("invalid_redirect_uri", &e, StatusCode::BAD_REQUEST);
            }
        }
        let id = format!("client-{}", random());
        let name: Option<String> = body["client_name"].as_str().map(|s| s.chars().take(200).collect());
        let uri: Option<String> = body["client_uri"].as_str().map(|s| s.chars().take(500).collect());
        let mut state = self.state.lock().unwrap();
        // A crowd of registrations would grow the file forever: keep the newest.
        if state.store.clients.len() >= 500 {
            let mut by_age: Vec<(String, u64)> =
                state.store.clients.iter().map(|(k, c)| (k.clone(), c.created)).collect();
            by_age.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
            for (k, _) in by_age.into_iter().skip(499) {
                state.store.clients.remove(&k);
            }
        }
        let created = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
        state.store.clients.insert(
            id.clone(),
            Client { name: name.clone(), uri: uri.clone(), redirect_uris: uris.clone(), document: false, created },
        );
        self.save(&mut state);
        json_response(
            json!({
                "client_id": id, "client_id_issued_at": now(), "redirect_uris": uris, "client_name": name, "client_uri": uri,
                "token_endpoint_auth_method": "none", "grant_types": ["authorization_code", "refresh_token"], "response_types": ["code"],
            }),
            StatusCode::CREATED,
        )
    }

    fn scopes_from(&self, scope: Option<&str>) -> Option<Vec<String>> {
        let scope = scope.map(str::trim).filter(|s| !s.is_empty());
        let Some(scope) = scope else { return Some(self.options.scopes.clone()) };
        let granted: Vec<String> = scope
            .split_whitespace()
            .filter(|s| self.options.scopes.iter().any(|o| o == s))
            .map(str::to_owned)
            .collect();
        (!granted.is_empty()).then_some(granted)
    }

    fn resource_matches(&self, given: Option<&str>) -> bool {
        let Some(given) = given else { return true };
        let trim = |s: &str| s.trim_end_matches('/').to_owned();
        trim(given) == trim(&self.options.resource) || trim(given) == trim(&self.options.issuer)
    }

    /// GET /oauth/authorize: check the request, then ask the owner to approve it.
    async fn authorize(&self, query: &str) -> Response {
        Self::sweep(&mut self.state.lock().unwrap());
        let q = form(query);
        let get = |k: &str| q.get(k).map(String::as_str);
        let (Some(client_id), Some(redirect_uri)) = (get("client_id"), get("redirect_uri")) else {
            return error_page("The app did not say who it is (client_id and redirect_uri are required).");
        };
        let client = match self.client(client_id).await {
            Ok(c) => c,
            Err(e) => return error_page(&format!("{e}.")),
        };
        if !client.redirect_uris.iter().any(|r| redirect_matches(r, redirect_uri)) {
            return error_page("The app asked to be sent back to an address it has not registered.");
        }
        let state = get("state");
        let issuer = self.options.issuer.as_str();
        let fail = |error: &str, description: &str| {
            redirect_to(
                redirect_uri,
                &[
                    ("error", Some(error)),
                    ("error_description", Some(description)),
                    ("state", state),
                    ("iss", Some(issuer)),
                ],
            )
        };
        if get("response_type") != Some("code") {
            return fail("unsupported_response_type", "Only response_type=code is supported");
        }
        let Some(challenge) = get("code_challenge").filter(|_| get("code_challenge_method") == Some("S256")) else {
            return fail("invalid_request", "PKCE with S256 is required");
        };
        if !self.resource_matches(get("resource")) {
            return fail("invalid_target", &format!("This server only issues tokens for {}", self.options.resource));
        }
        let Some(scopes) = self.scopes_from(get("scope")) else {
            return fail("invalid_scope", &format!("Scopes offered: {}", self.options.scopes.join(" ")));
        };
        let id = random();
        let csrf = random();
        let pending = Pending {
            client_id: client_id.to_owned(),
            client,
            redirect_uri: redirect_uri.to_owned(),
            state: state.map(str::to_owned),
            code_challenge: challenge.to_owned(),
            scopes,
            csrf: csrf.clone(),
            created: Instant::now(),
            indieauth: None,
        };
        let mut html = self.consent_page(&id, &pending, None);
        let secure = if self.options.issuer.starts_with("https://") { "; Secure" } else { "" };
        if let Ok(v) =
            HeaderValue::from_str(&format!("{CSRF_COOKIE}={csrf}; HttpOnly; SameSite=Lax; Path=/oauth{secure}"))
        {
            html.headers_mut().append(header::SET_COOKIE, v);
        }
        let mut st = self.state.lock().unwrap();
        if st.pending.len() >= MAX_PENDING {
            if let Some(oldest) = st.pending.iter().min_by_key(|(_, p)| p.created).map(|(k, _)| k.clone()) {
                st.pending.remove(&oldest);
            }
        }
        st.pending.insert(id, pending);
        html
    }

    fn consent_page(&self, id: &str, p: &Pending, problem: Option<&str>) -> Response {
        let host_of = |u: &str| {
            url::Url::parse(u)
                .ok()
                .and_then(|u| {
                    u.host_str().map(|h| match u.port() {
                        Some(port) => format!("{h}:{port}"),
                        None => h.to_owned(),
                    })
                })
                .unwrap_or_else(|| u.to_owned())
        };
        let back = host_of(&p.redirect_uri);
        // Names are self-declared; where the client comes from is what can be trusted.
        let from = if p.client.document {
            format!("Its details come from <code>{}</code>.", escape_html(&host_of(&p.client_id)))
        } else {
            "It registered itself with this server, so its name is unverified.".to_owned()
        };
        let app = p.client.name.clone().unwrap_or_else(|| {
            if p.client.document {
                host_of(&p.client_id)
            } else {
                "An unnamed app".into()
            }
        });
        let loopback_only = p
            .client
            .redirect_uris
            .iter()
            .all(|u| url::Url::parse(u).ok().and_then(|u| u.host_str().map(is_loopback_host)).unwrap_or(false));
        let what = |s: &str| {
            match s {
                "read" => "Read and search your notes, and see who is in them",
                "edit" => "Change your notes",
                "create" => "Create notes",
                other => other,
            }
            .to_owned()
        };
        let items: String = p.scopes.iter().map(|s| format!("<li>{}</li>", escape_html(&what(s)))).collect();
        let problem = problem.map(|m| format!("<p><strong>{}</strong></p>", escape_html(m))).unwrap_or_default();
        let warning = if loopback_only {
            "<p><strong>The app receives access on your own computer.</strong> Any program there could pose as it: only allow this if you just started signing in from that app.</p>"
        } else {
            ""
        };
        let prefill = if self.owners.len() == 1 { self.owners[0].as_str() } else { "" };
        page(
            "Allow access to HedgeDoc notes",
            &format!(
                r#"
<h1>Allow {} to use your HedgeDoc notes?</h1>
{problem}
<p class="muted">{from}</p>
<ul>{items}</ul>
<p>Afterwards you are sent to <code>{}</code>.</p>
{warning}
<p class="muted">It acts as the HedgeDoc account this server is signed in with.</p>
<form method="post" action="/oauth/authorize">
<input type="hidden" name="request" value="{}">
<label for="me">Sign in with your website</label>
<input id="me" name="me" type="url" required autocomplete="url" value="{}" placeholder="https://you.example.com/">
<div class="row"><button type="submit" name="decision" value="deny">Deny</button><button class="primary" type="submit" name="decision" value="allow">Allow</button></div>
</form>"#,
                escape_html(&app),
                escape_html(&back),
                escape_html(id),
                escape_html(prefill)
            ),
            StatusCode::OK,
        )
    }

    /// POST /oauth/authorize: the owner's decision; on allow, off to their
    /// IndieAuth server.
    async fn decide(&self, body: &str, headers: &HeaderMap) -> Response {
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            if origin.trim_end_matches('/') != self.options.issuer.trim_end_matches('/') {
                return error_page("This sign-in request came from another site. Start again from the app.");
            }
        }
        if let Some(site) = headers.get("sec-fetch-site").and_then(|v| v.to_str().ok()) {
            if !matches!(site, "same-origin" | "none") {
                return error_page("This sign-in request came from another site. Start again from the app.");
            }
        }
        let csrf = cookie_value(headers, CSRF_COOKIE);
        let f = form(body);
        let id = f.get("request").cloned().unwrap_or_default();
        {
            let mut st = self.state.lock().unwrap();
            Self::sweep(&mut st);
            let Some(p) = st.pending.get(&id).filter(|p| p.indieauth.is_none()) else {
                return error_page("This sign-in has expired. Start again from the app.");
            };
            if !csrf.is_some_and(|c| same(c.as_bytes(), p.csrf.as_bytes())) {
                return error_page(
                    "This sign-in request did not come from the consent page. Start again from the app.",
                );
            }
            if f.get("decision").map(String::as_str) != Some("allow") {
                let (uri, state) = (p.redirect_uri.clone(), p.state.clone());
                st.pending.remove(&id);
                return redirect_to(
                    &uri,
                    &[
                        ("error", Some("access_denied")),
                        ("error_description", Some("The owner denied access")),
                        ("state", state.as_deref()),
                        ("iss", Some(&self.options.issuer)),
                    ],
                );
            }
        }
        let consent_again = |problem: &str| {
            let st = self.state.lock().unwrap();
            match st.pending.get(&id) {
                Some(p) => self.consent_page(&id, p, Some(problem)),
                None => error_page("This sign-in has expired. Start again from the app."),
            }
        };
        let Some(me) = canonical_profile(f.get("me").map(String::as_str).unwrap_or("")) else {
            return consent_again("That is not a web address.");
        };
        if !self.is_owner(&me) {
            return consent_again(&format!("{me} may not use this server."));
        }
        let (endpoint, issuer) = match self.discover(&me).await {
            Ok(e) => e,
            Err(e) => return consent_again(&format!("Could not find your IndieAuth server: {e}")),
        };
        let (verifier, ia_state) = (random(), random());
        let Ok(mut url) = url::Url::parse(&endpoint) else {
            return consent_again("Your IndieAuth server's address is invalid.");
        };
        url.query_pairs_mut()
            .append_pair("response_type", "code")
            .append_pair("client_id", &self.indieauth_client_id())
            .append_pair("redirect_uri", &self.url("/oauth/indieauth-callback"))
            .append_pair("state", &ia_state)
            .append_pair("code_challenge", &pkce_challenge(&verifier))
            .append_pair("code_challenge_method", "S256")
            .append_pair("me", &me);
        let mut st = self.state.lock().unwrap();
        let Some(p) = st.pending.get_mut(&id).filter(|p| p.indieauth.is_none()) else {
            return error_page("This sign-in has expired. Start again from the app.");
        };
        p.indieauth = Some(IndieAuthStep { me, endpoint, issuer, verifier, state: ia_state.clone() });
        st.by_indieauth_state.insert(ia_state, id);
        redirect(url.as_str())
    }

    /// IndieAuth discovery: metadata via rel=indieauth-metadata, or the older
    /// rel=authorization_endpoint. (endpoint, issuer)
    async fn discover(&self, me: &str) -> Result<(String, Option<String>), String> {
        let res = self
            .http
            .get(me)
            .header(header::ACCEPT, "text/html, application/xhtml+xml")
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !res.status().is_success() {
            return Err(format!("{me} answered {}", res.status().as_u16()));
        }
        let final_url = res.url().to_string();
        let links: Vec<&str> = res.headers().get_all("link").iter().filter_map(|v| v.to_str().ok()).collect();
        let link = (!links.is_empty()).then(|| links.join(", "));
        let html = read_prefix(res, MAX_DOC_BYTES).await?;
        let rels = find_rels(&html, link.as_deref(), &final_url);
        if let Some(metadata_url) = rels.get("indieauth-metadata") {
            let m = self
                .http
                .get(metadata_url)
                .header(header::ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| e.to_string())?;
            if !m.status().is_success() {
                return Err(format!("its metadata ({metadata_url}) answered {}", m.status().as_u16()));
            }
            let text = m.text().await.map_err(|e| e.to_string())?;
            let meta: Value = serde_json::from_str(&text).map_err(|_| "its metadata is not JSON".to_owned())?;
            let Some(endpoint) = meta["authorization_endpoint"].as_str() else {
                return Err("its metadata has no authorization_endpoint".into());
            };
            return Ok((endpoint.to_owned(), meta["issuer"].as_str().map(str::to_owned)));
        }
        match rels.get("authorization_endpoint") {
            Some(a) => Ok((a.clone(), None)),
            None => Err(format!("{me} links no IndieAuth server (rel=\"indieauth-metadata\")")),
        }
    }

    /// GET /oauth/indieauth-callback: the owner's IndieAuth server sends them
    /// back here.
    async fn indieauth_callback(&self, query: &str, headers: &HeaderMap) -> Response {
        let csrf = cookie_value(headers, CSRF_COOKIE);
        let q = form(query);
        let get = |k: &str| q.get(k).map(String::as_str);
        let pending = {
            let mut st = self.state.lock().unwrap();
            Self::sweep(&mut st);
            let id = st.by_indieauth_state.remove(get("state").unwrap_or(""));
            let p = id.and_then(|id| st.pending.remove(&id));
            match p {
                Some(p) if p.indieauth.is_some() => p,
                _ => return error_page("This sign-in has expired. Start again from the app."),
            }
        };
        if !csrf.is_some_and(|c| same(c.as_bytes(), pending.csrf.as_bytes())) {
            return error_page(
                "This sign-in did not finish in the same browser that started it. Start again from the app.",
            );
        }
        let ia = pending.indieauth.as_ref().unwrap();
        let issuer = self.options.issuer.as_str();
        let back = |error: &str, description: &str| {
            redirect_to(
                &pending.redirect_uri,
                &[
                    ("error", Some(error)),
                    ("error_description", Some(description)),
                    ("state", pending.state.as_deref()),
                    ("iss", Some(issuer)),
                ],
            )
        };
        if let Some(e) = get("error") {
            return back("access_denied", &format!("Sign-in failed: {}", get("error_description").unwrap_or(e)));
        }
        if let Some(expected) = &ia.issuer {
            if get("iss") != Some(expected.as_str()) {
                return back("access_denied", "Sign-in failed: the answer came from the wrong server");
            }
        }
        let Some(code) = get("code") else { return back("access_denied", "Sign-in failed: no code") };
        let confirmed: Result<String, String> = async {
            let res = self
                .http
                .post(&ia.endpoint)
                .header(header::ACCEPT, "application/json")
                .form(&[
                    ("grant_type", "authorization_code"),
                    ("code", code),
                    ("client_id", &self.indieauth_client_id()),
                    ("redirect_uri", &self.url("/oauth/indieauth-callback")),
                    ("code_verifier", &ia.verifier),
                ])
                .send()
                .await
                .map_err(|e| e.to_string())?;
            let status = res.status();
            let text = res.text().await.map_err(|e| e.to_string())?;
            let body: Value = serde_json::from_str(&text)
                .map_err(|_| format!("an answer that is not JSON (status {})", status.as_u16()))?;
            match body["me"].as_str() {
                Some(me) if status.is_success() => canonical_profile(me).ok_or_else(|| "an invalid profile URL".into()),
                _ => Err(body["error"]
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("status {}", status.as_u16()))),
            }
        }
        .await;
        let me = match confirmed {
            Ok(me) => me,
            Err(e) => return back("access_denied", &format!("Sign-in could not be confirmed: {e}")),
        };
        // The answer must be for the person we sent there, whose server we asked.
        if me != ia.me || !self.is_owner(&me) {
            return back("access_denied", &format!("{me} may not use this server"));
        }
        let ours = random();
        self.state.lock().unwrap().codes.insert(
            ours.clone(),
            Code {
                client_id: pending.client_id.clone(),
                redirect_uri: pending.redirect_uri.clone(),
                code_challenge: pending.code_challenge.clone(),
                scopes: pending.scopes.clone(),
                me,
                expires: Instant::now() + CODE_TTL,
            },
        );
        redirect_to(
            &pending.redirect_uri,
            &[("code", Some(&ours)), ("state", pending.state.as_deref()), ("iss", Some(issuer))],
        )
    }

    /// POST /oauth/token: authorization_code and refresh_token grants.
    fn token(&self, body: &str) -> Response {
        let f = form(body);
        let get = |k: &str| f.get(k).map(String::as_str);
        let bad = |error: &str, description: &str| oauth_error(error, description, StatusCode::BAD_REQUEST);
        let mut st = self.state.lock().unwrap();
        Self::sweep(&mut st);
        let client_id = get("client_id");
        match get("grant_type") {
            Some("authorization_code") => {
                // Single use.
                let Some(code) = st.codes.remove(get("code").unwrap_or("")) else {
                    return bad("invalid_grant", "Unknown, used or expired code");
                };
                if client_id != Some(code.client_id.as_str()) {
                    return bad("invalid_grant", "The code was issued to another client");
                }
                if get("redirect_uri") != Some(code.redirect_uri.as_str()) {
                    return bad("invalid_grant", "redirect_uri differs from the authorization request");
                }
                let verifier = get("code_verifier").unwrap_or("");
                if !same(pkce_challenge(verifier).as_bytes(), code.code_challenge.as_bytes()) {
                    return bad("invalid_grant", "PKCE verification failed");
                }
                if !self.resource_matches(get("resource")) {
                    return bad("invalid_target", &format!("Tokens are only for {}", self.options.resource));
                }
                let resource = self.options.resource.clone();
                json_response(
                    self.issue_tokens(&mut st, &code.client_id, code.scopes, &code.me, &resource),
                    StatusCode::OK,
                )
            }
            Some("refresh_token") => {
                let hash = sha256_hex(get("refresh_token").unwrap_or(""));
                let Some(stored) =
                    st.store.tokens.get(&hash).filter(|t| t.kind == "refresh" && t.expires_at >= now()).cloned()
                else {
                    return bad("invalid_grant", "Unknown or expired refresh token");
                };
                if client_id.is_some_and(|c| c != stored.client_id) {
                    return bad("invalid_grant", "The token was issued to another client");
                }
                if !self.is_owner(&stored.me) {
                    return bad("invalid_grant", "This user may no longer use the server");
                }
                let mut scopes: Vec<String> =
                    stored.scopes.iter().filter(|s| self.options.scopes.contains(s)).cloned().collect();
                if let Some(asked) = get("scope").filter(|s| !s.trim().is_empty()) {
                    let wanted: Vec<String> = asked.split_whitespace().map(str::to_owned).collect();
                    if wanted.iter().any(|s| !scopes.contains(s)) {
                        return bad("invalid_scope", "A refresh cannot add scopes");
                    }
                    scopes = wanted;
                }
                st.store.tokens.remove(&hash); // rotation
                json_response(
                    self.issue_tokens(&mut st, &stored.client_id, scopes, &stored.me, &stored.resource),
                    StatusCode::OK,
                )
            }
            _ => bad("unsupported_grant_type", "Use authorization_code or refresh_token"),
        }
    }

    /// POST /oauth/revoke (RFC 7009): forget a token; always 200.
    fn revoke(&self, body: &str) -> Response {
        let f = form(body);
        let hash = sha256_hex(f.get("token").map(String::as_str).unwrap_or(""));
        let mut st = self.state.lock().unwrap();
        if st.store.tokens.remove(&hash).is_some() {
            self.save(&mut st);
        }
        (StatusCode::OK, [(header::CACHE_CONTROL, "no-store"), (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")])
            .into_response()
    }

    /// This server as an IndieAuth client (its client metadata document).
    fn indieauth_client(&self) -> Response {
        json_response(
            json!({
                "client_id": self.indieauth_client_id(),
                "client_name": "hedgesync MCP server",
                "client_uri": format!("{}/", self.options.issuer.trim_end_matches('/')),
                "redirect_uris": [self.url("/oauth/indieauth-callback")],
            }),
            StatusCode::OK,
        )
    }

    /// Routes the authorization server's endpoints and discovery documents;
    /// None for other paths.
    pub async fn route(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        body: &str,
        headers: &HeaderMap,
    ) -> Option<Response> {
        let get = method == Method::GET;
        let post = method == Method::POST;
        if get && path == "/.well-known/oauth-authorization-server" {
            return Some(json_response(self.metadata(), StatusCode::OK));
        }
        if get && path.starts_with("/.well-known/oauth-protected-resource") {
            return Some(json_response(self.resource_metadata(), StatusCode::OK));
        }
        if !path.starts_with("/oauth/") {
            return None;
        }
        if method == Method::OPTIONS {
            return Some(
                (
                    StatusCode::NO_CONTENT,
                    [
                        (header::ACCESS_CONTROL_ALLOW_ORIGIN, "*"),
                        (header::ACCESS_CONTROL_ALLOW_METHODS, "GET, POST"),
                        (header::ACCESS_CONTROL_ALLOW_HEADERS, "content-type, authorization"),
                    ],
                )
                    .into_response(),
            );
        }
        Some(match path {
            "/oauth/authorize" if get => self.authorize(query).await,
            "/oauth/authorize" if post => self.decide(body, headers).await,
            "/oauth/indieauth-callback" if get => self.indieauth_callback(query, headers).await,
            "/oauth/token" if post => self.token(body),
            "/oauth/register" if post => self.register(body),
            "/oauth/revoke" if post => self.revoke(body),
            "/oauth/indieauth-client" if get => self.indieauth_client(),
            _ => oauth_error("invalid_request", "Unknown endpoint or method", StatusCode::NOT_FOUND),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles() {
        assert_eq!(canonical_profile("Example.COM").as_deref(), Some("https://example.com/"));
        assert_eq!(canonical_profile(" https://you.example.com/me#x ").as_deref(), Some("https://you.example.com/me"));
        assert_eq!(canonical_profile("http://127.0.0.1:8080").as_deref(), Some("http://127.0.0.1:8080/"));
        assert_eq!(canonical_profile(""), None);
    }

    #[test]
    fn private_addresses() {
        for ip in [
            "10.1.2.3",
            "127.0.0.1",
            "192.168.0.1",
            "172.20.0.1",
            "169.254.1.1",
            "100.64.0.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert!(is_private_address(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700::1111", "172.32.0.1"] {
            assert!(!is_private_address(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn cache_lifetimes() {
        let h = |pairs: &[(&'static str, &'static str)]| {
            let mut m = reqwest::header::HeaderMap::new();
            for (k, v) in pairs {
                m.insert(*k, v.parse().unwrap());
            }
            m
        };
        assert_eq!(cache_lifetime(&h(&[])), CLIENT_DOC_DEFAULT_TTL);
        assert_eq!(cache_lifetime(&h(&[("cache-control", "public, max-age=60")])), Duration::from_secs(60));
        assert_eq!(cache_lifetime(&h(&[("cache-control", "no-store")])), Duration::ZERO);
        assert_eq!(cache_lifetime(&h(&[("cache-control", "max-age=999999")])), CLIENT_DOC_MAX_TTL);
        assert_eq!(cache_lifetime(&h(&[("expires", "Thu, 01 Jan 1970 00:00:00 GMT")])), Duration::ZERO);
    }

    #[test]
    fn client_documents() {
        let id = "https://app.example.com/client.json";
        let ok = json!({ "client_id": id, "client_name": " App ", "redirect_uris": ["http://127.0.0.1/cb", "https://app.example.com/cb"] });
        let c = parse_client_document(id, &ok.to_string()).unwrap();
        assert_eq!(c.name.as_deref(), Some("App"));
        assert!(c.document);
        let bad = |v: Value| parse_client_document(id, &v.to_string()).unwrap_err();
        assert!(bad(json!({ "client_id": "https://other", "client_name": "x", "redirect_uris": ["https://a/cb"] }))
            .contains("different client_id"));
        assert!(bad(json!({ "client_id": id, "client_name": "x", "redirect_uris": ["http://evil.example/cb"] }))
            .contains("use https"));
        assert!(bad(json!({ "client_id": id, "client_name": "x", "redirect_uris": ["http://127.evil.com/cb"] }))
            .contains("use https"));
        assert!(bad(json!({ "client_id": id, "client_name": "x", "redirect_uris": ["javascript:alert(1)"] }))
            .contains("use https"));
        assert!(bad(json!({ "client_id": id, "client_name": "x", "redirect_uris": ["https://a/cb"], "token_endpoint_auth_method": "client_secret_basic" })).contains("public clients"));
        assert!(bad(json!({ "client_id": id, "client_name": "x", "redirect_uris": ["https://a/cb"], "grant_types": ["implicit"] })).contains("authorization_code"));
        assert!(parse_client_document(id, "nope").unwrap_err().contains("not JSON"));
    }

    #[test]
    fn redirects() {
        assert!(redirect_matches("https://a.example/cb", "https://a.example/cb"));
        assert!(redirect_matches("http://127.0.0.1/cb", "http://127.0.0.1:5555/cb"));
        assert!(!redirect_matches("http://127.0.0.1/cb", "http://127.0.0.1:5555/other"));
        assert!(!redirect_matches("https://a.example/cb", "https://a.example:444/cb"));
    }

    #[test]
    fn rels() {
        let html = r#"<html><head><link rel="authorization_endpoint" href="/auth"><link href='https://x.example/meta' rel='indieauth-metadata me'></head><a rel=me href=https://social.example/@u>u</a></html>"#;
        let r = find_rels(html, Some(r#"<https://hdr.example/token>; rel="token_endpoint""#), "https://you.example/");
        assert_eq!(r["authorization_endpoint"], "https://you.example/auth");
        assert_eq!(r["indieauth-metadata"], "https://x.example/meta");
        assert_eq!(r["me"], "https://x.example/meta");
        assert_eq!(r["token_endpoint"], "https://hdr.example/token");
    }
}
