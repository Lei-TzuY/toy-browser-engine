//! Strict versioned binary IPC protocol between the trusted Browser (Broker)
//! process and confined Renderer worker processes.
//!
//! Security invariants enforced at deserialization time:
//! - Explicit magic (`TBIP`) and protocol version check (currently `9`).
//! - Separate control-frame (`4 MiB`) and framebuffer (`16 MiB`) size caps
//!   validated *before* buffer allocation.
//! - `checked_mul` verification of viewport dimensions against `rgba_pixels.len()`.
//! - Strict message-type allowlists rejecting Broker-only or reserved/privileged
//!   opcodes (`>= 0xFF00`) with [`IpcError::UnauthorizedMessage`].
//! - Trailing-byte and UTF-8 validation on every decoded payload.
//! - Wall-clock timeout enforcement via [`TimedFrameReader`] so a hung or
//!   malicious worker cannot deadlock the Broker.

use std::fmt;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::forms::SubmissionMethod;

/// Magic header identifying every Toy Browser IPC frame.
pub const IPC_MAGIC: [u8; 4] = *b"TBIP";
/// Current wire format version.
pub const IPC_PROTOCOL_VERSION: u16 = 9;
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

pub const MSG_PONG: u16 = 0x0011;
pub const MSG_REQUEST_SUBRESOURCE: u16 = 0x0012;
pub const MSG_RENDER_RESULT: u16 = 0x0013;
pub const MSG_ERROR: u16 = 0x0014;
pub const MSG_SHUTDOWN_ACK: u16 = 0x0015;
pub const MSG_NAVIGATION_REQUEST: u16 = 0x0016;
pub const MSG_FORM_SUBMISSION: u16 = 0x0017;
pub const MSG_CLIPBOARD_REQUEST: u16 = 0x0018;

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
        MSG_SHUTDOWN => BrokerToRenderer::Shutdown,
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
        MSG_SHUTDOWN_ACK => RendererToBroker::ShutdownAck,
        MSG_PING
        | MSG_RENDER_DOCUMENT
        | MSG_SUBRESOURCE_RESPONSE
        | MSG_SUBRESOURCE_DENIED
        | MSG_SHUTDOWN
        | MSG_CLIPBOARD_RESPONSE => return Err(IpcError::UnauthorizedMessage(frame.msg_type)),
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
        let priv_op = [b'T', b'B', b'I', b'P', 8, 0, 0x01, 0xFF, 0, 0, 0, 0];
        assert!(matches!(
            read_raw_frame(&mut priv_op.as_slice()),
            Err(IpcError::UnauthorizedMessage(0xFF01))
        ));

        // Oversized control payload 0xFFFF_FFFF rejected BEFORE allocation
        let huge = [
            b'T', b'B', b'I', b'P', 8, 0, 0x14, 0, 0xFF, 0xFF, 0xFF, 0xFF,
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
}
