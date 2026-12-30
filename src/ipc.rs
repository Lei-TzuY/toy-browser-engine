//! Strict versioned binary IPC protocol between the trusted Browser (Broker)
//! process and confined Renderer worker processes.
//!
//! Security invariants enforced at deserialization time:
//! - Explicit magic (`TBIP`) and protocol version check (currently `11`).
//! - Separate control-frame (`4 MiB`) and framebuffer (`16 MiB`) size caps
//!   validated *before* buffer allocation.
//! - `checked_mul` verification of viewport dimensions against `rgba_pixels.len()`.
//! - Strict message-type allowlists rejecting Broker-only or reserved/privileged
//!   opcodes (`>= 0xFF00`) with [`IpcError::UnauthorizedMessage`].
//! - Trailing-byte and UTF-8 validation on every decoded payload.
//! - Wall-clock timeout enforcement via [`TimedFrameReader`] and
//!   [`TimedFrameWriter`] so a hung or malicious worker cannot deadlock the
//!   Broker.

use std::fmt;
use std::io::{self, BufWriter, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::forms::SubmissionMethod;

/// Magic header identifying every Toy Browser IPC frame.
pub const IPC_MAGIC: [u8; 4] = *b"TBIP";
/// Current wire format version.
pub const IPC_PROTOCOL_VERSION: u16 = 11;
/// Frame header length: `magic(4) + version(2) + msg_type(2) + payload_len(4)`.
pub const IPC_HEADER_BYTES: usize = 12;

/// Maximum payload bytes allowed for control messages (`4 MiB`).
pub const MAX_IPC_CONTROL_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum raw RGBA framebuffer bytes (`2048 * 2048 * 4 = 16 MiB`).
pub const MAX_IPC_FRAMEBUFFER_BYTES: usize = 16 * 1024 * 1024;
/// Maximum permitted viewport edge in CSS/device pixels.
pub const MAX_VIEWPORT_DIM: usize = 2048;
/// Maximum URL string length sent over IPC.
pub const MAX_IPC_URL_BYTES: usize = 4096;
/// Maximum HTML or CSS payload length in `RenderDocument`.
pub const MAX_IPC_HTML_BYTES: usize = 2 * 1024 * 1024;
/// Maximum subresource body size relayed across IPC.
pub const MAX_IPC_SUBRESOURCE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_IPC_INPUT_TEXT_BYTES: usize = 64 * 1024;
pub const MAX_IPC_KEY_VALUE_BYTES: usize = 64;
/// Maximum form controls serialized in one Renderer submission.
pub const MAX_IPC_FORM_ENTRIES: usize = 256;
/// Maximum UTF-8 bytes in one form field name or value.
pub const MAX_IPC_FORM_FIELD_BYTES: usize = 16 * 1024;
/// Maximum combined form field bytes carried by IPC.
pub const MAX_IPC_FORM_DATA_BYTES: usize = 256 * 1024;
/// Maximum UTF-8 bytes copied through the Broker/Renderer clipboard bridge.
pub const MAX_IPC_CLIPBOARD_TEXT_BYTES: usize = 256 * 1024;
/// Maximum extra headers per subresource request.
pub const MAX_IPC_HEADER_COUNT: usize = 32;
/// Maximum request body bytes a Renderer may hand to the Broker for one `fetch()`.
pub const MAX_IPC_FETCH_REQUEST_BODY_BYTES: usize = 1024 * 1024;
/// Maximum response body bytes the Broker will return for one `fetch()`.
pub const MAX_IPC_FETCH_RESPONSE_BODY_BYTES: usize = MAX_IPC_SUBRESOURCE_BYTES;
/// Maximum response header fields carried back to the Renderer for one `fetch()`.
pub const MAX_IPC_FETCH_RESPONSE_HEADER_COUNT: usize = 128;
/// Maximum bytes in one fetch header field name.
pub const MAX_IPC_FETCH_HEADER_NAME_BYTES: usize = 256;
/// Maximum bytes in one fetch header field value.
pub const MAX_IPC_FETCH_HEADER_VALUE_BYTES: usize = 8 * 1024;
/// Maximum bytes in a `fetch()` rejection message.
pub const MAX_IPC_FETCH_ERROR_BYTES: usize = 4096;
/// Maximum bytes in a response status text.
pub const MAX_IPC_FETCH_STATUS_TEXT_BYTES: usize = 1024;
/// Maximum bytes in a request method token.
pub const MAX_IPC_FETCH_METHOD_BYTES: usize = 16;
/// Maximum bytes in Referrer-Policy or SRI integrity request metadata.
pub const MAX_IPC_FETCH_METADATA_BYTES: usize = 1024;
/// Maximum UTF-8 bytes in one Web Storage key sent over IPC.
pub const MAX_IPC_STORAGE_KEY_BYTES: usize = 64 * 1024;
/// Maximum UTF-8 bytes in one Web Storage value sent over IPC.
pub const MAX_IPC_STORAGE_VALUE_BYTES: usize = 1024 * 1024;
/// Maximum total size allowed on wire for `MSG_RENDER_RESULT` (pixels + metadata).
pub const MAX_RENDER_RESULT_WIRE_BYTES: usize = MAX_IPC_FRAMEBUFFER_BYTES + 65_536;
/// Maximum Broker scheduling delay accepted from an untrusted Renderer.
pub const MAX_RENDERER_WAKEUP_MS: u32 = 60_000;
/// Default Broker wall-clock timeout waiting for a single worker response.
pub const DEFAULT_IPC_TIMEOUT: Duration = Duration::from_secs(5);

// ── Wire message opcodes ────────────────────────────────────────────────────

pub const MSG_PING: u16 = 0x0001;
pub const MSG_RENDER_DOCUMENT: u16 = 0x0002;
pub const MSG_SUBRESOURCE_RESPONSE: u16 = 0x0003;
pub const MSG_SUBRESOURCE_DENIED: u16 = 0x0004;
pub const MSG_SHUTDOWN: u16 = 0x0005;
pub const MSG_DISPATCH_INPUT: u16 = 0x0006;
pub const MSG_CLIPBOARD_RESPONSE: u16 = 0x0007;
pub const MSG_FETCH_RESPONSE: u16 = 0x0008;
pub const MSG_FETCH_ERROR: u16 = 0x0009;
pub const MSG_STORAGE_RESPONSE: u16 = 0x000A;

pub const MSG_PONG: u16 = 0x0011;
pub const MSG_REQUEST_SUBRESOURCE: u16 = 0x0012;
pub const MSG_RENDER_RESULT: u16 = 0x0013;
pub const MSG_ERROR: u16 = 0x0014;
pub const MSG_SHUTDOWN_ACK: u16 = 0x0015;
pub const MSG_NAVIGATION_REQUEST: u16 = 0x0016;
pub const MSG_FORM_SUBMISSION: u16 = 0x0017;
pub const MSG_CLIPBOARD_REQUEST: u16 = 0x0018;
pub const MSG_FETCH_REQUEST: u16 = 0x0019;
pub const MSG_FETCH_ABORT: u16 = 0x001A;
pub const MSG_STORAGE_REQUEST: u16 = 0x001B;

/// First reserved over-privileged opcode (always rejected by Broker).
pub const MSG_PRIVILEGED_MIN: u16 = 0xFF00;

/// Structured error returned when framing, decoding, or timing fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcError {
    InvalidMagic([u8; 4]),
    UnsupportedVersion(u16),
    FrameTooLarge {
        msg_type: u16,
        len: usize,
        max: usize,
    },
    UnknownMessageType(u16),
    UnauthorizedMessage(u16),
    TruncatedFrame(String),
    TrailingBytes(usize),
    InvalidUtf8,
    InvalidDimensions {
        width: u32,
        height: u32,
    },
    PixelDimensionMismatch {
        expected: usize,
        actual: usize,
    },
    StringTooLong {
        len: usize,
        max: usize,
    },
    TooManyHeaders(usize),
    TooManyFormEntries(usize),
    FormDataTooLarge(usize),
    InvalidSubmissionMethod(u8),
    InvalidClipboardMessage(String),
    InvalidInputEvent(String),
    InvalidWakeupHint(u32),
    InvalidFetchMessage(String),
    InvalidStorageMessage(String),
    TimedOut(Duration),
    BrokenPipe(String),
}

impl fmt::Display for IpcError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            IpcError::InvalidMagic(m) => write!(f, "invalid IPC magic: {m:02x?}"),
            IpcError::UnsupportedVersion(v) => write!(f, "unsupported IPC version: {v}"),
            IpcError::FrameTooLarge { msg_type, len, max } => write!(
                f,
                "IPC frame 0x{msg_type:04x} length {len} exceeds maximum {max}"
            ),
            IpcError::UnknownMessageType(t) => write!(f, "unknown IPC message type 0x{t:04x}"),
            IpcError::UnauthorizedMessage(t) => {
                write!(f, "unauthorized IPC message opcode 0x{t:04x}")
            }
            IpcError::TruncatedFrame(msg) => write!(f, "truncated IPC frame: {msg}"),
            IpcError::TrailingBytes(n) => write!(f, "trailing {n} unexpected byte(s) in IPC frame"),
            IpcError::InvalidUtf8 => write!(f, "non-UTF8 string in IPC payload"),
            IpcError::InvalidDimensions { width, height } => {
                write!(f, "invalid render dimensions {width}x{height}")
            }
            IpcError::PixelDimensionMismatch { expected, actual } => write!(
                f,
                "pixel buffer byte mismatch: expected {expected}, got {actual}"
            ),
            IpcError::StringTooLong { len, max } => {
                write!(f, "IPC field length {len} exceeds maximum {max}")
            }
            IpcError::TooManyHeaders(n) => write!(f, "too many IPC headers: {n}"),
            IpcError::TooManyFormEntries(n) => write!(f, "too many IPC form entries: {n}"),
            IpcError::FormDataTooLarge(n) => write!(
                f,
                "IPC form data size {n} exceeds maximum {MAX_IPC_FORM_DATA_BYTES}"
            ),
            IpcError::InvalidSubmissionMethod(tag) => {
                write!(f, "invalid IPC form method tag: {tag}")
            }
            IpcError::InvalidClipboardMessage(message) => {
                write!(f, "invalid IPC clipboard message: {message}")
            }
            IpcError::InvalidInputEvent(message) => {
                write!(f, "invalid Renderer input event: {message}")
            }
            IpcError::InvalidWakeupHint(ms) => write!(
                f,
                "Renderer wakeup hint {ms} ms exceeds maximum {MAX_RENDERER_WAKEUP_MS} ms"
            ),
            IpcError::InvalidFetchMessage(message) => {
                write!(f, "invalid IPC fetch message: {message}")
            }
            IpcError::InvalidStorageMessage(message) => {
                write!(f, "invalid IPC storage message: {message}")
            }
            IpcError::TimedOut(d) => {
                write!(f, "IPC operation timed out after {} ms", d.as_millis())
            }
            IpcError::BrokenPipe(msg) => write!(f, "IPC pipe broken: {msg}"),
        }
    }
}

impl std::error::Error for IpcError {}

impl From<IpcError> for io::Error {
    fn from(err: IpcError) -> Self {
        let kind = match err {
            IpcError::TimedOut(_) => io::ErrorKind::TimedOut,
            IpcError::BrokenPipe(_) => io::ErrorKind::BrokenPipe,
            _ => io::ErrorKind::InvalidData,
        };
        io::Error::new(kind, err.to_string())
    }
}

/// Messages sent from the trusted Broker to a confined Renderer worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererInputEvent {
    KeyDown {
        key: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    KeyUp {
        key: String,
        shift: bool,
        ctrl: bool,
        alt: bool,
    },
    ImePreedit {
        text: String,
        cursor: u32,
    },
    ImeCommit {
        text: String,
    },
    FocusAt {
        x: i32,
        y: i32,
    },
    ClickAt {
        x: i32,
        y: i32,
        shift: bool,
    },
    /// Pointer movement in page coordinates. buttons uses DOM's bit mask:
    /// left=1, right=2, middle=4.
    PointerMove {
        x: i32,
        y: i32,
        buttons: u8,
    },
    /// A trusted pointer press. Button values: left=0, middle=1, right=2.
    PointerDown {
        x: i32,
        y: i32,
        button: u8,
        shift: bool,
    },
    /// A trusted pointer release. Click activation is decided from the
    /// original down target and the current up target inside the Worker.
    PointerUp {
        x: i32,
        y: i32,
        button: u8,
        shift: bool,
    },
    /// The pointer left the page viewport.
    PointerLeave,
    Scroll {
        delta_y: i32,
    },
    /// Advance the confined document event loop without a user gesture.
    Tick,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClipboardOperation {
    Copy,
    Cut,
    Paste,
}

/// Fetch request mode carried by a Renderer `fetch()` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcFetchMode {
    Cors,
    SameOrigin,
    NoCors,
}

/// Fetch credentials mode carried by a Renderer `fetch()` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcFetchCredentials {
    SameOrigin,
    Omit,
    Include,
}

/// Fetch redirect mode carried by a Renderer `fetch()` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcFetchRedirect {
    Follow,
    Error,
    Manual,
}

/// Script-visible response type of a Broker-filtered `fetch()` response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcFetchResponseType {
    Basic,
    Cors,
    Opaque,
    OpaqueRedirect,
}

impl IpcFetchResponseType {
    pub const fn is_opaque(self) -> bool {
        matches!(
            self,
            IpcFetchResponseType::Opaque | IpcFetchResponseType::OpaqueRedirect
        )
    }
}

/// One Renderer `fetch()` request. The Renderer describes *what* script asked
/// for; every policy decision (origin, CORS, credentials, cookies, HSTS,
/// redirects, CORP/COEP, Integrity-Policy, SRI) is re-derived by the Broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcFetchRequest {
    pub tab_id: u64,
    /// Renderer document epoch: the number of `RenderDocument` messages this
    /// Worker process has accepted. The Broker tracks the same count.
    pub document_epoch: u64,
    /// Renderer-allocated, strictly increasing per document epoch; never 0.
    pub fetch_id: u64,
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub mode: IpcFetchMode,
    pub credentials: IpcFetchCredentials,
    pub redirect: IpcFetchRedirect,
    /// `about:client`, the empty string (no referrer) or an absolute URL.
    pub referrer: String,
    /// Empty string means inherit the committed document policy.
    pub referrer_policy: String,
    pub integrity: String,
}

/// A Broker-filtered `fetch()` response. Opaque responses never carry a URL,
/// status, header or body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcFetchResponse {
    pub tab_id: u64,
    pub document_epoch: u64,
    pub fetch_id: u64,
    pub url: String,
    pub status: u16,
    pub status_text: String,
    pub response_type: IpcFetchResponseType,
    pub redirected: bool,
    pub headers: Vec<(String, String)>,
    pub body: Option<Vec<u8>>,
    pub width: u32,
    pub height: u32,
    pub return_pixels: bool,
}

/// Storage partition selector sent by the Renderer. The Renderer never
/// chooses an origin or URL; the Broker derives the partition solely from the
/// tab's committed document security context.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcStorageArea {
    Local,
    Session,
}

/// One Web Storage operation requested by script inside a confined Renderer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcStorageOp {
    CheckAccess,
    GetItem { key: String },
    SetItem { key: String, value: String },
    RemoveItem { key: String },
    Clear,
    Key { index: u32 },
    Length,
}

/// One Renderer-to-Broker Web Storage request. Intentionally carries no origin,
/// URL, or partition key so a compromised Worker cannot spoof its partition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcStorageRequest {
    pub tab_id: u64,
    pub document_epoch: u64,
    /// Renderer-allocated, strictly increasing per document epoch; never 0.
    pub request_id: u64,
    pub area: IpcStorageArea,
    pub op: IpcStorageOp,
}

/// Closed status enum returned by the Broker for a storage operation so no
/// internal paths, other origins, or Broker error strings cross IPC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcStorageStatus {
    Ok,
    SecurityError,
    QuotaExceeded,
}

/// Return payload of a Broker-mediated Web Storage operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IpcStorageValue {
    None,
    String(String),
    Missing,
    Length(u32),
}

/// Broker response to a single [`IpcStorageRequest`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IpcStorageResponse {
    pub tab_id: u64,
    pub document_epoch: u64,
    pub request_id: u64,
    pub status: IpcStorageStatus,
    pub value: IpcStorageValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrokerToRenderer {
    Ping {
        nonce: u64,
    },
    RenderDocument {
        tab_id: u64,
        url: String,
        html: String,
        css: String,
        width: u32,
        height: u32,
        return_pixels: bool,
    },
    DispatchInput {
        tab_id: u64,
        event: RendererInputEvent,
        width: u32,
        height: u32,
        return_pixels: bool,
        /// One-dispatch CSPRNG capability for privileged actions and clipboard; absent otherwise.
        gesture_token: Option<u128>,
    },
    ClipboardResponse {
        tab_id: u64,
        operation: ClipboardOperation,
        gesture_token: u128,
        accepted: bool,
        text: Option<String>,
    },
    SubresourceResponse {
        request_id: u64,
        status: u16,
        mime: String,
        body: Vec<u8>,
    },
    SubresourceDenied {
        request_id: u64,
        reason: String,
    },
    /// Settle one Renderer `fetch()` with a Broker-filtered response. The
    /// Worker replies with a `RenderResult`, like an event-loop Tick.
    FetchResponse(Box<IpcFetchResponse>),
    /// Reject one Renderer `fetch()`. The Worker replies with a `RenderResult`.
    FetchError {
        tab_id: u64,
        document_epoch: u64,
        fetch_id: u64,
        message: String,
        width: u32,
        height: u32,
        return_pixels: bool,
    },
    /// Synchronous answer to one Renderer [`RendererToBroker::StorageRequest`].
    StorageResponse(Box<IpcStorageResponse>),
    Shutdown,
}

/// Messages sent from a confined Renderer worker to the trusted Broker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RendererToBroker {
    Pong {
        nonce: u64,
        pid: u32,
        confinement_json: String,
    },
    RequestSubresource {
        tab_id: u64,
        request_id: u64,
        url: String,
        destination: String,
        mode: String,
        integrity: Option<String>,
        extra_headers: Vec<(String, String)>,
    },
    NavigationRequest {
        tab_id: u64,
        /// Must echo the unpredictable capability supplied with this input dispatch.
        gesture_token: u128,
        url: String,
        referrerpolicy: Option<String>,
        rel: Option<String>,
    },
    FormSubmission {
        tab_id: u64,
        /// Must echo the unpredictable capability supplied with this input dispatch.
        gesture_token: u128,
        method: SubmissionMethod,
        url: String,
        entries: Vec<(String, String)>,
    },
    ClipboardRequest {
        tab_id: u64,
        operation: ClipboardOperation,
        /// Must echo the unpredictable token carried by this input dispatch.
        gesture_token: u128,
        text: Option<String>,
    },
    RenderResult {
        tab_id: u64,
        width: u32,
        height: u32,
        non_white_pixels: u32,
        next_wakeup_ms: Option<u32>,
        sha256_hex: String,
        rgba_pixels: Vec<u8>,
    },
    /// Asynchronous `fetch()` request; the Broker never answers it inline.
    FetchRequest(Box<IpcFetchRequest>),
    /// Script no longer wants the answer to an earlier `FetchRequest`.
    FetchAbort {
        tab_id: u64,
        document_epoch: u64,
        fetch_id: u64,
    },
    /// Synchronous Broker-mediated Web Storage operation (`localStorage` /
    /// `sessionStorage`).
    StorageRequest(Box<IpcStorageRequest>),
    Error {
        code: u16,
        message: String,
    },
    ShutdownAck,
}

/// Raw validated frame header + payload bytes prior to role-specific decode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFrame {
    pub msg_type: u16,
    pub payload: Vec<u8>,
}

/// Compute `width * height * 4` safely, enforcing viewport bounds (`1..=2048`).
pub fn checked_rgba_len(width: u32, height: u32) -> Result<usize, IpcError> {
    let w = width as usize;
    let h = height as usize;
    if w == 0 || h == 0 || w > MAX_VIEWPORT_DIM || h > MAX_VIEWPORT_DIM {
        return Err(IpcError::InvalidDimensions { width, height });
    }
    let bytes = w
        .checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or(IpcError::InvalidDimensions { width, height })?;
    if bytes > MAX_IPC_FRAMEBUFFER_BYTES {
        return Err(IpcError::InvalidDimensions { width, height });
    }
    Ok(bytes)
}

fn max_wire_len_for_type(msg_type: u16) -> usize {
    if msg_type == MSG_RENDER_RESULT {
        MAX_RENDER_RESULT_WIRE_BYTES
    } else {
        MAX_IPC_CONTROL_FRAME_BYTES
    }
}

/// Encode raw frame header + payload directly to `writer` and flush.
pub fn write_raw_frame<W: Write>(
    writer: &mut W,
    msg_type: u16,
    payload: &[u8],
) -> Result<(), IpcError> {
    let max = max_wire_len_for_type(msg_type);
    if payload.len() > max {
        return Err(IpcError::FrameTooLarge {
            msg_type,
            len: payload.len(),
            max,
        });
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| IpcError::FrameTooLarge {
        msg_type,
        len: payload.len(),
        max,
    })?;
    let mut header = [0u8; IPC_HEADER_BYTES];
    header[0..4].copy_from_slice(&IPC_MAGIC);
    header[4..6].copy_from_slice(&IPC_PROTOCOL_VERSION.to_le_bytes());
    header[6..8].copy_from_slice(&msg_type.to_le_bytes());
    header[8..12].copy_from_slice(&len_u32.to_le_bytes());
    writer
        .write_all(&header)
        .map_err(|e| IpcError::BrokenPipe(e.to_string()))?;
    writer
        .write_all(payload)
        .map_err(|e| IpcError::BrokenPipe(e.to_string()))?;
    writer
        .flush()
        .map_err(|e| IpcError::BrokenPipe(e.to_string()))
}

/// Read one raw frame from `reader`, validating header limits BEFORE allocating.
pub fn read_raw_frame<R: Read>(reader: &mut R) -> Result<RawFrame, IpcError> {
    let mut header = [0u8; IPC_HEADER_BYTES];
    reader
        .read_exact(&mut header)
        .map_err(|e| IpcError::BrokenPipe(e.to_string()))?;

    let magic: [u8; 4] = header[0..4].try_into().unwrap();
    if magic != IPC_MAGIC {
        return Err(IpcError::InvalidMagic(magic));
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if version != IPC_PROTOCOL_VERSION {
        return Err(IpcError::UnsupportedVersion(version));
    }
    let msg_type = u16::from_le_bytes([header[6], header[7]]);
    if msg_type >= MSG_PRIVILEGED_MIN {
        return Err(IpcError::UnauthorizedMessage(msg_type));
    }
    let payload_len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    let max = max_wire_len_for_type(msg_type);
    if payload_len > max {
        return Err(IpcError::FrameTooLarge {
            msg_type,
            len: payload_len,
            max,
        });
    }
    let mut payload = vec![0u8; payload_len];
    reader
        .read_exact(&mut payload)
        .map_err(|e| IpcError::TruncatedFrame(e.to_string()))?;
    Ok(RawFrame { msg_type, payload })
}

// ── Binary cursor helpers ───────────────────────────────────────────────────

struct ReaderCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ReaderCursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], IpcError> {
        if self.remaining() < n {
            return Err(IpcError::TruncatedFrame(format!(
                "needed {n} bytes, only {} remaining",
                self.remaining()
            )));
        }
        let slice = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, IpcError> {
        Ok(self.take(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, IpcError> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, IpcError> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_i32(&mut self) -> Result<i32, IpcError> {
        let s = self.take(4)?;
        Ok(i32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, IpcError> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes([
            s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
        ]))
    }

    fn read_u128(&mut self) -> Result<u128, IpcError> {
        let s = self.take(16)?;
        let mut bytes = [0u8; 16];
        bytes.copy_from_slice(s);
        Ok(u128::from_le_bytes(bytes))
    }

    fn read_bytes(&mut self, max: usize) -> Result<Vec<u8>, IpcError> {
        let len = self.read_u32()? as usize;
        if len > max {
            return Err(IpcError::StringTooLong { len, max });
        }
        Ok(self.take(len)?.to_vec())
    }

    fn read_str(&mut self, max: usize) -> Result<String, IpcError> {
        let raw = self.read_bytes(max)?;
        String::from_utf8(raw).map_err(|_| IpcError::InvalidUtf8)
    }

    fn ensure_exhausted(&self) -> Result<(), IpcError> {
        if self.remaining() != 0 {
            Err(IpcError::TrailingBytes(self.remaining()))
        } else {
            Ok(())
        }
    }
}

fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn write_str(out: &mut Vec<u8>, s: &str) {
    write_bytes(out, s.as_bytes());
}

fn encode_renderer_input_event(
    out: &mut Vec<u8>,
    event: &RendererInputEvent,
) -> Result<(), IpcError> {
    match event {
        RendererInputEvent::KeyDown {
            key,
            shift,
            ctrl,
            alt,
        }
        | RendererInputEvent::KeyUp {
            key,
            shift,
            ctrl,
            alt,
        } => {
            if key.is_empty() || key.len() > MAX_IPC_KEY_VALUE_BYTES {
                return Err(IpcError::StringTooLong {
                    len: key.len(),
                    max: MAX_IPC_KEY_VALUE_BYTES,
                });
            }
            out.push(if matches!(event, RendererInputEvent::KeyDown { .. }) {
                1
            } else {
                2
            });
            write_str(out, key);
            out.push(u8::from(*shift));
            out.push(u8::from(*ctrl));
            out.push(u8::from(*alt));
        }
        RendererInputEvent::ImePreedit { text, cursor } => {
            if text.len() > MAX_IPC_INPUT_TEXT_BYTES {
                return Err(IpcError::StringTooLong {
                    len: text.len(),
                    max: MAX_IPC_INPUT_TEXT_BYTES,
                });
            }
            out.push(3);
            write_str(out, text);
            out.extend_from_slice(&cursor.to_le_bytes());
        }
        RendererInputEvent::ImeCommit { text } => {
            if text.len() > MAX_IPC_INPUT_TEXT_BYTES {
                return Err(IpcError::StringTooLong {
                    len: text.len(),
                    max: MAX_IPC_INPUT_TEXT_BYTES,
                });
            }
            out.push(4);
            write_str(out, text);
        }
        RendererInputEvent::FocusAt { x, y } => {
            out.push(5);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
        }
        RendererInputEvent::Scroll { delta_y } => {
            out.push(6);
            out.extend_from_slice(&delta_y.to_le_bytes());
        }
        RendererInputEvent::ClickAt { x, y, shift } => {
            out.push(7);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.push(u8::from(*shift));
        }
        RendererInputEvent::PointerMove { x, y, buttons } => {
            if buttons & !0b111 != 0 {
                return Err(IpcError::InvalidInputEvent(
                    "pointer buttons contains unsupported bits".into(),
                ));
            }
            out.push(8);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.push(*buttons);
        }
        RendererInputEvent::PointerDown {
            x,
            y,
            button,
            shift,
        } => {
            if *button > 2 {
                return Err(IpcError::InvalidInputEvent(
                    "pointer button must be left, middle, or right".into(),
                ));
            }
            out.push(9);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.push(*button);
            out.push(u8::from(*shift));
        }
        RendererInputEvent::PointerUp {
            x,
            y,
            button,
            shift,
        } => {
            if *button > 2 {
                return Err(IpcError::InvalidInputEvent(
                    "pointer button must be left, middle, or right".into(),
                ));
            }
            out.push(10);
            out.extend_from_slice(&x.to_le_bytes());
            out.extend_from_slice(&y.to_le_bytes());
            out.push(*button);
            out.push(u8::from(*shift));
        }
        RendererInputEvent::PointerLeave => out.push(11),
        RendererInputEvent::Tick => out.push(12),
    }
    Ok(())
}

fn decode_renderer_input_event(cur: &mut ReaderCursor<'_>) -> Result<RendererInputEvent, IpcError> {
    let read_bool = |cur: &mut ReaderCursor<'_>| -> Result<bool, IpcError> {
        match cur.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(IpcError::InvalidInputEvent(
                "boolean flag must be 0 or 1".into(),
            )),
        }
    };
    match cur.read_u8()? {
        tag @ (1 | 2) => {
            let key = cur.read_str(MAX_IPC_KEY_VALUE_BYTES)?;
            if key.is_empty() {
                return Err(IpcError::InvalidInputEvent("key value is empty".into()));
            }
            let shift = read_bool(cur)?;
            let ctrl = read_bool(cur)?;
            let alt = read_bool(cur)?;
            if tag == 1 {
                Ok(RendererInputEvent::KeyDown {
                    key,
                    shift,
                    ctrl,
                    alt,
                })
            } else {
                Ok(RendererInputEvent::KeyUp {
                    key,
                    shift,
                    ctrl,
                    alt,
                })
            }
        }
        3 => {
            let text = cur.read_str(MAX_IPC_INPUT_TEXT_BYTES)?;
            let cursor = cur.read_u32()?;
            Ok(RendererInputEvent::ImePreedit { text, cursor })
        }
        4 => {
            let text = cur.read_str(MAX_IPC_INPUT_TEXT_BYTES)?;
            Ok(RendererInputEvent::ImeCommit { text })
        }
        5 => Ok(RendererInputEvent::FocusAt {
            x: cur.read_i32()?,
            y: cur.read_i32()?,
        }),
        6 => Ok(RendererInputEvent::Scroll {
            delta_y: cur.read_i32()?,
        }),
        7 => Ok(RendererInputEvent::ClickAt {
            x: cur.read_i32()?,
            y: cur.read_i32()?,
            shift: read_bool(cur)?,
        }),
        8 => {
            let x = cur.read_i32()?;
            let y = cur.read_i32()?;
            let buttons = cur.read_u8()?;
            if buttons & !0b111 != 0 {
                return Err(IpcError::InvalidInputEvent(
                    "pointer buttons contains unsupported bits".into(),
                ));
            }
            Ok(RendererInputEvent::PointerMove { x, y, buttons })
        }
        tag @ (9 | 10) => {
            let x = cur.read_i32()?;
            let y = cur.read_i32()?;
            let button = cur.read_u8()?;
            if button > 2 {
                return Err(IpcError::InvalidInputEvent(
                    "pointer button must be left, middle, or right".into(),
                ));
            }
            let shift = read_bool(cur)?;
            if tag == 9 {
                Ok(RendererInputEvent::PointerDown {
                    x,
                    y,
                    button,
                    shift,
                })
            } else {
                Ok(RendererInputEvent::PointerUp {
                    x,
                    y,
                    button,
                    shift,
                })
            }
        }
        11 => Ok(RendererInputEvent::PointerLeave),
        12 => Ok(RendererInputEvent::Tick),
        tag => Err(IpcError::InvalidInputEvent(format!(
            "unknown event tag {tag}"
        ))),
    }
}

// ── Fetch payload helpers ───────────────────────────────────────────────────

fn fetch_error(message: impl Into<String>) -> IpcError {
    IpcError::InvalidFetchMessage(message.into())
}

fn read_flag(cur: &mut ReaderCursor<'_>, what: &str) -> Result<bool, IpcError> {
    match cur.read_u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(fetch_error(format!("{what} flag must be 0 or 1"))),
    }
}

fn fetch_mode_tag(mode: IpcFetchMode) -> u8 {
    match mode {
        IpcFetchMode::Cors => 0,
        IpcFetchMode::SameOrigin => 1,
        IpcFetchMode::NoCors => 2,
    }
}

fn fetch_mode_from_tag(tag: u8) -> Result<IpcFetchMode, IpcError> {
    match tag {
        0 => Ok(IpcFetchMode::Cors),
        1 => Ok(IpcFetchMode::SameOrigin),
        2 => Ok(IpcFetchMode::NoCors),
        _ => Err(fetch_error(format!("unknown request mode tag {tag}"))),
    }
}

fn fetch_credentials_tag(credentials: IpcFetchCredentials) -> u8 {
    match credentials {
        IpcFetchCredentials::SameOrigin => 0,
        IpcFetchCredentials::Omit => 1,
        IpcFetchCredentials::Include => 2,
    }
}

fn fetch_credentials_from_tag(tag: u8) -> Result<IpcFetchCredentials, IpcError> {
    match tag {
        0 => Ok(IpcFetchCredentials::SameOrigin),
        1 => Ok(IpcFetchCredentials::Omit),
        2 => Ok(IpcFetchCredentials::Include),
        _ => Err(fetch_error(format!("unknown credentials mode tag {tag}"))),
    }
}

fn fetch_redirect_tag(redirect: IpcFetchRedirect) -> u8 {
    match redirect {
        IpcFetchRedirect::Follow => 0,
        IpcFetchRedirect::Error => 1,
        IpcFetchRedirect::Manual => 2,
    }
}

fn fetch_redirect_from_tag(tag: u8) -> Result<IpcFetchRedirect, IpcError> {
    match tag {
        0 => Ok(IpcFetchRedirect::Follow),
        1 => Ok(IpcFetchRedirect::Error),
        2 => Ok(IpcFetchRedirect::Manual),
        _ => Err(fetch_error(format!("unknown redirect mode tag {tag}"))),
    }
}

fn fetch_response_type_tag(response_type: IpcFetchResponseType) -> u8 {
    match response_type {
        IpcFetchResponseType::Basic => 0,
        IpcFetchResponseType::Cors => 1,
        IpcFetchResponseType::Opaque => 2,
        IpcFetchResponseType::OpaqueRedirect => 3,
    }
}

fn fetch_response_type_from_tag(tag: u8) -> Result<IpcFetchResponseType, IpcError> {
    match tag {
        0 => Ok(IpcFetchResponseType::Basic),
        1 => Ok(IpcFetchResponseType::Cors),
        2 => Ok(IpcFetchResponseType::Opaque),
        3 => Ok(IpcFetchResponseType::OpaqueRedirect),
        _ => Err(fetch_error(format!("unknown response type tag {tag}"))),
    }
}

fn storage_error(message: impl Into<String>) -> IpcError {
    IpcError::InvalidStorageMessage(message.into())
}

fn storage_area_tag(area: IpcStorageArea) -> u8 {
    match area {
        IpcStorageArea::Local => 0,
        IpcStorageArea::Session => 1,
    }
}

fn storage_area_from_tag(tag: u8) -> Result<IpcStorageArea, IpcError> {
    match tag {
        0 => Ok(IpcStorageArea::Local),
        1 => Ok(IpcStorageArea::Session),
        _ => Err(storage_error(format!("unknown storage area tag {tag}"))),
    }
}

fn storage_status_tag(status: IpcStorageStatus) -> u8 {
    match status {
        IpcStorageStatus::Ok => 0,
        IpcStorageStatus::SecurityError => 1,
        IpcStorageStatus::QuotaExceeded => 2,
    }
}

fn storage_status_from_tag(tag: u8) -> Result<IpcStorageStatus, IpcError> {
    match tag {
        0 => Ok(IpcStorageStatus::Ok),
        1 => Ok(IpcStorageStatus::SecurityError),
        2 => Ok(IpcStorageStatus::QuotaExceeded),
        _ => Err(storage_error(format!("unknown storage status tag {tag}"))),
    }
}

/// Wire hygiene checks for a Renderer storage request.
pub fn validate_storage_request(request: &IpcStorageRequest) -> Result<(), IpcError> {
    if request.request_id == 0 {
        return Err(storage_error("storage request id 0 is reserved"));
    }
    match &request.op {
        IpcStorageOp::CheckAccess | IpcStorageOp::Clear | IpcStorageOp::Length => {}
        IpcStorageOp::GetItem { key } | IpcStorageOp::RemoveItem { key } => {
            check_len(key.len(), MAX_IPC_STORAGE_KEY_BYTES)?;
        }
        IpcStorageOp::SetItem { key, value } => {
            check_len(key.len(), MAX_IPC_STORAGE_KEY_BYTES)?;
            check_len(value.len(), MAX_IPC_STORAGE_VALUE_BYTES)?;
        }
        IpcStorageOp::Key { .. } => {}
    }
    Ok(())
}

/// Wire hygiene checks for a Broker storage response.
pub fn validate_storage_response(response: &IpcStorageResponse) -> Result<(), IpcError> {
    if response.request_id == 0 {
        return Err(storage_error("storage request id 0 is reserved"));
    }
    if response.status != IpcStorageStatus::Ok && !matches!(response.value, IpcStorageValue::None) {
        return Err(storage_error(
            "non-Ok storage response must carry IpcStorageValue::None",
        ));
    }
    if let IpcStorageValue::String(value) = &response.value {
        check_len(value.len(), MAX_IPC_STORAGE_VALUE_BYTES)?;
    }
    Ok(())
}

fn check_len(len: usize, max: usize) -> Result<(), IpcError> {
    if len > max {
        Err(IpcError::StringTooLong { len, max })
    } else {
        Ok(())
    }
}

fn validate_fetch_headers(headers: &[(String, String)], max_count: usize) -> Result<(), IpcError> {
    if headers.len() > max_count {
        return Err(IpcError::TooManyHeaders(headers.len()));
    }
    for (name, value) in headers {
        check_len(name.len(), MAX_IPC_FETCH_HEADER_NAME_BYTES)?;
        check_len(value.len(), MAX_IPC_FETCH_HEADER_VALUE_BYTES)?;
        if name.is_empty() {
            return Err(fetch_error("empty header name"));
        }
    }
    Ok(())
}

fn write_fetch_headers(out: &mut Vec<u8>, headers: &[(String, String)]) {
    out.extend_from_slice(&(headers.len() as u16).to_le_bytes());
    for (name, value) in headers {
        write_str(out, name);
        write_str(out, value);
    }
}

fn read_fetch_headers(
    cur: &mut ReaderCursor<'_>,
    max_count: usize,
) -> Result<Vec<(String, String)>, IpcError> {
    let count = cur.read_u16()? as usize;
    if count > max_count {
        return Err(IpcError::TooManyHeaders(count));
    }
    let mut headers = Vec::with_capacity(count);
    for _ in 0..count {
        let name = cur.read_str(MAX_IPC_FETCH_HEADER_NAME_BYTES)?;
        let value = cur.read_str(MAX_IPC_FETCH_HEADER_VALUE_BYTES)?;
        headers.push((name, value));
    }
    validate_fetch_headers(&headers, max_count)?;
    Ok(headers)
}

fn write_optional_bytes(out: &mut Vec<u8>, bytes: &Option<Vec<u8>>) {
    match bytes {
        Some(bytes) => {
            out.push(1);
            write_bytes(out, bytes);
        }
        None => out.push(0),
    }
}

fn read_optional_bytes(
    cur: &mut ReaderCursor<'_>,
    max: usize,
) -> Result<Option<Vec<u8>>, IpcError> {
    match cur.read_u8()? {
        0 => Ok(None),
        1 => Ok(Some(cur.read_bytes(max)?)),
        tag => Err(fetch_error(format!("invalid body option tag {tag}"))),
    }
}

/// Shape checks shared by the encoder and the Broker-side decoder. They are
/// wire hygiene only; the Broker still applies every Fetch policy afterwards.
pub fn validate_fetch_request(request: &IpcFetchRequest) -> Result<(), IpcError> {
    if request.fetch_id == 0 {
        return Err(fetch_error("fetch id 0 is reserved"));
    }
    check_len(request.method.len(), MAX_IPC_FETCH_METHOD_BYTES)?;
    if request.method.is_empty() || !request.method.bytes().all(|b| b.is_ascii_alphabetic()) {
        return Err(fetch_error("method must be a non-empty ASCII token"));
    }
    check_len(request.url.len(), MAX_IPC_URL_BYTES)?;
    if request.url.is_empty() {
        return Err(fetch_error("empty request URL"));
    }
    validate_fetch_headers(&request.headers, MAX_IPC_HEADER_COUNT)?;
    if let Some(body) = &request.body {
        check_len(body.len(), MAX_IPC_FETCH_REQUEST_BODY_BYTES)?;
    }
    check_len(request.referrer.len(), MAX_IPC_URL_BYTES)?;
    check_len(request.referrer_policy.len(), MAX_IPC_FETCH_METADATA_BYTES)?;
    check_len(request.integrity.len(), MAX_IPC_FETCH_METADATA_BYTES)?;
    Ok(())
}

/// Shape checks for a Broker-filtered response. An opaque filtered response
/// must not carry any internal response state across the process boundary.
pub fn validate_fetch_response(response: &IpcFetchResponse) -> Result<(), IpcError> {
    if response.fetch_id == 0 {
        return Err(fetch_error("fetch id 0 is reserved"));
    }
    let _ = checked_rgba_len(response.width, response.height)?;
    check_len(response.url.len(), MAX_IPC_URL_BYTES)?;
    check_len(response.status_text.len(), MAX_IPC_FETCH_STATUS_TEXT_BYTES)?;
    validate_fetch_headers(&response.headers, MAX_IPC_FETCH_RESPONSE_HEADER_COUNT)?;
    if let Some(body) = &response.body {
        check_len(body.len(), MAX_IPC_FETCH_RESPONSE_BODY_BYTES)?;
    }
    if response.response_type.is_opaque() {
        if response.status != 0
            || !response.url.is_empty()
            || !response.status_text.is_empty()
            || response.redirected
            || !response.headers.is_empty()
            || response.body.is_some()
        {
            return Err(fetch_error(
                "opaque responses must not expose internal state",
            ));
        }
    } else if !(100..=599).contains(&response.status) || response.url.is_empty() {
        return Err(fetch_error(
            "non-opaque response needs a URL and HTTP status",
        ));
    }
    Ok(())
}

// ── Serialization & Deserialization ─────────────────────────────────────────

pub fn send_broker_message<W: Write>(
    writer: &mut W,
    msg: &BrokerToRenderer,
) -> Result<(), IpcError> {
    let (msg_type, payload) = encode_broker_message(msg)?;
    write_raw_frame(writer, msg_type, &payload)
}

pub fn send_renderer_message<W: Write>(
    writer: &mut W,
    msg: &RendererToBroker,
) -> Result<(), IpcError> {
    let (msg_type, payload) = encode_renderer_message(msg)?;
    write_raw_frame(writer, msg_type, &payload)
}

pub fn encode_broker_message(msg: &BrokerToRenderer) -> Result<(u16, Vec<u8>), IpcError> {
    let mut out = Vec::new();
    match msg {
        BrokerToRenderer::Ping { nonce } => {
            out.extend_from_slice(&nonce.to_le_bytes());
            Ok((MSG_PING, out))
        }
        BrokerToRenderer::RenderDocument {
            tab_id,
            url,
            html,
            css,
            width,
            height,
            return_pixels,
        } => {
            let _ = checked_rgba_len(*width, *height)?;
            if url.len() > MAX_IPC_URL_BYTES {
                return Err(IpcError::StringTooLong {
                    len: url.len(),
                    max: MAX_IPC_URL_BYTES,
                });
            }
            if html.len() > MAX_IPC_HTML_BYTES {
                return Err(IpcError::StringTooLong {
                    len: html.len(),
                    max: MAX_IPC_HTML_BYTES,
                });
            }
            if css.len() > MAX_IPC_HTML_BYTES {
                return Err(IpcError::StringTooLong {
                    len: css.len(),
                    max: MAX_IPC_HTML_BYTES,
                });
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            write_str(&mut out, url);
            write_str(&mut out, html);
            write_str(&mut out, css);
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&height.to_le_bytes());
            out.push(u8::from(*return_pixels));
            Ok((MSG_RENDER_DOCUMENT, out))
        }
        BrokerToRenderer::DispatchInput {
            tab_id,
            event,
            width,
            height,
            return_pixels,
            gesture_token,
        } => {
            if matches!(event, RendererInputEvent::Tick) && gesture_token.is_some() {
                return Err(IpcError::InvalidInputEvent(
                    "event-loop Tick cannot carry a user-gesture token".into(),
                ));
            }
            let _ = checked_rgba_len(*width, *height)?;
            out.extend_from_slice(&tab_id.to_le_bytes());
            encode_renderer_input_event(&mut out, event)?;
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&height.to_le_bytes());
            out.push(u8::from(*return_pixels));
            match gesture_token {
                Some(token) => {
                    out.push(1);
                    out.extend_from_slice(&token.to_le_bytes());
                }
                None => out.push(0),
            }
            Ok((MSG_DISPATCH_INPUT, out))
        }
        BrokerToRenderer::ClipboardResponse {
            tab_id,
            operation,
            gesture_token,
            accepted,
            text,
        } => {
            let valid_shape = match operation {
                ClipboardOperation::Copy | ClipboardOperation::Cut => text.is_none(),
                ClipboardOperation::Paste => *accepted == text.is_some(),
            };
            if !valid_shape {
                return Err(IpcError::InvalidClipboardMessage(
                    "response fields do not match operation".into(),
                ));
            }
            if let Some(value) = text {
                if value.len() > MAX_IPC_CLIPBOARD_TEXT_BYTES {
                    return Err(IpcError::StringTooLong {
                        len: value.len(),
                        max: MAX_IPC_CLIPBOARD_TEXT_BYTES,
                    });
                }
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&gesture_token.to_le_bytes());
            out.push(match operation {
                ClipboardOperation::Copy => 0,
                ClipboardOperation::Cut => 1,
                ClipboardOperation::Paste => 2,
            });
            out.push(u8::from(*accepted));
            match text {
                Some(value) => {
                    out.push(1);
                    write_str(&mut out, value);
                }
                None => out.push(0),
            }
            Ok((MSG_CLIPBOARD_RESPONSE, out))
        }
        BrokerToRenderer::SubresourceResponse {
            request_id,
            status,
            mime,
            body,
        } => {
            if mime.len() > 256 {
                return Err(IpcError::StringTooLong {
                    len: mime.len(),
                    max: 256,
                });
            }
            if body.len() > MAX_IPC_SUBRESOURCE_BYTES {
                return Err(IpcError::StringTooLong {
                    len: body.len(),
                    max: MAX_IPC_SUBRESOURCE_BYTES,
                });
            }
            out.extend_from_slice(&request_id.to_le_bytes());
            out.extend_from_slice(&status.to_le_bytes());
            write_str(&mut out, mime);
            write_bytes(&mut out, body);
            Ok((MSG_SUBRESOURCE_RESPONSE, out))
        }
        BrokerToRenderer::SubresourceDenied { request_id, reason } => {
            if reason.len() > 4096 {
                return Err(IpcError::StringTooLong {
                    len: reason.len(),
                    max: 4096,
                });
            }
            out.extend_from_slice(&request_id.to_le_bytes());
            write_str(&mut out, reason);
            Ok((MSG_SUBRESOURCE_DENIED, out))
        }
        BrokerToRenderer::FetchResponse(response) => {
            validate_fetch_response(response)?;
            out.extend_from_slice(&response.tab_id.to_le_bytes());
            out.extend_from_slice(&response.document_epoch.to_le_bytes());
            out.extend_from_slice(&response.fetch_id.to_le_bytes());
            write_str(&mut out, &response.url);
            out.extend_from_slice(&response.status.to_le_bytes());
            write_str(&mut out, &response.status_text);
            out.push(fetch_response_type_tag(response.response_type));
            out.push(u8::from(response.redirected));
            write_fetch_headers(&mut out, &response.headers);
            write_optional_bytes(&mut out, &response.body);
            out.extend_from_slice(&response.width.to_le_bytes());
            out.extend_from_slice(&response.height.to_le_bytes());
            out.push(u8::from(response.return_pixels));
            Ok((MSG_FETCH_RESPONSE, out))
        }
        BrokerToRenderer::FetchError {
            tab_id,
            document_epoch,
            fetch_id,
            message,
            width,
            height,
            return_pixels,
        } => {
            if *fetch_id == 0 {
                return Err(fetch_error("fetch id 0 is reserved"));
            }
            check_len(message.len(), MAX_IPC_FETCH_ERROR_BYTES)?;
            let _ = checked_rgba_len(*width, *height)?;
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&document_epoch.to_le_bytes());
            out.extend_from_slice(&fetch_id.to_le_bytes());
            write_str(&mut out, message);
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&height.to_le_bytes());
            out.push(u8::from(*return_pixels));
            Ok((MSG_FETCH_ERROR, out))
        }
        BrokerToRenderer::StorageResponse(response) => {
            validate_storage_response(response)?;
            out.extend_from_slice(&response.tab_id.to_le_bytes());
            out.extend_from_slice(&response.document_epoch.to_le_bytes());
            out.extend_from_slice(&response.request_id.to_le_bytes());
            out.push(storage_status_tag(response.status));
            match &response.value {
                IpcStorageValue::None => out.push(0),
                IpcStorageValue::String(s) => {
                    out.push(1);
                    write_str(&mut out, s);
                }
                IpcStorageValue::Missing => out.push(2),
                IpcStorageValue::Length(len) => {
                    out.push(3);
                    out.extend_from_slice(&len.to_le_bytes());
                }
            }
            Ok((MSG_STORAGE_RESPONSE, out))
        }
        BrokerToRenderer::Shutdown => Ok((MSG_SHUTDOWN, out)),
    }
}

pub fn decode_broker_message(frame: &RawFrame) -> Result<BrokerToRenderer, IpcError> {
    let mut cur = ReaderCursor::new(&frame.payload);
    let msg = match frame.msg_type {
        MSG_PING => {
            let nonce = cur.read_u64()?;
            BrokerToRenderer::Ping { nonce }
        }
        MSG_RENDER_DOCUMENT => {
            let tab_id = cur.read_u64()?;
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let html = cur.read_str(MAX_IPC_HTML_BYTES)?;
            let css = cur.read_str(MAX_IPC_HTML_BYTES)?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let _ = checked_rgba_len(width, height)?;
            let return_pixels = match cur.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(IpcError::TruncatedFrame("invalid boolean flag".into())),
            };
            BrokerToRenderer::RenderDocument {
                tab_id,
                url,
                html,
                css,
                width,
                height,
                return_pixels,
            }
        }
        MSG_DISPATCH_INPUT => {
            let tab_id = cur.read_u64()?;
            let event = decode_renderer_input_event(&mut cur)?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let _ = checked_rgba_len(width, height)?;
            let return_pixels = match cur.read_u8()? {
                0 => false,
                1 => true,
                _ => return Err(IpcError::TruncatedFrame("invalid boolean flag".into())),
            };
            let gesture_token = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_u128()?),
                _ => {
                    return Err(IpcError::InvalidClipboardMessage(
                        "invalid gesture token option tag".into(),
                    ))
                }
            };
            if matches!(event, RendererInputEvent::Tick) && gesture_token.is_some() {
                return Err(IpcError::InvalidInputEvent(
                    "event-loop Tick cannot carry a user-gesture token".into(),
                ));
            }
            BrokerToRenderer::DispatchInput {
                tab_id,
                event,
                width,
                height,
                return_pixels,
                gesture_token,
            }
        }
        MSG_CLIPBOARD_RESPONSE => {
            let tab_id = cur.read_u64()?;
            let gesture_token = cur.read_u128()?;
            let operation = match cur.read_u8()? {
                0 => ClipboardOperation::Copy,
                1 => ClipboardOperation::Cut,
                2 => ClipboardOperation::Paste,
                tag => {
                    return Err(IpcError::InvalidClipboardMessage(format!(
                        "unknown operation tag {tag}"
                    )))
                }
            };
            let accepted = match cur.read_u8()? {
                0 => false,
                1 => true,
                _ => {
                    return Err(IpcError::InvalidClipboardMessage(
                        "invalid accepted flag".into(),
                    ))
                }
            };
            let text = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_str(MAX_IPC_CLIPBOARD_TEXT_BYTES)?),
                _ => {
                    return Err(IpcError::InvalidClipboardMessage(
                        "invalid text option tag".into(),
                    ))
                }
            };
            let valid_shape = match operation {
                ClipboardOperation::Copy | ClipboardOperation::Cut => text.is_none(),
                ClipboardOperation::Paste => accepted == text.is_some(),
            };
            if !valid_shape {
                return Err(IpcError::InvalidClipboardMessage(
                    "response fields do not match operation".into(),
                ));
            }
            BrokerToRenderer::ClipboardResponse {
                tab_id,
                operation,
                gesture_token,
                accepted,
                text,
            }
        }
        MSG_SUBRESOURCE_RESPONSE => {
            let request_id = cur.read_u64()?;
            let status = cur.read_u16()?;
            let mime = cur.read_str(256)?;
            let body = cur.read_bytes(MAX_IPC_SUBRESOURCE_BYTES)?;
            BrokerToRenderer::SubresourceResponse {
                request_id,
                status,
                mime,
                body,
            }
        }
        MSG_SUBRESOURCE_DENIED => {
            let request_id = cur.read_u64()?;
            let reason = cur.read_str(4096)?;
            BrokerToRenderer::SubresourceDenied { request_id, reason }
        }
        MSG_FETCH_RESPONSE => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let fetch_id = cur.read_u64()?;
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let status = cur.read_u16()?;
            let status_text = cur.read_str(MAX_IPC_FETCH_STATUS_TEXT_BYTES)?;
            let response_type = fetch_response_type_from_tag(cur.read_u8()?)?;
            let redirected = read_flag(&mut cur, "redirected")?;
            let headers = read_fetch_headers(&mut cur, MAX_IPC_FETCH_RESPONSE_HEADER_COUNT)?;
            let body = read_optional_bytes(&mut cur, MAX_IPC_FETCH_RESPONSE_BODY_BYTES)?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let return_pixels = read_flag(&mut cur, "return_pixels")?;
            let response = IpcFetchResponse {
                tab_id,
                document_epoch,
                fetch_id,
                url,
                status,
                status_text,
                response_type,
                redirected,
                headers,
                body,
                width,
                height,
                return_pixels,
            };
            validate_fetch_response(&response)?;
            BrokerToRenderer::FetchResponse(Box::new(response))
        }
        MSG_FETCH_ERROR => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let fetch_id = cur.read_u64()?;
            let message = cur.read_str(MAX_IPC_FETCH_ERROR_BYTES)?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let _ = checked_rgba_len(width, height)?;
            let return_pixels = read_flag(&mut cur, "return_pixels")?;
            if fetch_id == 0 {
                return Err(fetch_error("fetch id 0 is reserved"));
            }
            BrokerToRenderer::FetchError {
                tab_id,
                document_epoch,
                fetch_id,
                message,
                width,
                height,
                return_pixels,
            }
        }
        MSG_STORAGE_RESPONSE => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let request_id = cur.read_u64()?;
            let status = storage_status_from_tag(cur.read_u8()?)?;
            let value = match cur.read_u8()? {
                0 => IpcStorageValue::None,
                1 => IpcStorageValue::String(cur.read_str(MAX_IPC_STORAGE_VALUE_BYTES)?),
                2 => IpcStorageValue::Missing,
                3 => IpcStorageValue::Length(cur.read_u32()?),
                tag => return Err(storage_error(format!("unknown storage value tag {tag}"))),
            };
            let response = IpcStorageResponse {
                tab_id,
                document_epoch,
                request_id,
                status,
                value,
            };
            validate_storage_response(&response)?;
            BrokerToRenderer::StorageResponse(Box::new(response))
        }
        MSG_SHUTDOWN => BrokerToRenderer::Shutdown,
        MSG_STORAGE_REQUEST => return Err(IpcError::UnauthorizedMessage(frame.msg_type)),
        other if other >= MSG_PRIVILEGED_MIN => return Err(IpcError::UnauthorizedMessage(other)),
        other => return Err(IpcError::UnknownMessageType(other)),
    };
    cur.ensure_exhausted()?;
    Ok(msg)
}

pub fn encode_renderer_message(msg: &RendererToBroker) -> Result<(u16, Vec<u8>), IpcError> {
    let mut out = Vec::new();
    match msg {
        RendererToBroker::Pong {
            nonce,
            pid,
            confinement_json,
        } => {
            if confinement_json.len() > 65_536 {
                return Err(IpcError::StringTooLong {
                    len: confinement_json.len(),
                    max: 65_536,
                });
            }
            out.extend_from_slice(&nonce.to_le_bytes());
            out.extend_from_slice(&pid.to_le_bytes());
            write_str(&mut out, confinement_json);
            Ok((MSG_PONG, out))
        }
        RendererToBroker::RequestSubresource {
            tab_id,
            request_id,
            url,
            destination,
            mode,
            integrity,
            extra_headers,
        } => {
            if url.len() > MAX_IPC_URL_BYTES {
                return Err(IpcError::StringTooLong {
                    len: url.len(),
                    max: MAX_IPC_URL_BYTES,
                });
            }
            if extra_headers.len() > MAX_IPC_HEADER_COUNT {
                return Err(IpcError::TooManyHeaders(extra_headers.len()));
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&request_id.to_le_bytes());
            write_str(&mut out, url);
            write_str(&mut out, destination);
            write_str(&mut out, mode);
            match integrity {
                Some(s) => {
                    out.push(1);
                    write_str(&mut out, s);
                }
                None => out.push(0),
            }
            out.extend_from_slice(&(extra_headers.len() as u16).to_le_bytes());
            for (k, v) in extra_headers {
                write_str(&mut out, k);
                write_str(&mut out, v);
            }
            Ok((MSG_REQUEST_SUBRESOURCE, out))
        }
        RendererToBroker::NavigationRequest {
            tab_id,
            gesture_token,
            url,
            referrerpolicy,
            rel,
        } => {
            if url.len() > MAX_IPC_URL_BYTES {
                return Err(IpcError::StringTooLong {
                    len: url.len(),
                    max: MAX_IPC_URL_BYTES,
                });
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&gesture_token.to_le_bytes());
            write_str(&mut out, url);
            for value in [referrerpolicy, rel] {
                match value {
                    Some(value) => {
                        if value.len() > 1024 {
                            return Err(IpcError::StringTooLong {
                                len: value.len(),
                                max: 1024,
                            });
                        }
                        out.push(1);
                        write_str(&mut out, value);
                    }
                    None => out.push(0),
                }
            }
            Ok((MSG_NAVIGATION_REQUEST, out))
        }
        RendererToBroker::ClipboardRequest {
            tab_id,
            operation,
            gesture_token,
            text,
        } => {
            let valid_shape = match operation {
                ClipboardOperation::Copy | ClipboardOperation::Cut => text.is_some(),
                ClipboardOperation::Paste => text.is_none(),
            };
            if !valid_shape {
                return Err(IpcError::InvalidClipboardMessage(
                    "request fields do not match operation".into(),
                ));
            }
            if let Some(value) = text {
                if value.len() > MAX_IPC_CLIPBOARD_TEXT_BYTES {
                    return Err(IpcError::StringTooLong {
                        len: value.len(),
                        max: MAX_IPC_CLIPBOARD_TEXT_BYTES,
                    });
                }
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&gesture_token.to_le_bytes());
            out.push(match operation {
                ClipboardOperation::Copy => 0,
                ClipboardOperation::Cut => 1,
                ClipboardOperation::Paste => 2,
            });
            match text {
                Some(value) => {
                    out.push(1);
                    write_str(&mut out, value);
                }
                None => out.push(0),
            }
            Ok((MSG_CLIPBOARD_REQUEST, out))
        }
        RendererToBroker::FormSubmission {
            tab_id,
            gesture_token,
            method,
            url,
            entries,
        } => {
            if url.len() > MAX_IPC_URL_BYTES {
                return Err(IpcError::StringTooLong {
                    len: url.len(),
                    max: MAX_IPC_URL_BYTES,
                });
            }
            if entries.len() > MAX_IPC_FORM_ENTRIES {
                return Err(IpcError::TooManyFormEntries(entries.len()));
            }
            let total_bytes = entries.iter().fold(0usize, |total, (name, value)| {
                total.saturating_add(name.len()).saturating_add(value.len())
            });
            if total_bytes > MAX_IPC_FORM_DATA_BYTES {
                return Err(IpcError::FormDataTooLarge(total_bytes));
            }
            for (name, value) in entries {
                for field in [name, value] {
                    if field.len() > MAX_IPC_FORM_FIELD_BYTES {
                        return Err(IpcError::StringTooLong {
                            len: field.len(),
                            max: MAX_IPC_FORM_FIELD_BYTES,
                        });
                    }
                }
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&gesture_token.to_le_bytes());
            out.push(match method {
                SubmissionMethod::Get => 0,
                SubmissionMethod::Post => 1,
            });
            write_str(&mut out, url);
            out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
            for (name, value) in entries {
                write_str(&mut out, name);
                write_str(&mut out, value);
            }
            if out.len() > MAX_IPC_CONTROL_FRAME_BYTES {
                return Err(IpcError::FrameTooLarge {
                    msg_type: MSG_FORM_SUBMISSION,
                    len: out.len(),
                    max: MAX_IPC_CONTROL_FRAME_BYTES,
                });
            }
            Ok((MSG_FORM_SUBMISSION, out))
        }
        RendererToBroker::RenderResult {
            tab_id,
            width,
            height,
            non_white_pixels,
            next_wakeup_ms,
            sha256_hex,
            rgba_pixels,
        } => {
            let expected = checked_rgba_len(*width, *height)?;
            if !rgba_pixels.is_empty() && rgba_pixels.len() != expected {
                return Err(IpcError::PixelDimensionMismatch {
                    expected,
                    actual: rgba_pixels.len(),
                });
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&height.to_le_bytes());
            out.extend_from_slice(&non_white_pixels.to_le_bytes());
            match next_wakeup_ms {
                Some(ms) if *ms <= MAX_RENDERER_WAKEUP_MS => {
                    out.push(1);
                    out.extend_from_slice(&ms.to_le_bytes());
                }
                Some(ms) => return Err(IpcError::InvalidWakeupHint(*ms)),
                None => out.push(0),
            }
            write_str(&mut out, sha256_hex);
            write_bytes(&mut out, rgba_pixels);
            Ok((MSG_RENDER_RESULT, out))
        }
        RendererToBroker::FetchRequest(request) => {
            validate_fetch_request(request)?;
            out.extend_from_slice(&request.tab_id.to_le_bytes());
            out.extend_from_slice(&request.document_epoch.to_le_bytes());
            out.extend_from_slice(&request.fetch_id.to_le_bytes());
            write_str(&mut out, &request.method);
            write_str(&mut out, &request.url);
            write_fetch_headers(&mut out, &request.headers);
            write_optional_bytes(&mut out, &request.body);
            out.push(fetch_mode_tag(request.mode));
            out.push(fetch_credentials_tag(request.credentials));
            out.push(fetch_redirect_tag(request.redirect));
            write_str(&mut out, &request.referrer);
            write_str(&mut out, &request.referrer_policy);
            write_str(&mut out, &request.integrity);
            Ok((MSG_FETCH_REQUEST, out))
        }
        RendererToBroker::FetchAbort {
            tab_id,
            document_epoch,
            fetch_id,
        } => {
            if *fetch_id == 0 {
                return Err(fetch_error("fetch id 0 is reserved"));
            }
            out.extend_from_slice(&tab_id.to_le_bytes());
            out.extend_from_slice(&document_epoch.to_le_bytes());
            out.extend_from_slice(&fetch_id.to_le_bytes());
            Ok((MSG_FETCH_ABORT, out))
        }
        RendererToBroker::StorageRequest(request) => {
            validate_storage_request(request)?;
            out.extend_from_slice(&request.tab_id.to_le_bytes());
            out.extend_from_slice(&request.document_epoch.to_le_bytes());
            out.extend_from_slice(&request.request_id.to_le_bytes());
            out.push(storage_area_tag(request.area));
            match &request.op {
                IpcStorageOp::CheckAccess => out.push(0),
                IpcStorageOp::GetItem { key } => {
                    out.push(1);
                    write_str(&mut out, key);
                }
                IpcStorageOp::SetItem { key, value } => {
                    out.push(2);
                    write_str(&mut out, key);
                    write_str(&mut out, value);
                }
                IpcStorageOp::RemoveItem { key } => {
                    out.push(3);
                    write_str(&mut out, key);
                }
                IpcStorageOp::Clear => out.push(4),
                IpcStorageOp::Key { index } => {
                    out.push(5);
                    out.extend_from_slice(&index.to_le_bytes());
                }
                IpcStorageOp::Length => out.push(6),
            }
            Ok((MSG_STORAGE_REQUEST, out))
        }
        RendererToBroker::Error { code, message } => {
            if message.len() > 8192 {
                return Err(IpcError::StringTooLong {
                    len: message.len(),
                    max: 8192,
                });
            }
            out.extend_from_slice(&code.to_le_bytes());
            write_str(&mut out, message);
            Ok((MSG_ERROR, out))
        }
        RendererToBroker::ShutdownAck => Ok((MSG_SHUTDOWN_ACK, out)),
    }
}

/// Strictly validate an incoming frame received by the **Broker** from a **Renderer**.
///
/// Any Broker->Renderer-only opcode (`MSG_PING`, `MSG_RENDER_DOCUMENT`, ...) or
/// reserved privileged opcode (`>= 0xFF00`) is rejected with
/// [`IpcError::UnauthorizedMessage`].
pub fn decode_renderer_message(frame: &RawFrame) -> Result<RendererToBroker, IpcError> {
    let mut cur = ReaderCursor::new(&frame.payload);
    let msg = match frame.msg_type {
        MSG_PONG => {
            let nonce = cur.read_u64()?;
            let pid = cur.read_u32()?;
            let confinement_json = cur.read_str(65_536)?;
            RendererToBroker::Pong {
                nonce,
                pid,
                confinement_json,
            }
        }
        MSG_REQUEST_SUBRESOURCE => {
            let tab_id = cur.read_u64()?;
            let request_id = cur.read_u64()?;
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let destination = cur.read_str(64)?;
            let mode = cur.read_str(64)?;
            let integrity = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_str(1024)?),
                _ => return Err(IpcError::TruncatedFrame("invalid Option tag".into())),
            };
            let hdr_count = cur.read_u16()? as usize;
            if hdr_count > MAX_IPC_HEADER_COUNT {
                return Err(IpcError::TooManyHeaders(hdr_count));
            }
            let mut extra_headers = Vec::with_capacity(hdr_count);
            for _ in 0..hdr_count {
                let k = cur.read_str(256)?;
                let v = cur.read_str(2048)?;
                extra_headers.push((k, v));
            }
            RendererToBroker::RequestSubresource {
                tab_id,
                request_id,
                url,
                destination,
                mode,
                integrity,
                extra_headers,
            }
        }
        MSG_NAVIGATION_REQUEST => {
            let tab_id = cur.read_u64()?;
            let gesture_token = cur.read_u128()?;
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let read_optional = |cur: &mut ReaderCursor<'_>| -> Result<Option<String>, IpcError> {
                match cur.read_u8()? {
                    0 => Ok(None),
                    1 => Ok(Some(cur.read_str(1024)?)),
                    _ => Err(IpcError::TruncatedFrame("invalid Option tag".into())),
                }
            };
            let referrerpolicy = read_optional(&mut cur)?;
            let rel = read_optional(&mut cur)?;
            RendererToBroker::NavigationRequest {
                tab_id,
                gesture_token,
                url,
                referrerpolicy,
                rel,
            }
        }
        MSG_CLIPBOARD_REQUEST => {
            let tab_id = cur.read_u64()?;
            let gesture_token = cur.read_u128()?;
            let operation = match cur.read_u8()? {
                0 => ClipboardOperation::Copy,
                1 => ClipboardOperation::Cut,
                2 => ClipboardOperation::Paste,
                tag => {
                    return Err(IpcError::InvalidClipboardMessage(format!(
                        "unknown operation tag {tag}"
                    )))
                }
            };
            let text = match cur.read_u8()? {
                0 => None,
                1 => Some(cur.read_str(MAX_IPC_CLIPBOARD_TEXT_BYTES)?),
                _ => {
                    return Err(IpcError::InvalidClipboardMessage(
                        "invalid text option tag".into(),
                    ))
                }
            };
            let valid_shape = match operation {
                ClipboardOperation::Copy | ClipboardOperation::Cut => text.is_some(),
                ClipboardOperation::Paste => text.is_none(),
            };
            if !valid_shape {
                return Err(IpcError::InvalidClipboardMessage(
                    "request fields do not match operation".into(),
                ));
            }
            RendererToBroker::ClipboardRequest {
                tab_id,
                operation,
                gesture_token,
                text,
            }
        }
        MSG_FORM_SUBMISSION => {
            let tab_id = cur.read_u64()?;
            let gesture_token = cur.read_u128()?;
            let method = match cur.read_u8()? {
                0 => SubmissionMethod::Get,
                1 => SubmissionMethod::Post,
                tag => return Err(IpcError::InvalidSubmissionMethod(tag)),
            };
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let count = cur.read_u16()? as usize;
            if count > MAX_IPC_FORM_ENTRIES {
                return Err(IpcError::TooManyFormEntries(count));
            }
            let mut entries = Vec::with_capacity(count);
            let mut total_bytes = 0usize;
            for _ in 0..count {
                let name = cur.read_str(MAX_IPC_FORM_FIELD_BYTES)?;
                let value = cur.read_str(MAX_IPC_FORM_FIELD_BYTES)?;
                total_bytes = total_bytes
                    .saturating_add(name.len())
                    .saturating_add(value.len());
                if total_bytes > MAX_IPC_FORM_DATA_BYTES {
                    return Err(IpcError::FormDataTooLarge(total_bytes));
                }
                entries.push((name, value));
            }
            RendererToBroker::FormSubmission {
                tab_id,
                gesture_token,
                method,
                url,
                entries,
            }
        }
        MSG_RENDER_RESULT => {
            let tab_id = cur.read_u64()?;
            let width = cur.read_u32()?;
            let height = cur.read_u32()?;
            let expected = checked_rgba_len(width, height)?;
            let non_white_pixels = cur.read_u32()?;
            let next_wakeup_ms = match cur.read_u8()? {
                0 => None,
                1 => {
                    let ms = cur.read_u32()?;
                    if ms > MAX_RENDERER_WAKEUP_MS {
                        return Err(IpcError::InvalidWakeupHint(ms));
                    }
                    Some(ms)
                }
                _ => {
                    return Err(IpcError::TruncatedFrame(
                        "invalid Renderer wakeup option tag".into(),
                    ))
                }
            };
            let sha256_hex = cur.read_str(128)?;
            let rgba_pixels = cur.read_bytes(MAX_IPC_FRAMEBUFFER_BYTES)?;
            if !rgba_pixels.is_empty() && rgba_pixels.len() != expected {
                return Err(IpcError::PixelDimensionMismatch {
                    expected,
                    actual: rgba_pixels.len(),
                });
            }
            RendererToBroker::RenderResult {
                tab_id,
                width,
                height,
                non_white_pixels,
                next_wakeup_ms,
                sha256_hex,
                rgba_pixels,
            }
        }
        MSG_ERROR => {
            let code = cur.read_u16()?;
            let message = cur.read_str(8192)?;
            RendererToBroker::Error { code, message }
        }
        MSG_FETCH_REQUEST => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let fetch_id = cur.read_u64()?;
            let method = cur.read_str(MAX_IPC_FETCH_METHOD_BYTES)?;
            let url = cur.read_str(MAX_IPC_URL_BYTES)?;
            let headers = read_fetch_headers(&mut cur, MAX_IPC_HEADER_COUNT)?;
            let body = read_optional_bytes(&mut cur, MAX_IPC_FETCH_REQUEST_BODY_BYTES)?;
            let mode = fetch_mode_from_tag(cur.read_u8()?)?;
            let credentials = fetch_credentials_from_tag(cur.read_u8()?)?;
            let redirect = fetch_redirect_from_tag(cur.read_u8()?)?;
            let referrer = cur.read_str(MAX_IPC_URL_BYTES)?;
            let referrer_policy = cur.read_str(MAX_IPC_FETCH_METADATA_BYTES)?;
            let integrity = cur.read_str(MAX_IPC_FETCH_METADATA_BYTES)?;
            let request = IpcFetchRequest {
                tab_id,
                document_epoch,
                fetch_id,
                method,
                url,
                headers,
                body,
                mode,
                credentials,
                redirect,
                referrer,
                referrer_policy,
                integrity,
            };
            validate_fetch_request(&request)?;
            RendererToBroker::FetchRequest(Box::new(request))
        }
        MSG_FETCH_ABORT => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let fetch_id = cur.read_u64()?;
            if fetch_id == 0 {
                return Err(fetch_error("fetch id 0 is reserved"));
            }
            RendererToBroker::FetchAbort {
                tab_id,
                document_epoch,
                fetch_id,
            }
        }
        MSG_STORAGE_REQUEST => {
            let tab_id = cur.read_u64()?;
            let document_epoch = cur.read_u64()?;
            let request_id = cur.read_u64()?;
            let area = storage_area_from_tag(cur.read_u8()?)?;
            let op = match cur.read_u8()? {
                0 => IpcStorageOp::CheckAccess,
                1 => IpcStorageOp::GetItem {
                    key: cur.read_str(MAX_IPC_STORAGE_KEY_BYTES)?,
                },
                2 => {
                    let key = cur.read_str(MAX_IPC_STORAGE_KEY_BYTES)?;
                    let value = cur.read_str(MAX_IPC_STORAGE_VALUE_BYTES)?;
                    IpcStorageOp::SetItem { key, value }
                }
                3 => IpcStorageOp::RemoveItem {
                    key: cur.read_str(MAX_IPC_STORAGE_KEY_BYTES)?,
                },
                4 => IpcStorageOp::Clear,
                5 => IpcStorageOp::Key {
                    index: cur.read_u32()?,
                },
                6 => IpcStorageOp::Length,
                tag => return Err(storage_error(format!("unknown storage op tag {tag}"))),
            };
            let request = IpcStorageRequest {
                tab_id,
                document_epoch,
                request_id,
                area,
                op,
            };
            validate_storage_request(&request)?;
            RendererToBroker::StorageRequest(Box::new(request))
        }
        MSG_SHUTDOWN_ACK => RendererToBroker::ShutdownAck,
        MSG_PING
        | MSG_RENDER_DOCUMENT
        | MSG_SUBRESOURCE_RESPONSE
        | MSG_SUBRESOURCE_DENIED
        | MSG_SHUTDOWN
        | MSG_CLIPBOARD_RESPONSE
        | MSG_FETCH_RESPONSE
        | MSG_FETCH_ERROR
        | MSG_STORAGE_RESPONSE => return Err(IpcError::UnauthorizedMessage(frame.msg_type)),
        other if other >= MSG_PRIVILEGED_MIN => return Err(IpcError::UnauthorizedMessage(other)),
        other => return Err(IpcError::UnknownMessageType(other)),
    };
    cur.ensure_exhausted()?;
    Ok(msg)
}

/// Timeout-enforcing asynchronous pipe reader for Broker-side IPC reception.
pub struct TimedFrameReader {
    rx: Receiver<Result<RawFrame, IpcError>>,
    _reader_thread: Option<JoinHandle<()>>,
}

impl TimedFrameReader {
    pub fn spawn<R: Read + Send + 'static>(mut reader: R) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = thread::Builder::new()
            .name("tbe-ipc-rx".to_string())
            .spawn(move || loop {
                match read_raw_frame(&mut reader) {
                    Ok(frame) => {
                        if tx.send(Ok(frame)).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err));
                        break;
                    }
                }
            })
            .ok();
        Self {
            rx,
            _reader_thread: handle,
        }
    }

    /// Wait up to `timeout` for the next validated [`RawFrame`].
    pub fn recv_raw_timeout(&self, timeout: Duration) -> Result<RawFrame, IpcError> {
        match self.rx.recv_timeout(timeout) {
            Ok(res) => res,
            Err(RecvTimeoutError::Timeout) => Err(IpcError::TimedOut(timeout)),
            Err(RecvTimeoutError::Disconnected) => {
                Err(IpcError::BrokenPipe("reader channel disconnected".into()))
            }
        }
    }

    /// Wait up to `timeout` for the next decoded [`RendererToBroker`] message.
    pub fn recv_renderer_timeout(&self, timeout: Duration) -> Result<RendererToBroker, IpcError> {
        let raw = self.recv_raw_timeout(timeout)?;
        decode_renderer_message(&raw)
    }
}

struct WriteJob {
    msg_type: u16,
    payload: Vec<u8>,
    done: SyncSender<Result<(), IpcError>>,
}

/// Timeout-enforcing asynchronous pipe writer for Broker-to-Renderer IPC.
///
/// The writer thread owns the OS pipe handle so a full pipe caused by a
/// Renderer that stops reading `stdin` cannot block the Broker indefinitely.
/// On timeout or pipe error the writer enters a faulted state and stops
/// accepting further writes; the caller is expected to terminate the worker,
/// which closes the pipe read end and unblocks any wedged OS write.
pub struct TimedFrameWriter {
    tx: Option<SyncSender<WriteJob>>,
    faulted: bool,
    _writer_thread: Option<JoinHandle<()>>,
}

impl TimedFrameWriter {
    pub fn spawn<W: Write + Send + 'static>(writer: W) -> Self {
        let (tx, rx) = mpsc::sync_channel::<WriteJob>(1);
        let handle = thread::Builder::new()
            .name("tbe-ipc-tx".to_string())
            .spawn(move || {
                let mut buf = BufWriter::new(writer);
                while let Ok(job) = rx.recv() {
                    let res = write_raw_frame(&mut buf, job.msg_type, &job.payload);
                    let failed = res.is_err();
                    let _ = job.done.send(res);
                    if failed {
                        break;
                    }
                }
            })
            .ok();
        Self {
            tx: handle.as_ref().map(|_| tx),
            faulted: handle.is_none(),
            _writer_thread: handle,
        }
    }

    /// Write one raw frame within `timeout`, failing closed on backpressure
    /// timeout or broken pipe.
    pub fn write_frame_timeout(
        &mut self,
        msg_type: u16,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), IpcError> {
        if self.faulted {
            return Err(IpcError::BrokenPipe("writer is faulted or closed".into()));
        }
        if timeout.is_zero() {
            self.faulted = true;
            self.tx = None;
            return Err(IpcError::TimedOut(Duration::ZERO));
        }
        let Some(tx) = self.tx.as_ref() else {
            self.faulted = true;
            return Err(IpcError::BrokenPipe("writer channel disconnected".into()));
        };
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let job = WriteJob {
            msg_type,
            payload: payload.to_vec(),
            done: done_tx,
        };
        match tx.try_send(job) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.faulted = true;
                self.tx = None;
                return Err(IpcError::TimedOut(timeout));
            }
            Err(TrySendError::Disconnected(_)) => {
                self.faulted = true;
                self.tx = None;
                return Err(IpcError::BrokenPipe("writer channel disconnected".into()));
            }
        }
        match done_rx.recv_timeout(timeout) {
            Ok(Ok(())) => Ok(()),
            Ok(Err(err)) => {
                self.faulted = true;
                self.tx = None;
                Err(err)
            }
            Err(RecvTimeoutError::Timeout) => {
                self.faulted = true;
                self.tx = None;
                Err(IpcError::TimedOut(timeout))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.faulted = true;
                self.tx = None;
                Err(IpcError::BrokenPipe(
                    "writer completion channel disconnected".into(),
                ))
            }
        }
    }
}

/// Hex-encode bytes as lowercase ASCII without external dependencies.
pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// Decode a lowercase/uppercase hex string back into raw bytes.
pub fn decode_hex(text: &str) -> Result<Vec<u8>, String> {
    if !text.len().is_multiple_of(2) {
        return Err("odd hex length".to_string());
    }
    let mut out = Vec::with_capacity(text.len() / 2);
    let raw = text.as_bytes();
    for pair in raw.chunks_exact(2) {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(byte: u8) -> Result<u8, String> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        b'A'..=b'F' => Ok(byte - b'A' + 10),
        _ => Err(format!("invalid hex byte: {byte:#x}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_broker_and_renderer_messages() {
        let b_msg = BrokerToRenderer::RenderDocument {
            tab_id: 7,
            url: "https://example.test/page".into(),
            html: "<h1>Hi</h1>".into(),
            css: "h1 { color: #112233; }".into(),
            width: 320,
            height: 240,
            return_pixels: false,
        };
        let mut wire = Vec::new();
        send_broker_message(&mut wire, &b_msg).unwrap();
        let raw = read_raw_frame(&mut wire.as_slice()).unwrap();
        assert_eq!(decode_broker_message(&raw).unwrap(), b_msg);

        let r_msg = RendererToBroker::RenderResult {
            tab_id: 7,
            width: 2,
            height: 2,
            non_white_pixels: 3,
            next_wakeup_ms: Some(250),
            sha256_hex: "0".repeat(64),
            rgba_pixels: vec![0xAA; 16],
        };
        let mut r_wire = Vec::new();
        send_renderer_message(&mut r_wire, &r_msg).unwrap();
        let r_raw = read_raw_frame(&mut r_wire.as_slice()).unwrap();
        assert_eq!(decode_renderer_message(&r_raw).unwrap(), r_msg);

        let navigation = RendererToBroker::NavigationRequest {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            url: "https://example.test/next".into(),
            referrerpolicy: Some("strict-origin-when-cross-origin".into()),
            rel: Some("noopener noreferrer".into()),
        };
        let mut navigation_wire = Vec::new();
        send_renderer_message(&mut navigation_wire, &navigation).unwrap();
        let navigation_raw = read_raw_frame(&mut navigation_wire.as_slice()).unwrap();
        assert_eq!(navigation_raw.msg_type, MSG_NAVIGATION_REQUEST);
        assert_eq!(
            decode_renderer_message(&navigation_raw).unwrap(),
            navigation
        );

        let form = RendererToBroker::FormSubmission {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            method: SubmissionMethod::Post,
            url: "https://example.test/search".into(),
            entries: vec![
                ("q".into(), "toy browser".into()),
                ("lang".into(), "zh-TW".into()),
            ],
        };
        let mut form_wire = Vec::new();
        send_renderer_message(&mut form_wire, &form).unwrap();
        let form_raw = read_raw_frame(&mut form_wire.as_slice()).unwrap();
        assert_eq!(form_raw.msg_type, MSG_FORM_SUBMISSION);
        assert_eq!(decode_renderer_message(&form_raw).unwrap(), form);
    }

    #[test]
    fn roundtrip_broker_mediated_clipboard_messages() {
        let requests = [
            RendererToBroker::ClipboardRequest {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Copy,
                text: Some("??? ??".into()),
            },
            RendererToBroker::ClipboardRequest {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Cut,
                text: Some("selected".into()),
            },
            RendererToBroker::ClipboardRequest {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Paste,
                text: None,
            },
        ];
        for request in requests {
            let (msg_type, payload) = encode_renderer_message(&request).unwrap();
            assert_eq!(msg_type, MSG_CLIPBOARD_REQUEST);
            assert_eq!(
                decode_renderer_message(&RawFrame { msg_type, payload }).unwrap(),
                request
            );
        }

        let responses = [
            BrokerToRenderer::ClipboardResponse {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Copy,
                accepted: true,
                text: None,
            },
            BrokerToRenderer::ClipboardResponse {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Cut,
                accepted: false,
                text: None,
            },
            BrokerToRenderer::ClipboardResponse {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Paste,
                accepted: true,
                text: Some("???? ??".into()),
            },
            BrokerToRenderer::ClipboardResponse {
                tab_id: 7,
                gesture_token: 0x123456789abcdef0011223344556677,
                operation: ClipboardOperation::Paste,
                accepted: false,
                text: None,
            },
        ];
        for response in responses {
            let (msg_type, payload) = encode_broker_message(&response).unwrap();
            assert_eq!(msg_type, MSG_CLIPBOARD_RESPONSE);
            assert_eq!(
                decode_broker_message(&RawFrame { msg_type, payload }).unwrap(),
                response
            );
        }
    }

    #[test]
    fn clipboard_ipc_rejects_invalid_shapes_and_oversized_text() {
        let invalid_request = RendererToBroker::ClipboardRequest {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            operation: ClipboardOperation::Paste,
            text: Some("forged".into()),
        };
        assert!(matches!(
            encode_renderer_message(&invalid_request),
            Err(IpcError::InvalidClipboardMessage(_))
        ));
        let invalid_response = BrokerToRenderer::ClipboardResponse {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            operation: ClipboardOperation::Copy,
            accepted: true,
            text: Some("not allowed".into()),
        };
        assert!(matches!(
            encode_broker_message(&invalid_response),
            Err(IpcError::InvalidClipboardMessage(_))
        ));
        let oversized = RendererToBroker::ClipboardRequest {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            operation: ClipboardOperation::Copy,
            text: Some("x".repeat(MAX_IPC_CLIPBOARD_TEXT_BYTES + 1)),
        };
        assert!(matches!(
            encode_renderer_message(&oversized),
            Err(IpcError::StringTooLong { .. })
        ));
    }

    #[test]
    fn rejects_oversized_form_submission_before_encoding() {
        let form = RendererToBroker::FormSubmission {
            tab_id: 7,
            gesture_token: 0x123456789abcdef0011223344556677,
            method: SubmissionMethod::Get,
            url: "https://example.test/search".into(),
            entries: vec![("q".into(), "x".repeat(MAX_IPC_FORM_FIELD_BYTES + 1))],
        };
        assert!(matches!(
            encode_renderer_message(&form),
            Err(IpcError::StringTooLong { .. })
        ));
    }

    #[test]
    fn roundtrip_stateful_renderer_input_events() {
        let events = [
            RendererInputEvent::KeyDown {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            RendererInputEvent::KeyUp {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            RendererInputEvent::ImePreedit {
                text: "ㄊㄧ".into(),
                cursor: 2,
            },
            RendererInputEvent::ImeCommit {
                text: "測試".into(),
            },
            RendererInputEvent::FocusAt { x: 24, y: 36 },
            RendererInputEvent::ClickAt {
                x: 24,
                y: 36,
                shift: true,
            },
            RendererInputEvent::PointerMove {
                x: 80,
                y: 96,
                buttons: 1,
            },
            RendererInputEvent::PointerDown {
                x: 80,
                y: 96,
                button: 0,
                shift: false,
            },
            RendererInputEvent::PointerUp {
                x: 82,
                y: 96,
                button: 0,
                shift: true,
            },
            RendererInputEvent::PointerLeave,
            RendererInputEvent::Scroll { delta_y: -120 },
            RendererInputEvent::Tick,
        ];

        for event in events {
            let gesture_tokens = if matches!(&event, RendererInputEvent::Tick) {
                vec![None]
            } else {
                vec![None, Some(0x123456789abcdef0011223344556677)]
            };
            for gesture_token in gesture_tokens {
                let message = BrokerToRenderer::DispatchInput {
                    tab_id: 7,
                    event: event.clone(),
                    width: 320,
                    height: 240,
                    return_pixels: true,
                    gesture_token,
                };
                let (msg_type, payload) = encode_broker_message(&message).unwrap();
                assert_eq!(msg_type, MSG_DISPATCH_INPUT);
                let raw = RawFrame { msg_type, payload };
                assert_eq!(decode_broker_message(&raw).unwrap(), message);
            }
        }
    }

    #[test]
    fn tick_cannot_carry_a_user_gesture_token() {
        let message = BrokerToRenderer::DispatchInput {
            tab_id: 7,
            event: RendererInputEvent::Tick,
            width: 1,
            height: 1,
            return_pixels: false,
            gesture_token: Some(1),
        };
        assert!(matches!(
            encode_broker_message(&message),
            Err(IpcError::InvalidInputEvent(_))
        ));

        let (msg_type, mut payload) = encode_broker_message(&BrokerToRenderer::DispatchInput {
            tab_id: 7,
            event: RendererInputEvent::Tick,
            width: 1,
            height: 1,
            return_pixels: false,
            gesture_token: None,
        })
        .unwrap();
        payload.pop();
        payload.push(1);
        payload.extend_from_slice(&1u128.to_le_bytes());
        assert!(matches!(
            decode_broker_message(&RawFrame { msg_type, payload }),
            Err(IpcError::InvalidInputEvent(_))
        ));
    }

    #[test]
    fn renderer_wakeup_hint_is_bounded_on_encode_and_decode() {
        let oversized = RendererToBroker::RenderResult {
            tab_id: 7,
            width: 1,
            height: 1,
            non_white_pixels: 0,
            next_wakeup_ms: Some(MAX_RENDERER_WAKEUP_MS + 1),
            sha256_hex: "0".repeat(64),
            rgba_pixels: Vec::new(),
        };
        assert!(matches!(
            encode_renderer_message(&oversized),
            Err(IpcError::InvalidWakeupHint(ms)) if ms == MAX_RENDERER_WAKEUP_MS + 1
        ));

        let mut payload = Vec::new();
        payload.extend_from_slice(&7u64.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.extend_from_slice(&0u32.to_le_bytes());
        payload.push(1);
        payload.extend_from_slice(&(MAX_RENDERER_WAKEUP_MS + 1).to_le_bytes());
        write_str(&mut payload, &"0".repeat(64));
        write_bytes(&mut payload, &[]);
        assert!(matches!(
            decode_renderer_message(&RawFrame { msg_type: MSG_RENDER_RESULT, payload }),
            Err(IpcError::InvalidWakeupHint(ms)) if ms == MAX_RENDERER_WAKEUP_MS + 1
        ));
    }

    #[test]
    fn rejects_invalid_renderer_wakeup_option_tag() {
        let message = RendererToBroker::RenderResult {
            tab_id: 7,
            width: 1,
            height: 1,
            non_white_pixels: 0,
            next_wakeup_ms: None,
            sha256_hex: "0".repeat(64),
            rgba_pixels: Vec::new(),
        };
        let (msg_type, mut payload) = encode_renderer_message(&message).unwrap();
        payload[20] = 2;
        assert!(matches!(
            decode_renderer_message(&RawFrame { msg_type, payload }),
            Err(IpcError::TruncatedFrame(_))
        ));
    }

    #[test]
    fn rejects_unknown_input_event_and_non_boolean_flags() {
        let mut unknown = Vec::new();
        unknown.extend_from_slice(&7u64.to_le_bytes());
        unknown.push(0x7F);
        unknown.extend_from_slice(&320u32.to_le_bytes());
        unknown.extend_from_slice(&240u32.to_le_bytes());
        unknown.push(1);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_DISPATCH_INPUT,
                payload: unknown,
            }),
            Err(IpcError::InvalidInputEvent(_))
        ));

        let mut invalid_bool = Vec::new();
        invalid_bool.extend_from_slice(&7u64.to_le_bytes());
        invalid_bool.push(1);
        write_str(&mut invalid_bool, "a");
        invalid_bool.extend_from_slice(&[2, 0, 0]);
        invalid_bool.extend_from_slice(&320u32.to_le_bytes());
        invalid_bool.extend_from_slice(&240u32.to_le_bytes());
        invalid_bool.push(1);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_DISPATCH_INPUT,
                payload: invalid_bool,
            }),
            Err(IpcError::InvalidInputEvent(_))
        ));

        let mut invalid_pointer_buttons = Vec::new();
        invalid_pointer_buttons.extend_from_slice(&7u64.to_le_bytes());
        invalid_pointer_buttons.push(8);
        invalid_pointer_buttons.extend_from_slice(&20i32.to_le_bytes());
        invalid_pointer_buttons.extend_from_slice(&30i32.to_le_bytes());
        invalid_pointer_buttons.push(0b1000);
        invalid_pointer_buttons.extend_from_slice(&320u32.to_le_bytes());
        invalid_pointer_buttons.extend_from_slice(&240u32.to_le_bytes());
        invalid_pointer_buttons.push(1);
        invalid_pointer_buttons.push(0);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_DISPATCH_INPUT,
                payload: invalid_pointer_buttons,
            }),
            Err(IpcError::InvalidInputEvent(_))
        ));

        let mut invalid_pointer_button = Vec::new();
        invalid_pointer_button.extend_from_slice(&7u64.to_le_bytes());
        invalid_pointer_button.push(9);
        invalid_pointer_button.extend_from_slice(&20i32.to_le_bytes());
        invalid_pointer_button.extend_from_slice(&30i32.to_le_bytes());
        invalid_pointer_button.push(3);
        invalid_pointer_button.push(0);
        invalid_pointer_button.extend_from_slice(&320u32.to_le_bytes());
        invalid_pointer_button.extend_from_slice(&240u32.to_le_bytes());
        invalid_pointer_button.push(1);
        invalid_pointer_button.push(0);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_DISPATCH_INPUT,
                payload: invalid_pointer_button,
            }),
            Err(IpcError::InvalidInputEvent(_))
        ));

        let mut encoded = Vec::new();
        assert!(encode_renderer_input_event(
            &mut encoded,
            &RendererInputEvent::PointerMove {
                x: 1,
                y: 2,
                buttons: 0b1000,
            },
        )
        .is_err());
        assert!(encode_renderer_input_event(
            &mut encoded,
            &RendererInputEvent::PointerDown {
                x: 1,
                y: 2,
                button: 3,
                shift: false,
            },
        )
        .is_err());
    }

    #[test]
    fn rejects_invalid_magic_version_oversize_privileged_and_mismatch() {
        // Invalid magic
        let bad_magic = [b'B', b'A', b'D', b'!', 1, 0, 0x11, 0, 0, 0, 0, 0];
        assert!(matches!(
            read_raw_frame(&mut bad_magic.as_slice()),
            Err(IpcError::InvalidMagic(_))
        ));

        // Unsupported version
        let bad_ver = [b'T', b'B', b'I', b'P', 99, 0, 0x11, 0, 0, 0, 0, 0];
        assert!(matches!(
            read_raw_frame(&mut bad_ver.as_slice()),
            Err(IpcError::UnsupportedVersion(99))
        ));

        // Over-privileged opcode 0xFF01
        let priv_op = [
            b'T',
            b'B',
            b'I',
            b'P',
            IPC_PROTOCOL_VERSION as u8,
            0,
            0x01,
            0xFF,
            0,
            0,
            0,
            0,
        ];
        assert!(matches!(
            read_raw_frame(&mut priv_op.as_slice()),
            Err(IpcError::UnauthorizedMessage(0xFF01))
        ));

        // Oversized control payload 0xFFFF_FFFF rejected BEFORE allocation
        let huge = [
            b'T',
            b'B',
            b'I',
            b'P',
            IPC_PROTOCOL_VERSION as u8,
            0,
            0x14,
            0,
            0xFF,
            0xFF,
            0xFF,
            0xFF,
        ];
        assert!(matches!(
            read_raw_frame(&mut huge.as_slice()),
            Err(IpcError::FrameTooLarge { .. })
        ));

        // Renderer attempting Broker-only opcode MSG_PING
        let spoof_ping = RawFrame {
            msg_type: MSG_PING,
            payload: vec![0; 8],
        };
        assert!(matches!(
            decode_renderer_message(&spoof_ping),
            Err(IpcError::UnauthorizedMessage(MSG_PING))
        ));

        // Renderer must never forge a Broker-to-Renderer clipboard response.
        let spoof_clipboard_response = RawFrame {
            msg_type: MSG_CLIPBOARD_RESPONSE,
            payload: vec![],
        };
        assert!(matches!(
            decode_renderer_message(&spoof_clipboard_response),
            Err(IpcError::UnauthorizedMessage(MSG_CLIPBOARD_RESPONSE))
        ));

        // Dimension mismatch / trailing bytes
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u64.to_le_bytes());
        payload.extend_from_slice(&10u32.to_le_bytes());
        payload.extend_from_slice(&10u32.to_le_bytes());
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.push(0); // no next event-loop wakeup
        write_str(&mut payload, &"a".repeat(64));
        write_bytes(&mut payload, &[1, 2, 3]); // should be 400 or 0
        let mismatch = RawFrame {
            msg_type: MSG_RENDER_RESULT,
            payload,
        };
        assert!(matches!(
            decode_renderer_message(&mismatch),
            Err(IpcError::PixelDimensionMismatch {
                expected: 400,
                actual: 3
            })
        ));
    }

    fn sample_fetch_request() -> IpcFetchRequest {
        IpcFetchRequest {
            tab_id: 4,
            document_epoch: 2,
            fetch_id: 9,
            method: "POST".into(),
            url: "https://app.example/api".into(),
            headers: vec![("content-type".into(), "text/plain".into())],
            body: Some(b"payload".to_vec()),
            mode: IpcFetchMode::Cors,
            credentials: IpcFetchCredentials::Include,
            redirect: IpcFetchRedirect::Manual,
            referrer: "about:client".into(),
            referrer_policy: "no-referrer".into(),
            integrity: "sha256-abc".into(),
        }
    }

    fn sample_fetch_response() -> IpcFetchResponse {
        IpcFetchResponse {
            tab_id: 4,
            document_epoch: 2,
            fetch_id: 9,
            url: "https://app.example/api".into(),
            status: 200,
            status_text: "OK".into(),
            response_type: IpcFetchResponseType::Cors,
            redirected: true,
            headers: vec![("content-type".into(), "application/json".into())],
            body: Some(b"{}".to_vec()),
            width: 64,
            height: 32,
            return_pixels: true,
        }
    }

    fn renderer_roundtrip(message: &RendererToBroker) -> Result<RendererToBroker, IpcError> {
        let (msg_type, payload) = encode_renderer_message(message)?;
        decode_renderer_message(&RawFrame { msg_type, payload })
    }

    fn broker_roundtrip(message: &BrokerToRenderer) -> Result<BrokerToRenderer, IpcError> {
        let (msg_type, payload) = encode_broker_message(message)?;
        decode_broker_message(&RawFrame { msg_type, payload })
    }

    #[test]
    fn roundtrip_v10_fetch_messages() {
        let request = RendererToBroker::FetchRequest(Box::new(sample_fetch_request()));
        assert_eq!(renderer_roundtrip(&request).unwrap(), request);
        let abort = RendererToBroker::FetchAbort {
            tab_id: 4,
            document_epoch: 2,
            fetch_id: 9,
        };
        assert_eq!(renderer_roundtrip(&abort).unwrap(), abort);
        let response = BrokerToRenderer::FetchResponse(Box::new(sample_fetch_response()));
        assert_eq!(broker_roundtrip(&response).unwrap(), response);
        let error = BrokerToRenderer::FetchError {
            tab_id: 4,
            document_epoch: 2,
            fetch_id: 9,
            message: "TypeError: Failed to fetch".into(),
            width: 64,
            height: 32,
            return_pixels: false,
        };
        assert_eq!(broker_roundtrip(&error).unwrap(), error);
        let mut opaque = sample_fetch_response();
        opaque.response_type = IpcFetchResponseType::Opaque;
        opaque.url.clear();
        opaque.status = 0;
        opaque.status_text.clear();
        opaque.redirected = false;
        opaque.headers.clear();
        opaque.body = None;
        let opaque = BrokerToRenderer::FetchResponse(Box::new(opaque));
        assert_eq!(broker_roundtrip(&opaque).unwrap(), opaque);
    }

    #[test]
    fn fetch_messages_are_direction_checked() {
        let (msg_type, payload) = encode_renderer_message(&RendererToBroker::FetchRequest(
            Box::new(sample_fetch_request()),
        ))
        .unwrap();
        assert!(matches!(
            decode_broker_message(&RawFrame { msg_type, payload }),
            Err(IpcError::UnknownMessageType(MSG_FETCH_REQUEST))
        ));
        let (msg_type, payload) = encode_broker_message(&BrokerToRenderer::FetchResponse(
            Box::new(sample_fetch_response()),
        ))
        .unwrap();
        assert!(matches!(
            decode_renderer_message(&RawFrame { msg_type, payload }),
            Err(IpcError::UnauthorizedMessage(MSG_FETCH_RESPONSE))
        ));
    }

    #[test]
    fn malformed_fetch_requests_fail_closed() {
        let mut zero_id = sample_fetch_request();
        zero_id.fetch_id = 0;
        assert!(
            encode_renderer_message(&RendererToBroker::FetchRequest(Box::new(zero_id))).is_err()
        );

        let mut bad_method = sample_fetch_request();
        bad_method.method = "GET\r\nX".into();
        assert!(validate_fetch_request(&bad_method).is_err());

        let mut long_url = sample_fetch_request();
        long_url.url = format!("https://a.example/{}", "x".repeat(MAX_IPC_URL_BYTES));
        assert!(validate_fetch_request(&long_url).is_err());

        let mut headers = sample_fetch_request();
        headers.headers = (0..=MAX_IPC_HEADER_COUNT)
            .map(|i| (format!("x-{i}"), "v".into()))
            .collect();
        assert!(matches!(
            validate_fetch_request(&headers),
            Err(IpcError::TooManyHeaders(_))
        ));

        let mut body = sample_fetch_request();
        body.body = Some(vec![0; MAX_IPC_FETCH_REQUEST_BODY_BYTES + 1]);
        assert!(validate_fetch_request(&body).is_err());

        // Unknown enum tags and non-boolean flags are rejected by the decoder.
        let (msg_type, mut payload) = encode_renderer_message(&RendererToBroker::FetchRequest(
            Box::new(sample_fetch_request()),
        ))
        .unwrap();
        let request = sample_fetch_request();
        let tail = 4
            + request.referrer.len()
            + 4
            + request.referrer_policy.len()
            + 4
            + request.integrity.len();
        let mode_index = payload.len() - tail - 3;
        payload[mode_index] = 9;
        assert!(matches!(
            decode_renderer_message(&RawFrame { msg_type, payload }),
            Err(IpcError::InvalidFetchMessage(_))
        ));

        // A declared body length beyond the cap is refused before allocation.
        let mut truncated = Vec::new();
        truncated.extend_from_slice(&4u64.to_le_bytes());
        truncated.extend_from_slice(&2u64.to_le_bytes());
        truncated.extend_from_slice(&9u64.to_le_bytes());
        write_str(&mut truncated, "GET");
        write_str(&mut truncated, "https://a.example/");
        truncated.extend_from_slice(&0u16.to_le_bytes());
        truncated.push(1);
        truncated.extend_from_slice(&u32::MAX.to_le_bytes());
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type: MSG_FETCH_REQUEST,
                payload: truncated,
            }),
            Err(IpcError::StringTooLong { .. })
        ));
    }

    #[test]
    fn opaque_fetch_responses_cannot_carry_internal_state() {
        let mut leaky = sample_fetch_response();
        leaky.response_type = IpcFetchResponseType::Opaque;
        leaky.status = 0;
        leaky.url.clear();
        leaky.status_text.clear();
        leaky.redirected = false;
        leaky.headers.clear();
        // The body is still present: an opaque filtered response must be empty.
        assert!(matches!(
            encode_broker_message(&BrokerToRenderer::FetchResponse(Box::new(leaky.clone()))),
            Err(IpcError::InvalidFetchMessage(_))
        ));
        leaky.body = None;
        leaky.headers = vec![("x-secret".into(), "1".into())];
        assert!(validate_fetch_response(&leaky).is_err());

        let mut bad_status = sample_fetch_response();
        bad_status.status = 0;
        assert!(validate_fetch_response(&bad_status).is_err());
        let mut huge = sample_fetch_response();
        huge.body = Some(vec![0; MAX_IPC_FETCH_RESPONSE_BODY_BYTES + 1]);
        assert!(validate_fetch_response(&huge).is_err());
    }

    #[test]
    fn roundtrip_v11_storage_messages() {
        let areas = [IpcStorageArea::Local, IpcStorageArea::Session];
        let ops = [
            IpcStorageOp::CheckAccess,
            IpcStorageOp::GetItem {
                key: "theme".into(),
            },
            IpcStorageOp::SetItem {
                key: "user".into(),
                value: "alice-日本語".into(),
            },
            IpcStorageOp::RemoveItem {
                key: "stale".into(),
            },
            IpcStorageOp::Clear,
            IpcStorageOp::Key { index: 3 },
            IpcStorageOp::Length,
        ];
        for (i, area) in areas.iter().enumerate() {
            for (j, op) in ops.iter().enumerate() {
                let req = RendererToBroker::StorageRequest(Box::new(IpcStorageRequest {
                    tab_id: 7,
                    document_epoch: 2,
                    request_id: (i * 10 + j + 1) as u64,
                    area: *area,
                    op: op.clone(),
                }));
                assert_eq!(renderer_roundtrip(&req).unwrap(), req);
            }
        }

        let responses = [
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 1,
                status: IpcStorageStatus::Ok,
                value: IpcStorageValue::None,
            },
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 2,
                status: IpcStorageStatus::Ok,
                value: IpcStorageValue::String("value".into()),
            },
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 3,
                status: IpcStorageStatus::Ok,
                value: IpcStorageValue::Missing,
            },
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 4,
                status: IpcStorageStatus::Ok,
                value: IpcStorageValue::Length(42),
            },
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 5,
                status: IpcStorageStatus::SecurityError,
                value: IpcStorageValue::None,
            },
            IpcStorageResponse {
                tab_id: 7,
                document_epoch: 2,
                request_id: 6,
                status: IpcStorageStatus::QuotaExceeded,
                value: IpcStorageValue::None,
            },
        ];
        for resp in responses {
            let msg = BrokerToRenderer::StorageResponse(Box::new(resp));
            assert_eq!(broker_roundtrip(&msg).unwrap(), msg);
        }
    }

    #[test]
    fn storage_messages_are_direction_checked() {
        let req = RendererToBroker::StorageRequest(Box::new(IpcStorageRequest {
            tab_id: 1,
            document_epoch: 1,
            request_id: 1,
            area: IpcStorageArea::Local,
            op: IpcStorageOp::Length,
        }));
        let (msg_type, payload) = encode_renderer_message(&req).unwrap();
        assert!(matches!(
            decode_broker_message(&RawFrame { msg_type, payload }),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_REQUEST))
        ));

        let resp = BrokerToRenderer::StorageResponse(Box::new(IpcStorageResponse {
            tab_id: 1,
            document_epoch: 1,
            request_id: 1,
            status: IpcStorageStatus::Ok,
            value: IpcStorageValue::Length(0),
        }));
        let (msg_type, payload) = encode_broker_message(&resp).unwrap();
        assert!(matches!(
            decode_renderer_message(&RawFrame { msg_type, payload }),
            Err(IpcError::UnauthorizedMessage(MSG_STORAGE_RESPONSE))
        ));
    }

    #[test]
    fn malformed_storage_messages_fail_closed() {
        let zero_req = RendererToBroker::StorageRequest(Box::new(IpcStorageRequest {
            tab_id: 1,
            document_epoch: 1,
            request_id: 0,
            area: IpcStorageArea::Local,
            op: IpcStorageOp::CheckAccess,
        }));
        assert!(encode_renderer_message(&zero_req).is_err());

        let zero_resp = BrokerToRenderer::StorageResponse(Box::new(IpcStorageResponse {
            tab_id: 1,
            document_epoch: 1,
            request_id: 0,
            status: IpcStorageStatus::Ok,
            value: IpcStorageValue::None,
        }));
        assert!(encode_broker_message(&zero_resp).is_err());

        // Non-Ok status with non-None payload must be rejected on encode and decode.
        let bad_err = BrokerToRenderer::StorageResponse(Box::new(IpcStorageResponse {
            tab_id: 1,
            document_epoch: 1,
            request_id: 1,
            status: IpcStorageStatus::SecurityError,
            value: IpcStorageValue::String("leak".into()),
        }));
        assert!(matches!(
            encode_broker_message(&bad_err),
            Err(IpcError::InvalidStorageMessage(_))
        ));
        let mut raw_bad_err = Vec::new();
        raw_bad_err.extend_from_slice(&1u64.to_le_bytes());
        raw_bad_err.extend_from_slice(&1u64.to_le_bytes());
        raw_bad_err.extend_from_slice(&1u64.to_le_bytes());
        raw_bad_err.push(1); // SecurityError
        raw_bad_err.push(1); // String
        write_str(&mut raw_bad_err, "leak");
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_STORAGE_RESPONSE,
                payload: raw_bad_err,
            }),
            Err(IpcError::InvalidStorageMessage(_))
        ));

        // Unknown area tag, op tag, status tag, value tag.
        let (msg_type, mut req_payload) = encode_renderer_message(
            &RendererToBroker::StorageRequest(Box::new(IpcStorageRequest {
                tab_id: 1,
                document_epoch: 1,
                request_id: 1,
                area: IpcStorageArea::Local,
                op: IpcStorageOp::Clear,
            })),
        )
        .unwrap();
        req_payload[24] = 9;
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type,
                payload: req_payload.clone(),
            }),
            Err(IpcError::InvalidStorageMessage(_))
        ));
        req_payload[24] = 0;
        req_payload[25] = 99;
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type,
                payload: req_payload.clone(),
            }),
            Err(IpcError::InvalidStorageMessage(_))
        ));
        req_payload[25] = 4;
        req_payload.push(0xAA);
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type,
                payload: req_payload,
            }),
            Err(IpcError::TrailingBytes(1))
        ));

        // Oversized key / value refused before allocation.
        let mut big_key = Vec::new();
        big_key.extend_from_slice(&1u64.to_le_bytes());
        big_key.extend_from_slice(&1u64.to_le_bytes());
        big_key.extend_from_slice(&1u64.to_le_bytes());
        big_key.push(0); // Local
        big_key.push(1); // GetItem
        big_key.extend_from_slice(&((MAX_IPC_STORAGE_KEY_BYTES as u32) + 1).to_le_bytes());
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type: MSG_STORAGE_REQUEST,
                payload: big_key,
            }),
            Err(IpcError::StringTooLong { .. })
        ));

        let mut big_val = Vec::new();
        big_val.extend_from_slice(&1u64.to_le_bytes());
        big_val.extend_from_slice(&1u64.to_le_bytes());
        big_val.extend_from_slice(&1u64.to_le_bytes());
        big_val.push(0); // Local
        big_val.push(2); // SetItem
        write_str(&mut big_val, "k");
        big_val.extend_from_slice(&((MAX_IPC_STORAGE_VALUE_BYTES as u32) + 1).to_le_bytes());
        assert!(matches!(
            decode_renderer_message(&RawFrame {
                msg_type: MSG_STORAGE_REQUEST,
                payload: big_val,
            }),
            Err(IpcError::StringTooLong { .. })
        ));

        let mut bad_status = Vec::new();
        bad_status.extend_from_slice(&1u64.to_le_bytes());
        bad_status.extend_from_slice(&1u64.to_le_bytes());
        bad_status.extend_from_slice(&1u64.to_le_bytes());
        bad_status.push(9);
        bad_status.push(0);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_STORAGE_RESPONSE,
                payload: bad_status,
            }),
            Err(IpcError::InvalidStorageMessage(_))
        ));

        let mut bad_value = Vec::new();
        bad_value.extend_from_slice(&1u64.to_le_bytes());
        bad_value.extend_from_slice(&1u64.to_le_bytes());
        bad_value.extend_from_slice(&1u64.to_le_bytes());
        bad_value.push(0);
        bad_value.push(9);
        assert!(matches!(
            decode_broker_message(&RawFrame {
                msg_type: MSG_STORAGE_RESPONSE,
                payload: bad_value,
            }),
            Err(IpcError::InvalidStorageMessage(_))
        ));
    }

    #[test]
    fn timed_frame_writer_succeeds_and_times_out_when_blocked() {
        use std::sync::{Arc, Condvar, Mutex};

        #[derive(Clone, Default)]
        struct SharedSink {
            bytes: Arc<Mutex<Vec<u8>>>,
        }

        impl Write for SharedSink {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.bytes.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let sink = SharedSink::default();
        let mut writer = TimedFrameWriter::spawn(sink.clone());
        writer
            .write_frame_timeout(MSG_PING, b"12345678", Duration::from_secs(2))
            .expect("normal write should succeed");
        let written = sink.bytes.lock().unwrap().clone();
        let frame = read_raw_frame(&mut written.as_slice()).unwrap();
        assert_eq!(frame.msg_type, MSG_PING);
        assert_eq!(frame.payload, b"12345678");

        struct BlockingWriter {
            release: Arc<(Mutex<bool>, Condvar)>,
        }

        impl Write for BlockingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                let (lock, cv) = &*self.release;
                let mut done = lock.lock().unwrap();
                while !*done {
                    done = cv.wait(done).unwrap();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let release = Arc::new((Mutex::new(false), Condvar::new()));
        let mut blocked = TimedFrameWriter::spawn(BlockingWriter {
            release: release.clone(),
        });
        let err = blocked
            .write_frame_timeout(MSG_PING, b"12345678", Duration::from_millis(80))
            .expect_err("blocked write must time out");
        assert!(matches!(err, IpcError::TimedOut(_)));

        let after_fault = blocked
            .write_frame_timeout(MSG_PING, b"12345678", Duration::from_millis(80))
            .expect_err("faulted writer must refuse subsequent writes");
        assert!(matches!(after_fault, IpcError::BrokenPipe(_)));

        let (lock, cv) = &*release;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
}
