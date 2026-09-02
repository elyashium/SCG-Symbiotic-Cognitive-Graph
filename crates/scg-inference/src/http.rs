//! A blocking HTTP/1.1 client over `std::net::TcpStream`, plain `http://` only.
//!
//! This exists for one reason: **it must build on a machine with no C toolchain.**
//!
//! The obvious answer is `reqwest`, and this crate does have it behind the `api`
//! feature. But `reqwest` with TLS pulls in a crypto provider that compiles C and
//! assembly, and on a fresh Windows box without Visual Studio Build Tools that is
//! where the build stops. Meanwhile the model server people actually run locally —
//! Ollama, `llama-server`, LM Studio, vLLM — listens on `http://127.0.0.1`, where
//! there is no TLS to do. So the common case needs none of it.
//!
//! What that buys is concrete: this module and the backend on top of it are compiled
//! **unconditionally** — there is no feature to enable, because there is no dependency
//! a feature could save you from — so a small language model is reachable from a plain
//! `cargo build --workspace`. Which backend runs is a runtime flag (`--scorer`,
//! `--reasoner`, `--embedder`), not a compile-time one. See `BUILD.md` tier 2.
//!
//! ## Scope, stated so nobody mistakes this for a general client
//!
//! - `http://` only. `https://` is refused at parse time with a message naming the
//!   `api` feature, rather than attempting a plaintext connection to port 443 and
//!   reporting whatever garbage comes back as a model error.
//! - No redirects, no cookies, no keep-alive, no proxy support, no compression.
//!   One request, one connection, `Connection: close`.
//! - Responses are bounded ([`MAX_BODY`]) and framed by `Content-Length`,
//!   `Transfer-Encoding: chunked`, or connection close — in that order. A server
//!   that announces neither and never closes is bounded by the read timeout instead
//!   of hanging forever, which is the failure mode that matters when the thing on
//!   the other end is a model server under load.
//!
//! ## Blocking is the point
//!
//! Every call here parks its thread. That is correct in this crate: the caller is a
//! [`crate::pool`] worker on a dedicated `std::thread`, with no tokio context to
//! stall. Network waits belong off the executor for exactly the same reason token
//! generation does — see the [`crate::pool`] module docs.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Ceiling on a response, headers included.
///
/// A chat completion is kilobytes. Four megabytes is far above anything legitimate
/// and far below anything that threatens the process, which is the right place for a
/// bound whose only job is to stop a misconfigured endpoint — an HTML error page, a
/// streaming route hit by mistake — from being read into memory without limit.
pub const MAX_BODY: usize = 4 * 1024 * 1024;

/// Ceiling on the header block alone, checked before headers are complete.
///
/// Without this, a server that never sends `\r\n\r\n` is only bounded by
/// [`MAX_BODY`], so the diagnostic would be "response too large" for what is
/// actually "this is not an HTTP server".
const MAX_HEADERS: usize = 64 * 1024;

const READ_CHUNK: usize = 8 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpError {
    /// The URL could not be used at all. A caller-side mistake, reportable before
    /// any socket is opened.
    Url(String),
    /// DNS, connect, read, or write failed.
    Io(String),
    /// A reply arrived but was not HTTP the client could frame.
    Protocol(String),
    /// A complete reply arrived with a non-2xx status. `body` is clipped by the
    /// caller before it reaches a log.
    Status { code: u16, body: String },
}

impl std::fmt::Display for HttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HttpError::Url(why) => write!(f, "bad url: {why}"),
            HttpError::Io(why) => write!(f, "{why}"),
            HttpError::Protocol(why) => write!(f, "malformed HTTP response: {why}"),
            HttpError::Status { code, body } => write!(f, "HTTP {code}: {body}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// A parsed `http://` URL, split into the parts a request line needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpUrl {
    /// Host without brackets, so `[::1]` parses to `::1`.
    pub host: String,
    pub port: u16,
    /// Origin-form target: always starts with `/`, query string included.
    pub path: String,
}

impl HttpUrl {
    /// Parse `http://host[:port][/path][?query]`.
    ///
    /// Deliberately strict. Every rejection below is a case where guessing would
    /// produce a confusing *model* error several layers up instead of a clear
    /// configuration error here.
    pub fn parse(raw: &str) -> Result<HttpUrl, HttpError> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(HttpError::Url("empty".to_string()));
        }
        let lower = raw.to_ascii_lowercase();

        // Sliced off the *original* string by the prefix's length, not off `lower`:
        // the scheme is matched case-insensitively, but a host with non-ASCII
        // characters must survive with its case intact. `to_ascii_lowercase` only
        // rewrites ASCII and is length-preserving, so the index is the same in both.
        let rest = if lower.starts_with("http://") {
            &raw["http://".len()..]
        } else if lower.starts_with("https://") {
            return Err(HttpError::Url(
                "https is not supported by the built-in client (no TLS, by design so the \
                 default build needs no C toolchain); use a plain http:// endpoint, or \
                 rebuild with `--features api` for the reqwest backend"
                    .to_string(),
            ));
        } else if lower.contains("://") {
            return Err(HttpError::Url(format!(
                "unsupported scheme in {raw:?}; expected http://"
            )));
        } else {
            // Bare `127.0.0.1:11434/v1`. Accepted, because it is what people type.
            raw
        };

        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        if authority.is_empty() {
            return Err(HttpError::Url(format!("no host in {raw:?}")));
        }
        if authority.contains('@') {
            return Err(HttpError::Url(
                "userinfo in the URL is not supported; set SCG_API_KEY instead, which is \
                 sent as a bearer token and kept out of audit entries"
                    .to_string(),
            ));
        }

        let (host, port) = split_authority(authority)?;
        if host.is_empty() {
            return Err(HttpError::Url(format!("no host in {raw:?}")));
        }

        Ok(HttpUrl {
            host,
            port,
            path: path.to_string(),
        })
    }

    /// Same host and port, different target. Used to reach a second route on one
    /// configured base — chat completions and embeddings, for instance.
    pub fn with_path(&self, path: &str) -> HttpUrl {
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        HttpUrl {
            host: self.host.clone(),
            port: self.port,
            path,
        }
    }

    /// `host:port`, in the form the `Host` header wants. Never carries the path,
    /// the query, or a credential — this is what audit entries are built from.
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

/// Split `host:port`, `host`, `[v6]:port`, or `[v6]`. Defaults to port 80.
fn split_authority(authority: &str) -> Result<(String, u16), HttpError> {
    if let Some(rest) = authority.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return Err(HttpError::Url(format!(
                "unterminated IPv6 literal in {authority:?}"
            )));
        };
        let host = rest[..close].to_string();
        let after = &rest[close + 1..];
        let port = match after.strip_prefix(':') {
            Some(p) => parse_port(p)?,
            None if after.is_empty() => 80,
            None => {
                return Err(HttpError::Url(format!(
                    "unexpected {after:?} after IPv6 literal"
                )))
            }
        };
        return Ok((host, port));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Ok((host.to_string(), parse_port(port)?)),
        None => Ok((authority.to_string(), 80)),
    }
}

fn parse_port(raw: &str) -> Result<u16, HttpError> {
    raw.parse::<u16>()
        .map_err(|_| HttpError::Url(format!("bad port {raw:?}")))
        .and_then(|p| {
            if p == 0 {
                Err(HttpError::Url("port 0 is not a destination".to_string()))
            } else {
                Ok(p)
            }
        })
}

/// POST a JSON body and return the response body as a string.
///
/// A non-2xx status becomes [`HttpError::Status`] *with* the body attached, because a
/// 400 from a chat endpoint almost always explains itself and an operator reading an
/// audit entry should not have to reproduce the call to find out why.
pub fn post_json(
    url: &HttpUrl,
    body: &str,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<String, HttpError> {
    request("POST", url, Some(body), bearer, timeout)
}

/// GET and return the response body as a string.
///
/// Used for liveness and model-listing probes. Kept separate from `post_json` rather
/// than POSTing an empty object at a read-only route, which some servers answer with
/// 405 and others with a confusing 400 — a probe whose failure mode is ambiguous is
/// not a probe.
pub fn get(url: &HttpUrl, bearer: Option<&str>, timeout: Duration) -> Result<String, HttpError> {
    request("GET", url, None, bearer, timeout)
}

fn request(
    method: &str,
    url: &HttpUrl,
    body: Option<&str>,
    bearer: Option<&str>,
    timeout: Duration,
) -> Result<String, HttpError> {
    // Built before the connection so a rejected credential costs no socket.
    if let Some(key) = bearer {
        // Header injection guard: a credential with a newline in it would otherwise
        // let an environment variable append arbitrary headers.
        if key.contains(['\r', '\n']) {
            return Err(HttpError::Url(
                "credential contains a newline; refusing to build a request from it".to_string(),
            ));
        }
    }

    let mut req = String::with_capacity(body.map_or(0, str::len) + 256);
    req.push_str(method);
    req.push(' ');
    req.push_str(&url.path);
    req.push_str(" HTTP/1.1\r\n");
    req.push_str("Host: ");
    req.push_str(&url.authority());
    req.push_str("\r\n");
    req.push_str("Accept: application/json\r\n");
    req.push_str("User-Agent: scg-inference/0.1\r\n");
    // No keep-alive. One request per connection is slower and much easier to get
    // right, and the pool already bounds how many are in flight.
    req.push_str("Connection: close\r\n");
    if let Some(key) = bearer {
        req.push_str("Authorization: Bearer ");
        req.push_str(key);
        req.push_str("\r\n");
    }
    if let Some(body) = body {
        req.push_str("Content-Type: application/json\r\n");
        // Byte length, not character count: a prompt with an em-dash in it makes
        // those differ, and a short Content-Length truncates the JSON server-side
        // into a 400 that reads like a malformed request the caller did not send.
        req.push_str("Content-Length: ");
        req.push_str(&body.len().to_string());
        req.push_str("\r\n");
    }
    req.push_str("\r\n");

    let mut stream = connect(url, timeout)?;
    stream
        .write_all(req.as_bytes())
        .and_then(|()| match body {
            Some(b) => stream.write_all(b.as_bytes()),
            None => Ok(()),
        })
        .and_then(|()| stream.flush())
        .map_err(|e| HttpError::Io(format!("write to {} failed: {e}", url.authority())))?;

    let (code, body) = read_response(&mut stream, &url.authority())?;
    if (200..300).contains(&code) {
        Ok(body)
    } else {
        Err(HttpError::Status { code, body })
    }
}

fn connect(url: &HttpUrl, timeout: Duration) -> Result<TcpStream, HttpError> {
    let addrs = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|e| {
            HttpError::Io(format!(
                "could not resolve {}: {e}",
                url.authority()
            ))
        })?;

    let mut last: Option<String> = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(s) => {
                // Both directions get a deadline. Without a read timeout a server
                // that accepts the connection and then stalls parks this worker
                // thread permanently, and the pool loses a worker with no error.
                let _ = s.set_read_timeout(Some(timeout));
                let _ = s.set_write_timeout(Some(timeout));
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            Err(e) => last = Some(e.to_string()),
        }
    }
    Err(HttpError::Io(match last {
        Some(e) => format!(
            "could not connect to {}: {e} — is the model server running?",
            url.authority()
        ),
        None => format!("{} resolved to no addresses", url.authority()),
    }))
}

enum Framing {
    Length(usize),
    Chunked,
    ToEof,
}

fn read_response(stream: &mut TcpStream, authority: &str) -> Result<(u16, String), HttpError> {
    let mut buf: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let mut chunk = [0u8; READ_CHUNK];
    let mut header_end: Option<usize> = None;
    let mut framing = Framing::ToEof;

    loop {
        if let Some(h) = header_end {
            let complete = match framing {
                Framing::Length(n) => buf.len() >= h.saturating_add(n),
                Framing::Chunked => dechunk(&buf[h..]).is_some(),
                Framing::ToEof => false,
            };
            if complete {
                break;
            }
        }

        let n = match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                // A timeout here with a complete-looking header block is still a
                // failure: a truncated JSON body would parse as unusable model
                // output, which would be recorded as the model's fault.
                return Err(HttpError::Io(format!(
                    "read from {authority} failed after {} bytes: {e}",
                    buf.len()
                )));
            }
        };
        buf.extend_from_slice(&chunk[..n]);

        if buf.len() > MAX_BODY {
            return Err(HttpError::Protocol(format!(
                "response from {authority} exceeded {MAX_BODY} bytes"
            )));
        }

        if header_end.is_none() {
            match find(&buf, b"\r\n\r\n") {
                Some(idx) => {
                    header_end = Some(idx + 4);
                    framing = parse_framing(&buf[..idx])?;
                }
                None if buf.len() > MAX_HEADERS => {
                    return Err(HttpError::Protocol(format!(
                        "no header terminator in the first {MAX_HEADERS} bytes from \
                         {authority}; is that an HTTP server?"
                    )));
                }
                None => {}
            }
        }
    }

    let Some(h) = header_end else {
        return Err(HttpError::Protocol(format!(
            "{authority} closed the connection after {} bytes without completing headers",
            buf.len()
        )));
    };

    let code = parse_status(&buf[..h])?;

    let body_bytes: Vec<u8> = match framing {
        Framing::Length(n) => {
            let end = h.saturating_add(n).min(buf.len());
            buf[h..end].to_vec()
        }
        Framing::Chunked => match dechunk(&buf[h..]) {
            Some(b) => b,
            None => {
                return Err(HttpError::Protocol(format!(
                    "truncated chunked body from {authority}"
                )))
            }
        },
        Framing::ToEof => buf[h..].to_vec(),
    };

    // Lossy rather than an error. A body that is almost-UTF-8 is far more useful in
    // a diagnostic than "invalid utf-8", and the JSON parse downstream is what
    // decides whether it is usable.
    Ok((code, String::from_utf8_lossy(&body_bytes).into_owned()))
}

fn parse_status(head: &[u8]) -> Result<u16, HttpError> {
    let text = String::from_utf8_lossy(head);
    let Some(line) = text.lines().next() else {
        return Err(HttpError::Protocol("empty status line".to_string()));
    };
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(HttpError::Protocol(format!(
            "status line does not start with HTTP/: {:?}",
            crate::clip_chars(line, 80)
        )));
    }
    match parts.next().and_then(|c| c.parse::<u16>().ok()) {
        Some(code) => Ok(code),
        None => Err(HttpError::Protocol(format!(
            "no status code in {:?}",
            crate::clip_chars(line, 80)
        ))),
    }
}

fn parse_framing(head: &[u8]) -> Result<Framing, HttpError> {
    let text = String::from_utf8_lossy(head);
    let mut framing = Framing::ToEof;
    // Skip the status line; only header lines are name/value pairs.
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        let value = value.trim();
        if name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked") {
            // Checked first and wins: RFC 9112 says chunked takes precedence over a
            // Content-Length, and a server sending both is usually a proxy artefact.
            return Ok(Framing::Chunked);
        }
        if name == "content-length" {
            match value.parse::<usize>() {
                Ok(n) if n <= MAX_BODY => framing = Framing::Length(n),
                Ok(n) => {
                    return Err(HttpError::Protocol(format!(
                        "Content-Length {n} exceeds the {MAX_BODY}-byte ceiling"
                    )))
                }
                Err(_) => {
                    return Err(HttpError::Protocol(format!(
                        "unparseable Content-Length {value:?}"
                    )))
                }
            }
        }
    }
    Ok(framing)
}

/// Decode a chunked body. `None` means "not complete yet", not "malformed".
///
/// Returning the same answer for incomplete and malformed is deliberate here: this
/// is called on a partial buffer while reading, and the only decision it has to
/// drive is "keep reading". Genuinely malformed input then surfaces as a timeout or
/// a connection close, both of which are reported with the byte count.
fn dechunk(body: &[u8]) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    loop {
        let line_end = find(&body[i..], b"\r\n")? + i;
        let header = String::from_utf8_lossy(&body[i..line_end]);
        // Chunk extensions (`1a;foo=bar`) are legal and ignored.
        let size_text = header.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_text, 16).ok()?;
        let data_start = line_end + 2;
        if size == 0 {
            // Terminal chunk. Any trailer section is discarded.
            return Some(out);
        }
        let data_end = data_start.checked_add(size)?;
        if body.len() < data_end + 2 {
            return None;
        }
        out.extend_from_slice(&body[data_start..data_end]);
        if out.len() > MAX_BODY {
            return None;
        }
        i = data_end + 2;
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_localhost_url_parses_into_its_parts() {
        let u = HttpUrl::parse("http://127.0.0.1:11434/v1").expect("parse");
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 11434);
        assert_eq!(u.path, "/v1");
        assert_eq!(u.authority(), "127.0.0.1:11434");
    }

    #[test]
    fn a_missing_port_defaults_to_eighty_and_a_missing_path_to_root() {
        let u = HttpUrl::parse("http://example.test").expect("parse");
        assert_eq!(u.port, 80);
        assert_eq!(u.path, "/");
    }

    #[test]
    fn a_bare_host_port_is_accepted_because_that_is_what_people_type() {
        let u = HttpUrl::parse("127.0.0.1:8080/v1").expect("parse");
        assert_eq!(u.host, "127.0.0.1");
        assert_eq!(u.port, 8080);
    }

    #[test]
    fn https_is_refused_with_a_message_that_names_the_way_out() {
        // The alternative is connecting in plaintext to a TLS port and reporting the
        // resulting binary noise as a model error, several layers away from the cause.
        match HttpUrl::parse("https://api.example.com/v1") {
            Err(HttpError::Url(why)) => {
                assert!(why.contains("--features api"), "{why}");
                assert!(why.contains("http://"), "{why}");
            }
            other => panic!("expected a Url error: {other:?}"),
        }
    }

    #[test]
    fn an_ipv6_literal_keeps_its_brackets_only_in_the_authority() {
        let u = HttpUrl::parse("http://[::1]:11434/v1/chat").expect("parse");
        assert_eq!(u.host, "::1");
        assert_eq!(u.port, 11434);
        assert_eq!(u.authority(), "[::1]:11434");
    }

    #[test]
    fn userinfo_is_refused_rather_than_silently_dropped() {
        // Dropping it would send an unauthenticated request and report a 401 as a
        // wrong key; keeping it would put a credential in the request line.
        assert!(matches!(
            HttpUrl::parse("http://user:pw@127.0.0.1:11434/v1"),
            Err(HttpError::Url(_))
        ));
    }

    #[test]
    fn a_zero_or_unparseable_port_is_refused() {
        assert!(matches!(
            HttpUrl::parse("http://127.0.0.1:0/v1"),
            Err(HttpError::Url(_))
        ));
        assert!(matches!(
            HttpUrl::parse("http://127.0.0.1:notaport/v1"),
            Err(HttpError::Url(_))
        ));
    }

    #[test]
    fn with_path_replaces_the_target_and_keeps_the_destination() {
        let base = HttpUrl::parse("http://127.0.0.1:11434/v1").expect("parse");
        let embed = base.with_path("api/embeddings");
        assert_eq!(embed.path, "/api/embeddings");
        assert_eq!(embed.authority(), base.authority());
    }

    #[test]
    fn a_status_line_yields_its_code() {
        assert_eq!(
            parse_status(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n").ok(),
            Some(200)
        );
        assert_eq!(
            parse_status(b"HTTP/1.1 404 Not Found\r\n\r\n").ok(),
            Some(404)
        );
    }

    #[test]
    fn something_that_is_not_http_is_a_protocol_error_not_a_status() {
        // What you get from pointing this at an SSH port or a TLS listener.
        assert!(matches!(
            parse_status(b"SSH-2.0-OpenSSH_9.6\r\n"),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn chunked_precedence_beats_a_content_length_sent_alongside_it() {
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked";
        assert!(matches!(parse_framing(head), Ok(Framing::Chunked)));
    }

    #[test]
    fn a_content_length_over_the_ceiling_is_refused_before_the_body_is_read() {
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}", MAX_BODY + 1);
        assert!(matches!(
            parse_framing(head.as_bytes()),
            Err(HttpError::Protocol(_))
        ));
    }

    #[test]
    fn header_names_are_matched_case_insensitively() {
        // Real servers send `content-length`, `Content-Length`, and `CONTENT-LENGTH`.
        let head = b"HTTP/1.1 200 OK\r\ncontent-length: 7";
        match parse_framing(head) {
            Ok(Framing::Length(7)) => {}
            _ => panic!("expected Length(7)"),
        }
    }

    #[test]
    fn a_complete_chunked_body_decodes_and_an_incomplete_one_asks_for_more() {
        let complete = b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        assert_eq!(text(dechunk(complete)), Some("hello world".to_string()));
        // Same body, cut mid-stream: the read loop must keep going rather than
        // treating the prefix as the whole answer.
        assert_eq!(dechunk(b"5\r\nhello\r\n6\r\n wo"), None);
        // Terminal chunk missing entirely.
        assert_eq!(dechunk(b"5\r\nhello\r\n"), None);
    }

    #[test]
    fn chunk_extensions_are_ignored_rather_than_failing_the_parse() {
        assert_eq!(
            text(dechunk(b"5;name=value\r\nhello\r\n0\r\n\r\n")),
            Some("hello".to_string())
        );
    }

    #[test]
    fn find_locates_the_header_terminator_and_tolerates_short_input() {
        assert_eq!(find(b"ab\r\n\r\ncd", b"\r\n\r\n"), Some(2));
        assert_eq!(find(b"ab", b"\r\n\r\n"), None);
        assert_eq!(find(b"", b"x"), None);
    }

    fn text(v: Option<Vec<u8>>) -> Option<String> {
        v.map(|b| String::from_utf8_lossy(&b).into_owned())
    }
}
