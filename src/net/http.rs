// ============================================================
//  net/http.rs  —  Minimal HTTP/1.1 client
// ============================================================
//
//  Enough of HTTP to fetch a page, its subresources and anything a script
//  asks for over a plain TCP socket: request line, headers, request bodies,
//  status parsing, redirects, and chunked transfer decoding. HTTPS is TLS
//  1.2/1.3 with rustls and verified certificate/host-name trust.
//
//  There is one request path. [`send`] is the whole client and speaks the
//  fetch vocabulary; [`get`] is navigation's view of the same code, mapping a
//  response back to a `Resource` and turning an error status into a
//  `LoadError` (because a page that 404s cannot be rendered, while a `fetch()`
//  that 404s is a perfectly good answer).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};

use super::fetch::{reason_phrase, FetchError, FetchRequest, FetchResponse, HeaderMap, Method};
use super::url::Url;
use super::{LoadError, Resource};

/// How many redirects to follow before giving up.
pub const DEFAULT_MAX_REDIRECTS: u8 = 5;
/// Connect/read timeout.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// Ceiling on a single response body, so a hostile server cannot exhaust memory.
pub const MAX_BODY_BYTES: usize = 32 * 1024 * 1024;
/// Ceiling on the header block, for the same reason.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;
/// Ceiling on everything one chunked response may send: head, body and framing.
const MAX_WIRE_BYTES: usize = MAX_BODY_BYTES + MAX_HEADER_BYTES * 4;

#[derive(Debug, Clone)]
pub struct HttpConfig {
    pub timeout: Duration,
    pub max_redirects: u8,
    pub user_agent: String,
    /// Additional application-trusted DER CA roots; empty means Mozilla roots only.
    /// Never supplied by a web page. Useful for private PKI and loopback tests.
    pub extra_tls_roots: Vec<Vec<u8>>,
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            max_redirects: DEFAULT_MAX_REDIRECTS,
            user_agent: format!("BrowserEngineToy/{}", env!("CARGO_PKG_VERSION")),
            extra_tls_roots: Vec::new(),
        }
    }
}

/// One parsed HTTP response, before redirects are resolved.
#[derive(Debug)]
struct RawResponse {
    status: u16,
    status_text: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

// ── The client ────────────────────────────────────────────────────────────────

/// Perform `request`, following redirects.
///
/// An error status is *not* an error: 404 and 500 come back as responses. Only
/// a failure to obtain an answer at all produces a [`FetchError`].
///
/// Redirects are deliberately conservative about browser-owned credentials.
/// The current transport still follows redirects below CookieNetwork, so it
/// cannot correctly re-select path/domain/SameSite cookies for the next hop.
/// Until redirect orchestration moves above browser policy, every redirected
/// hop drops Cookie rather than risking sending a cookie outside its scope.
pub fn send(request: &FetchRequest, config: &HttpConfig) -> Result<FetchResponse, FetchError> {
    let max_body_bytes = request
        .max_response_body_bytes
        .map_or(MAX_BODY_BYTES, |limit| limit.min(MAX_BODY_BYTES));
    let mut current = request.url.clone();
    let mut method = request.method;
    let mut body = request.body.clone();
    let mut headers = request.headers.clone();
    let mut redirected = false;

    for _ in 0..=config.max_redirects {
        let raw = exchange(
            &current,
            method,
            &headers,
            body.as_deref(),
            config,
            max_body_bytes,
        )?;

        if let Some(location) = redirect_target(&raw) {
            let next = current
                .join(&location)
                .map_err(|e| FetchError::InvalidUrl(e.to_string()))?;
            // A page may not reach through a redirect what it could not fetch
            // directly, and the refusal comes before the next request is sent.
            if let Some(initiator) = &request.initiator {
                if !initiator.can_fetch(&next) {
                    return Err(FetchError::Blocked(format!(
                        "{} may not follow a cross-origin redirect",
                        initiator.header_value()
                    )));
                }
            }

            // CookieNetwork selected Cookie for `current`, not `next`. Reusing
            // it even on a same-origin redirect can violate Path scoping, so
            // drop it on every hop until redirect policy can re-run per URL.
            headers.delete("cookie");

            // Credentials tied to one origin must never be forwarded to a new
            // origin merely because that origin appeared in Location.
            if !same_origin(&current, &next) {
                headers.delete("authorization");
                headers.delete("proxy-authorization");
            }

            if redirect_rewrites_to_get(raw.status, method) {
                method = Method::Get;
                body = None;
                remove_request_body_headers(&mut headers);
            }

            current = next;
            redirected = true;
            continue;
        }

        let body = if method.wants_body() {
            raw.body
        } else {
            Vec::new()
        };
        return Ok(FetchResponse {
            url: current,
            status: raw.status,
            status_text: raw.status_text,
            headers: raw.headers,
            body,
            redirected,
        });
    }
    Err(FetchError::TooManyRedirects(request.url.to_string()))
}

/// Perform exactly one HTTP request/response exchange.
///
/// Unlike [`send`], this does not inspect `Location` and never follows a
/// redirect. A 3xx response is returned exactly like any other response with
/// `redirected == false`, preserving its headers for a higher policy layer to
/// process. This is the transport primitive needed to move redirect
/// orchestration above HSTS/cookie policy without changing today's public
/// redirect-following API yet.
pub fn send_once(request: &FetchRequest, config: &HttpConfig) -> Result<FetchResponse, FetchError> {
    let max_body_bytes = request
        .max_response_body_bytes
        .map_or(MAX_BODY_BYTES, |limit| limit.min(MAX_BODY_BYTES));
    let raw = exchange(
        &request.url,
        request.method,
        &request.headers,
        request.body.as_deref(),
        config,
        max_body_bytes,
    )?;
    let body = if request.method.wants_body() {
        raw.body
    } else {
        Vec::new()
    };
    Ok(FetchResponse {
        url: request.url.clone(),
        status: raw.status,
        status_text: raw.status_text,
        headers: raw.headers,
        body,
        redirected: false,
    })
}

/// The `Location` of a Fetch redirect response, if this is one.
fn redirect_target(raw: &RawResponse) -> Option<String> {
    if !matches!(raw.status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    raw.headers.get("location")
}

/// Fetch redirect method normalization.
///
/// 301/302 historically rewrite POST to GET; 303 rewrites every method except
/// GET/HEAD; 307/308 preserve method and body.
fn redirect_rewrites_to_get(status: u16, method: Method) -> bool {
    matches!(status, 301 | 302) && method == Method::Post
        || status == 303 && !matches!(method, Method::Get | Method::Head)
}

fn remove_request_body_headers(headers: &mut HeaderMap) {
    for name in [
        "content-encoding",
        "content-language",
        "content-location",
        "content-type",
    ] {
        headers.delete(name);
    }
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host().eq_ignore_ascii_case(right.host())
        && left.port_or_default() == right.port_or_default()
}

/// Fetch `url` over HTTP for navigation and subresources.
pub fn get(url: &Url, config: &HttpConfig) -> Result<Resource, LoadError> {
    let response = send(&FetchRequest::get(url.clone()), config).map_err(load_error_for(url))?;

    if !(200..300).contains(&response.status) {
        return Err(LoadError::HttpStatus {
            url: response.url.to_string(),
            status: response.status,
        });
    }
    Ok(Resource {
        url: response.url,
        mime: response.headers.mime(),
        bytes: response.body,
    })
}

/// Translate a fetch-level failure into the loader's error type.
fn load_error_for(url: &Url) -> impl Fn(FetchError) -> LoadError + '_ {
    move |error| match error {
        FetchError::UnsupportedScheme(scheme) => LoadError::UnsupportedScheme(scheme),
        FetchError::InvalidUrl(text) => LoadError::InvalidUrl(text),
        FetchError::TooManyRedirects(text) => LoadError::TooManyRedirects(text),
        other => LoadError::Io {
            url: url.to_string(),
            message: other.to_string(),
        },
    }
}

/// I/O is always through one transport: plain TCP for HTTP, verified TLS
/// for HTTPS. Browser policy (redirects, cookies, CORS) stays above this layer.
trait Transport: Read + Write {}
impl<T: Read + Write> Transport for T {}

fn tls_config(config: &HttpConfig) -> Result<Arc<ClientConfig>, FetchError> {
    static DEFAULT: OnceLock<Arc<ClientConfig>> = OnceLock::new();
    if config.extra_tls_roots.is_empty() {
        return Ok(DEFAULT
            .get_or_init(|| {
                let roots =
                    RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                Arc::new(
                    ClientConfig::builder()
                        .with_root_certificates(roots)
                        .with_no_client_auth(),
                )
            })
            .clone());
    }

    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in &config.extra_tls_roots {
        roots
            .add(CertificateDer::from(der.clone()))
            .map_err(|e| FetchError::Io(format!("invalid additional TLS CA root: {e}")))?;
    }
    Ok(Arc::new(
        ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth(),
    ))
}

/// HTTP/1.1 response body framing derived once from the header block.
///
/// Close-delimited TLS requires a *clean* `close_notify`, not a raw socket EOF.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyFraming {
    NoBody,
    ContentLength(usize),
    Chunked,
    CloseDelimited,
}

struct ParsedHead {
    status: u16,
    status_text: String,
    headers: HeaderMap,
    framing: BodyFraming,
}

fn trim_http_ows(value: &str) -> &str {
    value.trim_matches(|c| c == ' ' || c == '\t')
}

fn parse_response_head(head: &[u8], method: Method) -> Result<ParsedHead, ()> {
    let text = std::str::from_utf8(head).map_err(|_| ())?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or(())?;
    let mut status_parts = status_line.split_whitespace();
    // "HTTP/1.1 404 Not Found" — version, code, then the reason phrase.
    let version = status_parts.next().ok_or(())?;
    if !version.starts_with("HTTP/") || version.len() <= 5 {
        return Err(());
    }
    let status_code = status_parts.next().ok_or(())?;
    if status_code.len() != 3 || !status_code.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    let status: u16 = status_code.parse().map_err(|_| ())?;
    let reason: String = status_parts.collect::<Vec<_>>().join(" ");
    let status_text = if reason.is_empty() {
        reason_phrase(status).to_string()
    } else {
        reason
    };

    let mut headers = HeaderMap::new();
    let mut length: Option<usize> = None;
    let mut has_transfer_encoding = false;
    let mut transfer_codings: Vec<String> = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                if name != name.trim() {
                    return Err(());
                }
                for part in value.split(',') {
                    let digits = trim_http_ows(part);
                    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(());
                    }
                    let n = digits.parse::<usize>().map_err(|_| ())?;
                    if length.is_some_and(|previous| previous != n) {
                        return Err(());
                    }
                    length = Some(n);
                }
            } else if name.trim().eq_ignore_ascii_case("transfer-encoding") {
                if name != name.trim() {
                    return Err(());
                }
                has_transfer_encoding = true;
                for part in value.split(',') {
                    let coding = trim_http_ows(part);
                    if coding.is_empty() {
                        return Err(());
                    }
                    transfer_codings.push(coding.to_ascii_lowercase());
                }
            }
            // Straight from the wire: a server's own headers are not subject to
            // the checks that protect us from a script.
            headers.append_raw(name, value);
        }
    }

    let no_body =
        method == Method::Head || matches!(status, 204 | 304) || (100..200).contains(&status);
    let framing = if has_transfer_encoding {
        // Only a single `chunked` coding is supported; reject stacked or
        // unknown transfer codings rather than guessing framing.
        if transfer_codings.len() != 1 || transfer_codings[0] != "chunked" {
            return Err(());
        }
        if no_body {
            BodyFraming::NoBody
        } else {
            BodyFraming::Chunked
        }
    } else if no_body {
        BodyFraming::NoBody
    } else if let Some(n) = length {
        BodyFraming::ContentLength(n)
    } else {
        BodyFraming::CloseDelimited
    };

    Ok(ParsedHead {
        status,
        status_text,
        headers,
        framing,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChunkError {
    Malformed,
    TooLarge,
}

#[derive(Clone, Copy, Debug)]
enum ChunkState {
    Size,
    Data(usize),
    DataEnd,
    Trailers,
    Done,
}

/// Streaming, overflow-safe `Transfer-Encoding: chunked` decoder that enforces
/// `max_body_bytes` before buffering chunk payloads.
struct ChunkDecoder {
    state: ChunkState,
    line_buf: Vec<u8>,
    trailer_bytes: usize,
    body: Vec<u8>,
    max_body_bytes: usize,
}

impl ChunkDecoder {
    fn new(max_body_bytes: usize) -> Self {
        Self {
            state: ChunkState::Size,
            line_buf: Vec::new(),
            trailer_bytes: 0,
            body: Vec::new(),
            max_body_bytes,
        }
    }

    fn parse_chunk_size(line: &[u8]) -> Result<usize, ChunkError> {
        let header = std::str::from_utf8(line).map_err(|_| ChunkError::Malformed)?;
        let size_text = trim_http_ows(header.split(';').next().unwrap_or(""));
        if size_text.is_empty() || !size_text.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ChunkError::Malformed);
        }
        usize::from_str_radix(size_text, 16).map_err(|_| ChunkError::TooLarge)
    }

    fn feed(&mut self, mut input: &[u8]) -> Result<bool, ChunkError> {
        loop {
            match self.state {
                ChunkState::Size | ChunkState::Trailers => {
                    if let Some(lf_pos) = input.iter().position(|&b| b == b'\n') {
                        let segment = &input[..lf_pos];
                        let line_len_with_crlf = self
                            .line_buf
                            .len()
                            .saturating_add(segment.len())
                            .saturating_add(1);
                        if line_len_with_crlf > MAX_HEADER_BYTES + 2 {
                            return Err(ChunkError::Malformed);
                        }
                        self.line_buf.extend_from_slice(segment);
                        input = &input[lf_pos + 1..];
                        if self.line_buf.last() != Some(&b'\r') {
                            return Err(ChunkError::Malformed);
                        }
                        let line_end = self.line_buf.len() - 1;
                        if matches!(self.state, ChunkState::Trailers) {
                            self.trailer_bytes = self
                                .trailer_bytes
                                .saturating_add(line_end.saturating_add(2));
                            if self.trailer_bytes > MAX_HEADER_BYTES {
                                return Err(ChunkError::Malformed);
                            }
                            self.line_buf.clear();
                            if line_end == 0 {
                                self.state = ChunkState::Done;
                                return Ok(true);
                            }
                        } else {
                            let size = Self::parse_chunk_size(&self.line_buf[..line_end])?;
                            self.line_buf.clear();
                            if size == 0 {
                                self.state = ChunkState::Trailers;
                            } else {
                                let Some(total) = self.body.len().checked_add(size) else {
                                    return Err(ChunkError::TooLarge);
                                };
                                if total > self.max_body_bytes {
                                    return Err(ChunkError::TooLarge);
                                }
                                self.state = ChunkState::Data(size);
                            }
                        }
                    } else {
                        let pending = self.line_buf.len().saturating_add(input.len());
                        if pending > MAX_HEADER_BYTES + 1 {
                            return Err(ChunkError::Malformed);
                        }
                        if matches!(self.state, ChunkState::Trailers)
                            && self.trailer_bytes.saturating_add(pending) > MAX_HEADER_BYTES
                        {
                            return Err(ChunkError::Malformed);
                        }
                        self.line_buf.extend_from_slice(input);
                        return Ok(false);
                    }
                }
                ChunkState::Data(remaining) => {
                    let take = input.len().min(remaining);
                    if take > 0 {
                        self.body.extend_from_slice(&input[..take]);
                        input = &input[take..];
                    }
                    let left = remaining - take;
                    if left != 0 {
                        self.state = ChunkState::Data(left);
                        return Ok(false);
                    }
                    self.state = ChunkState::DataEnd;
                }
                ChunkState::DataEnd => {
                    let need = 2 - self.line_buf.len();
                    let take = input.len().min(need);
                    self.line_buf.extend_from_slice(&input[..take]);
                    input = &input[take..];
                    if self.line_buf.len() < 2 {
                        return Ok(false);
                    }
                    if self.line_buf != b"\r\n" {
                        return Err(ChunkError::Malformed);
                    }
                    self.line_buf.clear();
                    self.state = ChunkState::Size;
                }
                ChunkState::Done => return Ok(true),
            }
        }
    }

    fn into_body(self) -> Vec<u8> {
        self.body
    }
}

/// How many bytes one chunked response may take off the connection, head
/// included (counted after TLS decryption).
///
/// `max_body_bytes` does not bound this by itself: a chunk carrying one body
/// byte may have a size line with up to `MAX_HEADER_BYTES` of extensions. Below
/// the `MAX_WIRE_BYTES` ceiling, framing may use as much as the body itself
/// (enough for a full body sent in five-byte chunks), plus a fixed allowance
/// for the head and trailers.
fn max_chunked_wire_bytes(max_body_bytes: usize) -> usize {
    max_body_bytes
        .saturating_mul(2)
        .saturating_add(MAX_HEADER_BYTES * 4)
        .min(MAX_WIRE_BYTES)
}

fn size_limit_error(url: &Url) -> FetchError {
    FetchError::Io(format!("{url}: response exceeds size limit"))
}

fn map_read_error(url: &Url, error: std::io::Error) -> FetchError {
    if matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    ) {
        FetchError::Timeout(url.to_string())
    } else {
        FetchError::Io(format!("{url}: {error}"))
    }
}

fn read_http_response(
    stream: &mut dyn Transport,
    url: &Url,
    method: Method,
    tls: bool,
    max_body_bytes: usize,
) -> Result<RawResponse, FetchError> {
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];

    // Phase 1: read headers up to CRLFCRLF.
    let split = loop {
        match stream.read(&mut buf) {
            Ok(0) => {
                return if tls {
                    Err(FetchError::Io(format!(
                        "{url}: TLS closed before a complete HTTP response"
                    )))
                } else {
                    Err(FetchError::MalformedResponse(url.to_string()))
                };
            }
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if let Some(split) = find_subslice(&raw, b"\r\n\r\n") {
                    if split > MAX_HEADER_BYTES {
                        return Err(FetchError::MalformedResponse(url.to_string()));
                    }
                    break split;
                }
                if raw.len() > MAX_HEADER_BYTES {
                    return Err(FetchError::MalformedResponse(url.to_string()));
                }
            }
            Err(e) => return Err(map_read_error(url, e)),
        }
    };

    // Phase 2: validate status line and framing once.
    let head = parse_response_head(&raw[..split], method)
        .map_err(|_| FetchError::MalformedResponse(url.to_string()))?;
    let initial_body = &raw[split + 4..];

    // Phase 3: read body strictly according to framing and `max_body_bytes`.
    let body = match head.framing {
        BodyFraming::NoBody => Vec::new(),
        BodyFraming::ContentLength(declared) => {
            if declared > max_body_bytes {
                return Err(size_limit_error(url));
            }
            let mut body = Vec::with_capacity(declared.min(64 * 1024));
            let initial_take = initial_body.len().min(declared);
            body.extend_from_slice(&initial_body[..initial_take]);
            while body.len() < declared {
                let to_read = buf.len().min(declared - body.len());
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) => {
                        if tls {
                            return Err(FetchError::Io(format!(
                                "{url}: TLS closed before a complete HTTP response"
                            )));
                        }
                        // Preserve the pre-existing plain-HTTP EOF tolerance. An
                        // insecure HTTP peer may close before sending all declared
                        // bytes; verified TLS must never accept truncation.
                        break;
                    }
                    Ok(n) => body.extend_from_slice(&buf[..n]),
                    Err(e) => return Err(map_read_error(url, e)),
                }
            }
            body
        }
        BodyFraming::Chunked => {
            let wire_limit = max_chunked_wire_bytes(max_body_bytes);
            let mut wire_bytes = raw.len();
            let mut decoder = ChunkDecoder::new(max_body_bytes);
            let mut done = decoder.feed(initial_body).map_err(|err| match err {
                ChunkError::TooLarge => size_limit_error(url),
                ChunkError::Malformed => FetchError::MalformedResponse(url.to_string()),
            })?;
            while !done {
                let to_read = buf.len().min(wire_limit.saturating_sub(wire_bytes));
                if to_read == 0 {
                    return Err(size_limit_error(url));
                }
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) => {
                        return if tls {
                            Err(FetchError::Io(format!(
                                "{url}: TLS closed before a complete HTTP response"
                            )))
                        } else {
                            Err(FetchError::MalformedResponse(url.to_string()))
                        };
                    }
                    Ok(n) => {
                        wire_bytes += n;
                        done = decoder.feed(&buf[..n]).map_err(|err| match err {
                            ChunkError::TooLarge => size_limit_error(url),
                            ChunkError::Malformed => FetchError::MalformedResponse(url.to_string()),
                        })?;
                    }
                    Err(e) => return Err(map_read_error(url, e)),
                }
            }
            decoder.into_body()
        }
        BodyFraming::CloseDelimited => {
            if initial_body.len() > max_body_bytes {
                return Err(size_limit_error(url));
            }
            let mut body = initial_body.to_vec();
            loop {
                let allowed = (max_body_bytes - body.len()).saturating_add(1);
                let to_read = buf.len().min(allowed);
                match stream.read(&mut buf[..to_read]) {
                    Ok(0) => break,
                    Ok(n) => {
                        if body.len().saturating_add(n) > max_body_bytes {
                            return Err(size_limit_error(url));
                        }
                        body.extend_from_slice(&buf[..n]);
                    }
                    // UnexpectedEof from rustls is an unclean transport close.
                    // It must never finish a close-delimited body.
                    Err(e) => return Err(map_read_error(url, e)),
                }
            }
            body
        }
    };

    Ok(RawResponse {
        status: head.status,
        status_text: head.status_text,
        headers: head.headers,
        body,
    })
}

/// One request/response exchange over a fresh connection.
fn exchange(
    url: &Url,
    method: Method,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    config: &HttpConfig,
    max_body_bytes: usize,
) -> Result<RawResponse, FetchError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(FetchError::UnsupportedScheme(url.scheme().to_string()));
    }
    // URL authority stores an IPv6 host including brackets; address resolution
    // and ServerName both require the underlying literal without brackets.
    let host = url.host().trim_start_matches('[').trim_end_matches(']');
    let port = url.port_or_default().unwrap_or(80);
    if host.is_empty() {
        return Err(FetchError::InvalidUrl(format!("{url} has no host")));
    }

    let addresses = (host, port)
        .to_socket_addrs()
        .map_err(|e| FetchError::Io(format!("{url}: {e}")))?;
    let mut last_error = None;
    let mut tcp = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, config.timeout) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(e) => last_error = Some(e),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        FetchError::Io(format!(
            "{url}: {}",
            last_error.map_or_else(|| "no address resolved".to_string(), |e| e.to_string())
        ))
    })?;
    tcp.set_read_timeout(Some(config.timeout)).ok();
    tcp.set_write_timeout(Some(config.timeout)).ok();

    let is_tls = url.scheme() == "https";
    let mut stream: Box<dyn Transport> = if is_tls {
        let server_name = ServerName::try_from(host.to_string())
            .map_err(|_| FetchError::InvalidUrl(format!("{url}: invalid TLS server name")))?;
        let connection = ClientConnection::new(tls_config(config)?, server_name)
            .map_err(|e| FetchError::Io(format!("{url}: TLS configuration: {e}")))?;
        Box::new(StreamOwned::new(connection, tcp))
    } else {
        Box::new(tcp)
    };

    let head = request_head(url, method, headers, body, config);
    stream
        .write_all(head.as_bytes())
        .map_err(|e| FetchError::Io(format!("{url}: {e}")))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .map_err(|e| FetchError::Io(format!("{url}: {e}")))?;
    }
    stream
        .flush()
        .map_err(|e| FetchError::Io(format!("{url}: {e}")))?;

    read_http_response(&mut *stream, url, method, is_tls, max_body_bytes)
}

/// Build the request line and header block.
fn request_head(
    url: &Url,
    method: Method,
    headers: &HeaderMap,
    body: Option<&[u8]>,
    config: &HttpConfig,
) -> String {
    let default_port = if url.scheme() == "https" { 443 } else { 80 };
    let host_header = match url.port_or_default() {
        Some(port) if port != default_port => format!("{}:{}", url.host(), port),
        _ => url.host().to_string(),
    };

    let mut head = format!(
        "{method} {target} HTTP/1.1\r\n\
         Host: {host_header}\r\n",
        target = url.request_target(),
    );
    // The caller's headers first, then the ones the engine insists on.
    for (name, value) in headers.iter() {
        if HeaderMap::is_forbidden(name) {
            continue;
        }
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    if !headers.has("user-agent") {
        head.push_str(&format!("User-Agent: {}\r\n", config.user_agent));
    }
    if !headers.has("accept") {
        head.push_str("Accept: */*\r\n");
    }
    head.push_str("Accept-Encoding: identity\r\n");
    if let Some(body) = body {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    head
}

#[cfg(test)]
fn parse_response(raw: &[u8]) -> Option<RawResponse> {
    parse_response_with_limit(raw, Method::Get, MAX_BODY_BYTES).ok()
}

#[cfg(test)]
fn parse_response_with_limit(
    raw: &[u8],
    method: Method,
    max_body_bytes: usize,
) -> Result<RawResponse, ()> {
    let split = find_subslice(raw, b"\r\n\r\n").ok_or(())?;
    if split > MAX_HEADER_BYTES {
        return Err(());
    }
    let head = parse_response_head(&raw[..split], method)?;
    let raw_body = &raw[split + 4..];

    let body = match head.framing {
        BodyFraming::NoBody => Vec::new(),
        BodyFraming::ContentLength(declared) => {
            if declared > max_body_bytes {
                return Err(());
            }
            raw_body[..raw_body.len().min(declared)].to_vec()
        }
        BodyFraming::Chunked => decode_chunked(raw_body, max_body_bytes).map_err(|_| ())?,
        BodyFraming::CloseDelimited => {
            if raw_body.len() > max_body_bytes {
                return Err(());
            }
            raw_body.to_vec()
        }
    };

    Ok(RawResponse {
        status: head.status,
        status_text: head.status_text,
        headers: head.headers,
        body,
    })
}

/// Decode `Transfer-Encoding: chunked` bodies using the streaming decoder.
#[cfg(test)]
fn decode_chunked(input: &[u8], max_body_bytes: usize) -> Result<Vec<u8>, ChunkError> {
    let mut decoder = ChunkDecoder::new(max_body_bytes);
    let done = decoder.feed(input)?;
    if !done {
        return Err(ChunkError::Malformed);
    }
    Ok(decoder.into_body())
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ── Unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_fragmented_chunked_message_is_scanned_incrementally() {
        let mut body = Vec::new();
        for _ in 0..131_072 {
            body.extend_from_slice(b"1\r\nx\r\n");
        }
        body.extend_from_slice(b"0\r\n\r\n");
        let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        wire.extend_from_slice(&body);
        let url = Url::parse("http://localhost/stream").unwrap();
        let response = read_http_response(
            &mut std::io::Cursor::new(wire),
            &url,
            Method::Get,
            false,
            MAX_BODY_BYTES,
        )
        .expect("many tiny chunks must be linear and valid");
        assert_eq!(response.body.len(), 131_072);
        assert!(response.body.iter().all(|byte| *byte == b'x'));
    }

    #[test]
    fn huge_chunk_size_never_overflows_or_panics() {
        let body = b"ffffffffffffffff\r\nx\r\n0\r\n\r\n";
        assert_eq!(
            decode_chunked(body, MAX_BODY_BYTES),
            Err(ChunkError::TooLarge)
        );
        let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        wire.extend_from_slice(body);
        let url = Url::parse("http://localhost/overflow").unwrap();
        // Both plaintext HTTP and TLS fail closed on overflowing chunk sizes
        // without panicking or buffering.
        assert!(matches!(
            read_http_response(
                &mut std::io::Cursor::new(wire.clone()),
                &url,
                Method::Get,
                false,
                MAX_BODY_BYTES,
            ),
            Err(FetchError::Io(_))
        ));
        assert!(matches!(
            read_http_response(
                &mut std::io::Cursor::new(wire),
                &url,
                Method::Get,
                true,
                MAX_BODY_BYTES,
            ),
            Err(FetchError::Io(_))
        ));
    }

    #[test]
    fn parses_status_headers_and_body() {
        let raw =
            b"HTTP/1.1 200 OK\r\nContent-Type: text/css; charset=utf-8\r\n\r\nbody { color: red }";
        let response = parse_response(raw).expect("parsed");
        assert_eq!(response.status, 200);
        assert_eq!(response.status_text, "OK");
        assert_eq!(
            response.headers.get("content-type").as_deref(),
            Some("text/css; charset=utf-8")
        );
        assert_eq!(response.body, b"body { color: red }");
    }

    #[test]
    fn keeps_a_multi_word_reason_phrase() {
        let raw = b"HTTP/1.1 404 Not Found\r\n\r\n";
        assert_eq!(parse_response(raw).unwrap().status_text, "Not Found");
    }

    #[test]
    fn supplies_a_reason_phrase_when_the_server_omits_one() {
        let raw = b"HTTP/1.1 204\r\n\r\n";
        let response = parse_response(raw).expect("parsed");
        assert_eq!(response.status, 204);
        assert_eq!(response.status_text, "No Content");
    }

    #[test]
    fn header_lookup_is_case_insensitive() {
        let raw = b"HTTP/1.1 404 Not Found\r\nCONTENT-TYPE: text/html\r\n\r\n";
        let response = parse_response(raw).expect("parsed");
        assert_eq!(response.status, 404);
        assert_eq!(
            response.headers.get("Content-Type").as_deref(),
            Some("text/html")
        );
    }

    #[test]
    fn repeated_headers_are_all_kept() {
        let raw = b"HTTP/1.1 200 OK\r\nX-Tag: a\r\nX-Tag: b\r\n\r\n";
        let response = parse_response(raw).expect("parsed");
        assert_eq!(response.headers.get("x-tag").as_deref(), Some("a, b"));
    }

    #[test]
    fn decodes_chunked_bodies() {
        let raw = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let response = parse_response(raw).expect("parsed");
        assert_eq!(response.body, b"hello world");
    }

    #[test]
    fn malformed_responses_are_rejected() {
        assert!(parse_response(b"not http at all").is_none());
    }

    #[test]
    fn a_request_head_carries_the_method_host_and_body_length() {
        let url = Url::parse("http://example.com:8080/api?x=1").unwrap();
        let mut headers = HeaderMap::new();
        headers.set("content-type", "application/json").unwrap();
        let head = request_head(
            &url,
            Method::Post,
            &headers,
            Some(b"{}"),
            &HttpConfig::default(),
        );

        assert!(head.starts_with("POST /api?x=1 HTTP/1.1\r\n"), "{head}");
        assert!(head.contains("Host: example.com:8080\r\n"), "{head}");
        assert!(
            head.contains("content-type: application/json\r\n"),
            "{head}"
        );
        assert!(head.contains("Content-Length: 2\r\n"), "{head}");
        assert!(head.ends_with("\r\n\r\n"));
    }

    #[test]
    fn a_script_cannot_forge_the_headers_the_engine_owns() {
        let url = Url::parse("http://example.com/").unwrap();
        let mut headers = HeaderMap::new();
        headers.insert_raw("host", "evil.example");
        headers.insert_raw("content-length", "999");
        let head = request_head(&url, Method::Get, &headers, None, &HttpConfig::default());

        assert!(head.contains("Host: example.com\r\n"));
        assert!(!head.contains("evil.example"), "{head}");
        assert!(!head.contains("999"), "{head}");
    }

    #[test]
    fn a_caller_supplied_user_agent_replaces_the_default() {
        let url = Url::parse("http://example.com/").unwrap();
        let mut headers = HeaderMap::new();
        headers.set("user-agent", "Custom/1.0").unwrap();
        let head = request_head(&url, Method::Get, &headers, None, &HttpConfig::default());

        assert!(head.contains("user-agent: Custom/1.0\r\n"), "{head}");
        assert!(!head.contains("BrowserEngineToy"), "{head}");
    }

    #[test]
    fn only_fetch_redirect_statuses_follow_location() {
        for status in [301, 302, 303, 307, 308] {
            let mut headers = HeaderMap::new();
            headers.insert_raw("location", "/next");
            let raw = RawResponse {
                status,
                status_text: String::new(),
                headers,
                body: Vec::new(),
            };
            assert_eq!(redirect_target(&raw).as_deref(), Some("/next"));
        }
        for status in [300, 304, 305, 306, 399] {
            let mut headers = HeaderMap::new();
            headers.insert_raw("location", "/next");
            let raw = RawResponse {
                status,
                status_text: String::new(),
                headers,
                body: Vec::new(),
            };
            assert!(redirect_target(&raw).is_none(), "status {status}");
        }
    }

    #[test]
    fn redirect_method_rewrite_matches_fetch_rules() {
        assert!(redirect_rewrites_to_get(301, Method::Post));
        assert!(redirect_rewrites_to_get(302, Method::Post));
        assert!(!redirect_rewrites_to_get(301, Method::Put));
        assert!(!redirect_rewrites_to_get(302, Method::Patch));
        assert!(redirect_rewrites_to_get(303, Method::Post));
        assert!(redirect_rewrites_to_get(303, Method::Put));
        assert!(!redirect_rewrites_to_get(303, Method::Get));
        assert!(!redirect_rewrites_to_get(303, Method::Head));
        assert!(!redirect_rewrites_to_get(307, Method::Post));
        assert!(!redirect_rewrites_to_get(308, Method::Post));
    }

    /// Test transport that tracks how many bytes were read from the wire and
    /// ignores writes.
    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        bytes_read: usize,
        max_chunk: usize,
    }

    impl CountingReader {
        fn new(data: Vec<u8>) -> Self {
            Self {
                data,
                pos: 0,
                bytes_read: 0,
                max_chunk: usize::MAX,
            }
        }

        fn with_max_chunk(mut self, max_chunk: usize) -> Self {
            self.max_chunk = max_chunk;
            self
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let remaining = self.data.len().saturating_sub(self.pos);
            let n = remaining.min(buf.len()).min(self.max_chunk);
            if n == 0 {
                return Ok(0);
            }
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    impl Write for CountingReader {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn make_chunked_wire(payload: &[u8], chunk_size: usize) -> Vec<u8> {
        let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        for chunk in payload.chunks(chunk_size.max(1)) {
            wire.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
            wire.extend_from_slice(chunk);
            wire.extend_from_slice(b"\r\n");
        }
        wire.extend_from_slice(b"0\r\n\r\n");
        wire
    }

    #[test]
    fn content_length_truncates_exact_repro_8134_trailing_bytes() {
        let mut wire = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec();
        wire.extend(std::iter::repeat_n(b'X', 8_134));
        let url = Url::parse("http://localhost/cl").unwrap();
        let mut reader = CountingReader::new(wire);
        let response =
            read_http_response(&mut reader, &url, Method::Get, false, MAX_BODY_BYTES).unwrap();
        assert_eq!(response.body, b"0123456789");
        assert!(
            reader.bytes_read <= 8_192,
            "must stop reading promptly at Content-Length, read {} bytes",
            reader.bytes_read
        );
    }

    #[test]
    fn content_length_rejects_malformed_negative_plus_overflow_and_conflicting_duplicates() {
        let url = Url::parse("http://localhost/bad-cl").unwrap();
        let bad_cases = [
            "HTTP/1.1 200 OK\r\nContent-Length: -1\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +10\r\n\r\n0123456789",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999999999999\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 1 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \x0b10\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n0123456789",
            "HTTP/1.1 200 OK\r\nContent-Length: 10, 20\r\n\r\n0123456789",
            "HTTP/1.1 200 OK\r\nContent-Length : 10\r\n\r\n0123456789",
            "HTTP/1.1 200 OK\r\n Content-Length: 10\r\n\r\n0123456789",
        ];
        for raw in bad_cases {
            assert!(parse_response(raw.as_bytes()).is_none(), "case: {raw:?}");
            let mut reader = CountingReader::new(raw.as_bytes().to_vec());
            assert!(
                matches!(
                    read_http_response(&mut reader, &url, Method::Get, false, MAX_BODY_BYTES),
                    Err(FetchError::MalformedResponse(_))
                ),
                "case: {raw:?}"
            );
        }

        // Identical duplicate Content-Length headers are valid per RFC 9112 §6.3.
        let dup =
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 10\r\n\r\n0123456789EXTRA";
        let response = parse_response(dup).expect("identical duplicate CL is accepted");
        assert_eq!(response.body, b"0123456789");
        let dup_csv = b"HTTP/1.1 200 OK\r\nContent-Length: 10, 10\r\n\r\n0123456789EXTRA";
        let response = parse_response(dup_csv).expect("identical comma CL is accepted");
        assert_eq!(response.body, b"0123456789");
    }

    #[test]
    fn transfer_encoding_chunked_overrides_valid_content_length_and_rejects_bad_te() {
        let url = Url::parse("http://localhost/te").unwrap();
        // Transfer-Encoding: chunked overrides a valid Content-Length.
        let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        let mut reader = CountingReader::new(raw.to_vec());
        let response =
            read_http_response(&mut reader, &url, Method::Get, false, MAX_BODY_BYTES).unwrap();
        assert_eq!(response.body, b"hello world");

        // Invalid or conflicting Content-Length still fails closed even with TE: chunked.
        let bad_cases = [
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: -1\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\nContent-Length: 5\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\n\r\nabc",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, chunked\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: notchunked\r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: \r\n\r\n0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding : chunked\r\n\r\n0\r\n\r\n",
        ];
        for case in bad_cases {
            let mut reader = CountingReader::new(case.as_bytes().to_vec());
            assert!(
                matches!(
                    read_http_response(&mut reader, &url, Method::Get, false, MAX_BODY_BYTES),
                    Err(FetchError::MalformedResponse(_))
                ),
                "case: {case:?}"
            );
        }
    }

    #[test]
    fn no_body_responses_discard_trailing_bytes_and_allow_large_head_content_length() {
        let cap = 2 * 1024 * 1024;
        let url = Url::parse("http://localhost/nobody").unwrap();

        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 10000000\r\n\r\nEXTRA";
        let mut reader = CountingReader::new(head.to_vec());
        let response = read_http_response(&mut reader, &url, Method::Head, false, cap).unwrap();
        assert!(response.body.is_empty());

        for status in [204u16, 304u16] {
            let raw = format!("HTTP/1.1 {status} OK\r\nContent-Length: 10\r\n\r\n0123456789EXTRA");
            let mut reader = CountingReader::new(raw.into_bytes());
            let response = read_http_response(&mut reader, &url, Method::Get, false, cap).unwrap();
            assert!(response.body.is_empty(), "status {status}");
        }
    }

    #[test]
    fn streaming_body_cap_aborts_early_without_buffering_32mib() {
        let cap = 2 * 1024 * 1024;
        let over = 3 * 1024 * 1024;
        let url = Url::parse("http://localhost/big").unwrap();

        // 1. Honest Content-Length: 3 MiB rejects before reading body.
        let mut honest = format!("HTTP/1.1 200 OK\r\nContent-Length: {over}\r\n\r\n").into_bytes();
        honest.resize(honest.len() + over, b'A');
        let mut reader = CountingReader::new(honest);
        assert!(matches!(
            read_http_response(&mut reader, &url, Method::Get, false, cap),
            Err(FetchError::Io(_))
        ));
        assert!(reader.bytes_read <= 8_192, "read {}", reader.bytes_read);

        // 2. Lying Content-Length: 10 with 3 MiB payload returns exact 10 bytes promptly.
        let mut lying = b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n0123456789".to_vec();
        lying.resize(lying.len() + over, b'B');
        let mut reader = CountingReader::new(lying);
        let response = read_http_response(&mut reader, &url, Method::Get, false, cap).unwrap();
        assert_eq!(response.body, b"0123456789");
        assert!(reader.bytes_read <= 8_192, "read {}", reader.bytes_read);

        // 3. Single oversized chunk rejects immediately after chunk header.
        let single_chunk = make_chunked_wire(&vec![b'C'; over], over);
        let mut reader = CountingReader::new(single_chunk);
        assert!(matches!(
            read_http_response(&mut reader, &url, Method::Get, false, cap),
            Err(FetchError::Io(_))
        ));
        assert!(reader.bytes_read <= 8_192, "read {}", reader.bytes_read);

        // 4. Multi-chunk 3 MiB (16 KiB chunks) aborts as soon as decoded total exceeds cap.
        let multi_chunk = make_chunked_wire(&vec![b'D'; over], 16 * 1024);
        let mut reader = CountingReader::new(multi_chunk);
        assert!(matches!(
            read_http_response(&mut reader, &url, Method::Get, false, cap),
            Err(FetchError::Io(_))
        ));
        assert!(
            reader.bytes_read <= cap + 32 * 1024,
            "read {}",
            reader.bytes_read
        );

        // 5. Close-delimited 3 MiB aborts as soon as received bytes exceed cap.
        let mut eof_wire = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        eof_wire.resize(eof_wire.len() + over, b'E');
        let mut reader = CountingReader::new(eof_wire);
        assert!(matches!(
            read_http_response(&mut reader, &url, Method::Get, false, cap),
            Err(FetchError::Io(_))
        ));
        assert!(
            reader.bytes_read <= cap + 8_192,
            "read {}",
            reader.bytes_read
        );

        // 6. Exact 2 MiB succeeds for Content-Length, Chunked, and CloseDelimited.
        let exact_payload = vec![b'Z'; cap];
        let mut cl_exact = format!("HTTP/1.1 200 OK\r\nContent-Length: {cap}\r\n\r\n").into_bytes();
        cl_exact.extend_from_slice(&exact_payload);
        let mut reader = CountingReader::new(cl_exact);
        assert_eq!(
            read_http_response(&mut reader, &url, Method::Get, false, cap)
                .unwrap()
                .body
                .len(),
            cap
        );

        let chunked_exact = make_chunked_wire(&exact_payload, 16 * 1024);
        let mut reader = CountingReader::new(chunked_exact);
        assert_eq!(
            read_http_response(&mut reader, &url, Method::Get, false, cap)
                .unwrap()
                .body
                .len(),
            cap
        );

        let mut eof_exact = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
        eof_exact.extend_from_slice(&exact_payload);
        let mut reader = CountingReader::new(eof_exact);
        assert_eq!(
            read_http_response(&mut reader, &url, Method::Get, false, cap)
                .unwrap()
                .body
                .len(),
            cap
        );
    }

    #[test]
    fn chunked_decoder_handles_one_byte_fragmented_crlf_and_trailers() {
        let wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                     5;ext=1\r\nhello\r\n\
                     6\r\n world\r\n\
                     0;last=yes\r\n\
                     X-Trailer: ignored\r\n\
                     \r\n\
                     TRAILING_GARBAGE"
            .to_vec();
        let url = Url::parse("http://localhost/frag").unwrap();
        let mut reader = CountingReader::new(wire).with_max_chunk(1);
        let response =
            read_http_response(&mut reader, &url, Method::Get, false, MAX_BODY_BYTES).unwrap();
        assert_eq!(response.body, b"hello world");
    }

    /// Chunked response made of one-byte chunks with long extensions. It sends
    /// `offered` bytes and then ends validly, generating data as it is read and
    /// counting every byte taken.
    struct ChunkExtensionFlood {
        pending: Vec<u8>,
        pos: usize,
        unit: Vec<u8>,
        offered: usize,
        terminated: bool,
        bytes_read: usize,
    }

    impl ChunkExtensionFlood {
        fn new(extension_len: usize, offered: usize) -> Self {
            let chunk = format!("1;{}\r\nX\r\n", "e".repeat(extension_len));
            Self {
                pending: b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec(),
                pos: 0,
                unit: chunk
                    .repeat((64 * 1024usize).div_ceil(chunk.len()))
                    .into_bytes(),
                offered,
                terminated: false,
                bytes_read: 0,
            }
        }
    }

    impl Read for ChunkExtensionFlood {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.pos == self.pending.len() && !self.terminated {
                self.pos = 0;
                if self.bytes_read < self.offered {
                    self.pending.clone_from(&self.unit);
                } else {
                    self.pending = b"0\r\n\r\n".to_vec();
                    self.terminated = true;
                }
            }
            let n = buf.len().min(self.pending.len() - self.pos);
            buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
            self.pos += n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    impl Write for ChunkExtensionFlood {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// One-byte chunks with long extensions barely touch the body cap, so the
    /// bytes read from the connection need their own limit.
    #[test]
    fn chunk_extension_flood_is_cut_off_by_a_wire_byte_limit() {
        let url = Url::parse("http://localhost/flood").unwrap();
        let fetch_cap = 2 * 1024 * 1024;
        for (cap, wire_limit) in [
            (fetch_cap, 2 * fetch_cap + 4 * MAX_HEADER_BYTES),
            (MAX_BODY_BYTES, MAX_BODY_BYTES + 4 * MAX_HEADER_BYTES),
        ] {
            for extension_len in [100, 65_000] {
                let mut flood = ChunkExtensionFlood::new(extension_len, 64 * 1024 * 1024);
                let result = read_http_response(&mut flood, &url, Method::Get, false, cap)
                    .map(|response| response.body.len())
                    .map_err(|error| error.to_string());
                assert!(
                    matches!(&result, Err(message) if message.contains("exceeds size limit")),
                    "cap {cap}, {extension_len}-byte extensions: got {result:?} after reading {} wire bytes",
                    flood.bytes_read
                );
                assert!(
                    flood.bytes_read <= wire_limit,
                    "cap {cap}, {extension_len}-byte extensions: read {} wire bytes, limit {wire_limit}",
                    flood.bytes_read
                );
            }
        }
    }

    #[test]
    fn chunked_wire_byte_limit_is_exact_and_allows_full_bodies_in_small_chunks() {
        let url = Url::parse("http://localhost/framing").unwrap();

        // A body that fills its cap still fits with ordinary framing.
        let fetch_cap = 2 * 1024 * 1024;
        for (cap, chunk_size) in [(fetch_cap, 5), (MAX_BODY_BYTES, 16 * 1024)] {
            let mut reader = CountingReader::new(make_chunked_wire(&vec![b'F'; cap], chunk_size));
            let response = read_http_response(&mut reader, &url, Method::Get, false, cap)
                .unwrap_or_else(|e| panic!("{cap} bytes in {chunk_size}-byte chunks: {e}"));
            assert_eq!(response.body.len(), cap);
        }

        // A message of exactly the limit is accepted; one more byte is refused
        // without being read.
        let cap = 1024;
        let wire_limit = 2 * cap + 4 * MAX_HEADER_BYTES;
        let message_of = |total: usize| {
            let mut wire = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
            for _ in 0..4 {
                wire.extend_from_slice(format!("1;{}\r\nX\r\n", "e".repeat(60_000)).as_bytes());
            }
            let padding = total - wire.len() - b"0;\r\n\r\n".len();
            wire.extend_from_slice(format!("0;{}\r\n\r\n", "e".repeat(padding)).as_bytes());
            assert_eq!(wire.len(), total);
            CountingReader::new(wire)
        };
        let mut reader = message_of(wire_limit);
        let response = read_http_response(&mut reader, &url, Method::Get, false, cap).unwrap();
        assert_eq!(response.body, b"XXXX");

        let mut reader = message_of(wire_limit + 1);
        assert!(matches!(
            read_http_response(&mut reader, &url, Method::Get, false, cap),
            Err(FetchError::Io(_))
        ));
        assert_eq!(reader.bytes_read, wire_limit);
    }
}
