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
use crate::document::UA_STYLESHEET;
use crate::dom::{Node, NodeType};
use crate::html::parse_html;
use crate::ipc::{
    checked_rgba_len, decode_broker_message, encode_hex, read_raw_frame, send_renderer_message,
    BrokerToRenderer, IpcError, RendererToBroker,
};
use crate::layout::layout_tree;
use crate::paint::paint;
use crate::sandbox::{apply_worker_lockdown_at_startup, ConfinementReport};
use crate::style::{style_tree_full, InteractionState};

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

fn collect_inline_styles(node: &Node, out: &mut Vec<String>) {
    if let NodeType::Element(element) = &node.node_type {
        if element.tag_name.eq_ignore_ascii_case("style") {
            let css: String = node
                .children
                .iter()
                .filter_map(|child| match &child.node_type {
                    NodeType::Text(t) => Some(t.as_str()),
                    _ => None,
                })
                .collect();
            out.push(css);
            return;
        }
    }
    for child in &node.children {
        collect_inline_styles(child, out);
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
    let dom = parse_html(html);
    let mut stylesheet = parse_css(UA_STYLESHEET);
    let mut inline_blocks = Vec::new();
    collect_inline_styles(&dom, &mut inline_blocks);
    for block in inline_blocks {
        let parsed = parse_css(&block);
        stylesheet.rules.extend(parsed.rules);
        stylesheet.keyframes.extend(parsed.keyframes);
    }
    if !css.trim().is_empty() {
        let extra = parse_css(css);
        stylesheet.rules.extend(extra.rules);
        stylesheet.keyframes.extend(extra.keyframes);
    }
    let styled = style_tree_full(&dom, &stylesheet, width as f32, &InteractionState::default());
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document::PointerState;
    use crate::net::{DefaultLoader, Url};

    #[test]
    fn render_document_ipc_applies_ua_and_inline_style_blocks() {
        let html = concat!(
            "<!doctype html><html><head><title>Hidden Title</title>",
            "<style>body{margin:0;background:#ffffff;color:#111111;}",
            ".box{width:120px;height:40px;background:#2b6cb0;color:#ffffff;}</style>",
            "</head><body><div class=\"box\">Parity</div></body></html>"
        );
        let worker_out = render_document_ipc(1, html, "", 320, 200, true);
        let (worker_rgba, worker_hash) = match worker_out {
            RendererToBroker::RenderResult {
                rgba_pixels,
                sha256_hex,
                ..
            } => (rgba_pixels, sha256_hex),
            other => panic!("expected RenderResult, got {other:?}"),
        };

        let url = Url::parse("memory://parity/index.html").unwrap();
        let doc = crate::document::Document::from_html(html, &url, &DefaultLoader::new());
        let doc_pixels = doc.render(320, 200, 0.0, &PointerState::default()).to_u32_buffer();
        let doc_rgba = u32_pixels_to_rgba(&doc_pixels);
        assert_eq!(worker_rgba, doc_rgba, "worker RGBA should match Document::render on inline HTML+CSS");

        let unstyled = render_document_ipc(
            1,
            "<!doctype html><html><head><title>Hidden Title</title></head><body><div class=\"box\">Parity</div></body></html>",
            "",
            320,
            200,
            true,
        );
        let unstyled_hash = match unstyled {
            RendererToBroker::RenderResult { sha256_hex, .. } => sha256_hex,
            other => panic!("expected RenderResult, got {other:?}"),
        };
        assert_ne!(worker_hash, unstyled_hash, "inline <style> rules must affect rendered pixels");
    }
}
