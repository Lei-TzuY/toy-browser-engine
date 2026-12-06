//! Pure confined Renderer worker runtime (`renderer_worker`).
//!
//! Security boundary:
//! - Links ONLY pure Rust rendering crates and OS stdio/heap primitives.
//!   Does NOT statically import `user32.dll`, `gdi32.dll`, or `imm32.dll`.
//! - Contains ZERO filesystem/network/clipboard/process-spawn probe codepaths.
//! - Preloads the primary font into memory first, then locks down syscalls via
//!   `apply_worker_lockdown_at_startup` before processing the first IPC frame.

use std::io::{self, BufReader, BufWriter};

use sha2::{Digest, Sha256};

use crate::broker::u32_pixels_to_rgba;
use crate::css::parser::parse_css;
use crate::html::parse_html;
use crate::ipc::{
    checked_rgba_len, decode_broker_message, encode_hex, read_raw_frame, send_renderer_message,
    BrokerToRenderer, IpcError, RendererToBroker,
};
use crate::layout::layout_tree;
use crate::paint::paint;
use crate::sandbox::{apply_worker_lockdown_at_startup, ConfinementReport};
use crate::style::style_tree;

/// Run the production confined Renderer event loop over stdin/stdout IPC.
pub fn run_production_renderer_worker() -> io::Result<()> {
    // Warm the primary font BEFORE seccomp locks out openat on Linux.
    crate::text::preload_primary_font();

    let enable_seccomp = std::env::var("TBE_SANDBOX_SECCOMP").as_deref() != Ok("0");
    let confinement: ConfinementReport = apply_worker_lockdown_at_startup(enable_seccomp);
    let confinement_json = confinement.to_json_line();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    loop {
        let frame = match read_raw_frame(&mut reader) {
            Ok(f) => f,
            Err(IpcError::BrokenPipe(_)) => return Ok(()),
            Err(err) => {
                let _ = send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Error {
                        code: 1,
                        message: err.to_string(),
                    },
                );
                return Ok(());
            }
        };

        let msg = match decode_broker_message(&frame) {
            Ok(m) => m,
            Err(err) => {
                let _ = send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Error {
                        code: 2,
                        message: err.to_string(),
                    },
                );
                continue;
            }
        };

        match msg {
            BrokerToRenderer::Ping { nonce } => {
                send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Pong {
                        nonce,
                        pid: std::process::id(),
                        confinement_json: confinement_json.clone(),
                    },
                )
                .map_err(io::Error::from)?;
            }
            BrokerToRenderer::RenderDocument {
                tab_id,
                url: _url,
                html,
                css,
                width,
                height,
                return_pixels,
            } => {
                let reply = render_document_ipc(tab_id, &html, &css, width, height, return_pixels);
                send_renderer_message(&mut writer, &reply).map_err(io::Error::from)?;
            }
            BrokerToRenderer::SubresourceResponse { .. }
            | BrokerToRenderer::SubresourceDenied { .. } => {
                send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Error {
                        code: 3,
                        message: "unexpected unsolicited subresource message".into(),
                    },
                )
                .map_err(io::Error::from)?;
            }
            BrokerToRenderer::Shutdown => {
                let _ = send_renderer_message(&mut writer, &RendererToBroker::ShutdownAck);
                return Ok(());
            }
        }
    }
}

fn render_document_ipc(
    tab_id: u64,
    html: &str,
    css: &str,
    width: u32,
    height: u32,
    return_pixels: bool,
) -> RendererToBroker {
    if let Err(err) = checked_rgba_len(width, height) {
        return RendererToBroker::Error {
            code: 4,
            message: err.to_string(),
        };
    }
    let effective_css = if css.trim().is_empty() {
        "body { background: #ffffff; color: #111111; }"
    } else {
        css
    };
    let dom = parse_html(html);
    let stylesheet = parse_css(effective_css);
    let styled = style_tree(&dom, &stylesheet);
    let layout = layout_tree(&styled, width as f32);
    let canvas = paint(&layout, width as usize, height as usize);
    let pixels = canvas.to_u32_buffer();
    let non_white = pixels
        .iter()
        .filter(|&&px| (px & 0x00FF_FFFF) != 0x00FF_FFFF)
        .count() as u32;
    let rgba = u32_pixels_to_rgba(&pixels);
    let hash = Sha256::digest(&rgba);

    RendererToBroker::RenderResult {
        tab_id,
        width,
        height,
        non_white_pixels: non_white,
        sha256_hex: encode_hex(&hash),
        rgba_pixels: if return_pixels { rgba } else { Vec::new() },
    }
}
