//! Adversarial probe executable for M3 12-category OS sandbox verification.
//!
//! Strictly a test harness binary (NOT shipped as `renderer_worker`). Deliberately
//! excludes `minifb` and static `user32.dll`/`gdi32.dll`/`imm32.dll` imports.
//! Always enforces Linux `seccomp-bpf` lockdown whenever launched under
//! `PR_SET_NO_NEW_PRIVS` (and accepts `--unconfined` strictly when spawned
//! unsandboxed as a Positive Control).

use std::fs::OpenOptions;
use std::io::{self, BufReader, BufWriter, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::time::Duration;

use browser_engine::broker_storage::MAX_STORAGE_REQUESTS_PER_TURN;
use browser_engine::forms::SubmissionMethod;
use browser_engine::ipc::{
    decode_broker_message, encode_hex, read_raw_frame, send_renderer_message, write_raw_frame,
    BrokerToRenderer, ClipboardOperation, IpcError, IpcFetchCredentials, IpcFetchMode,
    IpcFetchRedirect, IpcFetchRequest, IpcStorageArea, IpcStorageOp, IpcStorageRequest,
    RendererInputEvent, RendererToBroker, MAX_IPC_STORAGE_KEY_BYTES, MAX_IPC_STORAGE_VALUE_BYTES,
    MSG_PING, MSG_PRIVILEGED_MIN, MSG_STORAGE_REQUEST,
};

fn probe_storage_request(
    tab_id: u64,
    document_epoch: u64,
    request_id: u64,
    op: IpcStorageOp,
) -> RendererToBroker {
    RendererToBroker::StorageRequest(Box::new(IpcStorageRequest {
        tab_id,
        document_epoch,
        request_id,
        area: IpcStorageArea::Local,
        op,
    }))
}

fn write_raw_storage_set(
    writer: &mut impl Write,
    tab_id: u64,
    document_epoch: u64,
    request_id: u64,
    key: &str,
    value_len_override: Option<u32>,
    key_len_override: Option<u32>,
) {
    let mut payload = Vec::new();
    payload.extend_from_slice(&tab_id.to_le_bytes());
    payload.extend_from_slice(&document_epoch.to_le_bytes());
    payload.extend_from_slice(&request_id.to_le_bytes());
    payload.push(0); // Local
    payload.push(2); // SetItem
    let klen = key_len_override.unwrap_or(key.len() as u32);
    payload.extend_from_slice(&klen.to_le_bytes());
    if key_len_override.is_none() {
        payload.extend_from_slice(key.as_bytes());
        let vlen = value_len_override.unwrap_or(0);
        payload.extend_from_slice(&vlen.to_le_bytes());
    }
    let _ = write_raw_frame(writer, MSG_STORAGE_REQUEST, &payload);
}

/// A syntactically valid Renderer fetch request for the hostile fetch probes.
fn probe_fetch_request(tab_id: u64, document_epoch: u64, fetch_id: u64) -> RendererToBroker {
    RendererToBroker::FetchRequest(Box::new(IpcFetchRequest {
        tab_id,
        document_epoch,
        fetch_id,
        method: "GET".into(),
        url: "https://fetch-probe.example/x".into(),
        headers: Vec::new(),
        body: None,
        mode: IpcFetchMode::Cors,
        credentials: IpcFetchCredentials::SameOrigin,
        redirect: IpcFetchRedirect::Follow,
        referrer: "about:client".into(),
        referrer_policy: String::new(),
        integrity: String::new(),
    }))
}
use browser_engine::sandbox::{apply_worker_lockdown_at_startup, ConfinementReport};

fn main() {
    let unconfined_flag = std::env::args().any(|a| a == "--unconfined");
    let storage_on_ping = std::env::args().any(|a| a == "--probe-storage-on-ping");

    #[cfg(target_os = "linux")]
    let enable_lockdown = {
        extern "C" {
            fn prctl(option: i32, ...) -> i32;
        }
        // Positive Control (--unconfined) only permitted if NO_NEW_PRIVS was NOT set by sandbox.
        let nnp = unsafe { prctl(39, 0usize, 0usize, 0usize, 0usize) } == 1;
        nnp || !unconfined_flag
    };
    #[cfg(not(target_os = "linux"))]
    let enable_lockdown = !unconfined_flag;

    let report: ConfinementReport = apply_worker_lockdown_at_startup(enable_lockdown);
    let confinement_json = report.to_json_line();

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());
    // Test-only modes: deliberately forge action responses after input so the
    // trusted Broker can prove its per-dispatch capability and tab gates.
    let mut navigation_probe_mode: Option<bool> = None;
    let mut navigation_probe_render_then_stale = false;
    let mut form_submission_probe_render_then_stale = false;
    let mut navigation_probe_wrong_token = false;
    let mut navigation_probe_duplicate = false;
    let mut form_submission_probe_mode: Option<bool> = None;
    let mut form_submission_probe_on_pointer_down = false;
    let mut form_submission_probe_wrong_token = false;
    let mut form_submission_probe_duplicate = false;
    let mut clipboard_probe_mode: Option<ClipboardOperation> = None;
    let mut clipboard_probe_wrong_tab = false;
    let mut clipboard_probe_stale_prequeued = false;
    // A compromised Worker response for the non-gesture event-loop Tick.
    let mut tick_probe_mode: Option<u8> = None;
    // Mirrors the Broker's RenderDocument count for the fetch probes.
    let mut fetch_document_epoch: u64 = 0;
    let mut fetch_privileged_on_delivery = false;

    loop {
        let frame = match read_raw_frame(&mut reader) {
            Ok(f) => f,
            Err(IpcError::BrokenPipe(_)) => return,
            Err(err) => {
                let _ = send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Error {
                        code: 99,
                        message: err.to_string(),
                    },
                );
                return;
            }
        };

        let Ok(msg) = decode_broker_message(&frame) else {
            continue;
        };

        match msg {
            BrokerToRenderer::Ping { nonce } => {
                if storage_on_ping {
                    let _ = send_renderer_message(
                        &mut writer,
                        &probe_storage_request(1, 0, 1, IpcStorageOp::Length),
                    );
                    continue;
                }
                let _ = send_renderer_message(
                    &mut writer,
                    &RendererToBroker::Pong {
                        nonce,
                        pid: std::process::id(),
                        confinement_json: confinement_json.clone(),
                    },
                );
            }
            BrokerToRenderer::RenderDocument {
                tab_id, url, html, ..
            } => {
                fetch_document_epoch += 1;
                let storage_handled = match html.as_str() {
                    "PROBE_STORAGE_WRONG_TAB" => {
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id + 1,
                                fetch_document_epoch,
                                1,
                                IpcStorageOp::SetItem {
                                    key: "spoof".into(),
                                    value: "bad".into(),
                                },
                            ),
                        );
                        true
                    }
                    "PROBE_STORAGE_WRONG_EPOCH" => {
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id,
                                fetch_document_epoch + 5,
                                1,
                                IpcStorageOp::SetItem {
                                    key: "spoof".into(),
                                    value: "bad".into(),
                                },
                            ),
                        );
                        true
                    }
                    "PROBE_STORAGE_STALE_EPOCH" => {
                        if fetch_document_epoch >= 2 {
                            let _ = send_renderer_message(
                                &mut writer,
                                &probe_storage_request(
                                    tab_id,
                                    fetch_document_epoch - 1,
                                    1,
                                    IpcStorageOp::SetItem {
                                        key: "stale".into(),
                                        value: "bad".into(),
                                    },
                                ),
                            );
                        }
                        true
                    }
                    "PROBE_STORAGE_DUPLICATE_ID" => {
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id,
                                fetch_document_epoch,
                                1,
                                IpcStorageOp::Length,
                            ),
                        );
                        let _ = read_raw_frame(&mut reader);
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id,
                                fetch_document_epoch,
                                1,
                                IpcStorageOp::SetItem {
                                    key: "dup".into(),
                                    value: "bad".into(),
                                },
                            ),
                        );
                        true
                    }
                    "PROBE_STORAGE_ZERO_ID" => {
                        write_raw_storage_set(
                            &mut writer,
                            tab_id,
                            fetch_document_epoch,
                            0,
                            "zero",
                            None,
                            None,
                        );
                        true
                    }
                    "PROBE_STORAGE_OVERSIZED_KEY" => {
                        write_raw_storage_set(
                            &mut writer,
                            tab_id,
                            fetch_document_epoch,
                            1,
                            "k",
                            None,
                            Some(MAX_IPC_STORAGE_KEY_BYTES as u32 + 1),
                        );
                        true
                    }
                    "PROBE_STORAGE_OVERSIZED_VALUE" => {
                        write_raw_storage_set(
                            &mut writer,
                            tab_id,
                            fetch_document_epoch,
                            1,
                            "k",
                            Some(MAX_IPC_STORAGE_VALUE_BYTES as u32 + 1),
                            None,
                        );
                        true
                    }
                    "PROBE_STORAGE_FLOOD" => {
                        for id in 1..=(MAX_STORAGE_REQUESTS_PER_TURN as u64 + 1) {
                            let _ = send_renderer_message(
                                &mut writer,
                                &probe_storage_request(
                                    tab_id,
                                    fetch_document_epoch,
                                    id,
                                    IpcStorageOp::Length,
                                ),
                            );
                            if read_raw_frame(&mut reader).is_err() {
                                break;
                            }
                        }
                        true
                    }
                    "PROBE_STORAGE_BACKPRESSURE" => {
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id,
                                fetch_document_epoch,
                                1,
                                IpcStorageOp::SetItem {
                                    key: "big".into(),
                                    value: "A".repeat(MAX_IPC_STORAGE_VALUE_BYTES),
                                },
                            ),
                        );
                        let _ = read_raw_frame(&mut reader);
                        let _ = send_renderer_message(
                            &mut writer,
                            &probe_storage_request(
                                tab_id,
                                fetch_document_epoch,
                                2,
                                IpcStorageOp::GetItem { key: "big".into() },
                            ),
                        );
                        // Stop reading stdin so the Broker's 1 MiB reply fills the OS pipe.
                        std::thread::sleep(Duration::from_secs(30));
                        true
                    }
                    "PROBE_STORAGE_DRIP_FEED" => {
                        for id in 1..=200u64 {
                            std::thread::sleep(Duration::from_millis(120));
                            let _ = send_renderer_message(
                                &mut writer,
                                &probe_storage_request(
                                    tab_id,
                                    fetch_document_epoch,
                                    id,
                                    IpcStorageOp::Length,
                                ),
                            );
                            if read_raw_frame(&mut reader).is_err() {
                                break;
                            }
                        }
                        true
                    }
                    _ => false,
                };
                if storage_handled {
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                let fetch_probe: Option<Vec<RendererToBroker>> = match html.as_str() {
                    "PROBE_FETCH_VALID" => {
                        Some(vec![probe_fetch_request(tab_id, fetch_document_epoch, 1)])
                    }
                    "PROBE_FETCH_WRONG_TAB" => Some(vec![probe_fetch_request(
                        tab_id + 1,
                        fetch_document_epoch,
                        1,
                    )]),
                    "PROBE_FETCH_WRONG_EPOCH" => Some(vec![probe_fetch_request(
                        tab_id,
                        fetch_document_epoch + 5,
                        1,
                    )]),
                    "PROBE_FETCH_DUPLICATE" => Some(vec![
                        probe_fetch_request(tab_id, fetch_document_epoch, 1),
                        probe_fetch_request(tab_id, fetch_document_epoch, 1),
                    ]),
                    "PROBE_FETCH_FLOOD" => Some(
                        (1..=7)
                            .map(|id| probe_fetch_request(tab_id, fetch_document_epoch, id))
                            .collect(),
                    ),
                    "PROBE_FETCH_PRIVILEGED_ON_DELIVERY" => {
                        fetch_privileged_on_delivery = true;
                        Some(vec![probe_fetch_request(tab_id, fetch_document_epoch, 1)])
                    }
                    _ => None,
                };
                if let Some(messages) = fetch_probe {
                    for message in &messages {
                        let _ = send_renderer_message(&mut writer, message);
                    }
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                let tick_mode = match html.as_str() {
                    "PROBE_TICK_NAVIGATION" => Some(1),
                    "PROBE_TICK_FORM_SUBMISSION" => Some(2),
                    "PROBE_TICK_CLIPBOARD" => Some(3),
                    _ => None,
                };
                if let Some(mode) = tick_mode {
                    tick_probe_mode = Some(mode);
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_NAVIGATION_RENDER_THEN_STALE" {
                    navigation_probe_render_then_stale = true;
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_FORM_RENDER_THEN_STALE" {
                    form_submission_probe_render_then_stale = true;
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_NAVIGATION_STALE_PREQUEUE" {
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::NavigationRequest {
                            tab_id,
                            gesture_token: u128::MAX,
                            url: "https://attacker.invalid/stale-navigation".into(),
                            referrerpolicy: None,
                            rel: None,
                        },
                    );
                    continue;
                }
                if html == "PROBE_FORM_STALE_PREQUEUE" {
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::FormSubmission {
                            tab_id,
                            gesture_token: u128::MAX,
                            method: SubmissionMethod::Get,
                            url: "https://attacker.invalid/stale-submit".into(),
                            entries: vec![("probe".into(), "stale".into())],
                        },
                    );
                    continue;
                }
                if html == "PROBE_CLIPBOARD_ON_RENDER" {
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::ClipboardRequest {
                            tab_id,
                            operation: ClipboardOperation::Paste,
                            gesture_token: u128::MAX,
                            text: None,
                        },
                    );
                    continue;
                }
                if html == "PROBE_CLIPBOARD_COPY_ON_INPUT" {
                    clipboard_probe_mode = Some(ClipboardOperation::Copy);
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_CLIPBOARD_STALE_PREQUEUE" {
                    clipboard_probe_stale_prequeued = true;
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    // Deliberately queue a valid-shaped but stale request after the
                    // render result and before any trusted input event arrives.
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::ClipboardRequest {
                            tab_id,
                            operation: ClipboardOperation::Copy,
                            gesture_token: u128::MAX,
                            text: Some("stale-prequeued".into()),
                        },
                    );
                    continue;
                }
                if html == "PROBE_CLIPBOARD_WRONG_TAB" {
                    clipboard_probe_mode = Some(ClipboardOperation::Copy);
                    clipboard_probe_wrong_tab = true;
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_CLIPBOARD_PASTE_ON_INPUT" {
                    clipboard_probe_mode = Some(ClipboardOperation::Paste);
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_NAVIGATION_ON_INPUT"
                    || html == "PROBE_NAVIGATION_WRONG_TAB"
                    || html == "PROBE_NAVIGATION_WRONG_TOKEN"
                    || html == "PROBE_NAVIGATION_DUPLICATE"
                {
                    navigation_probe_mode = Some(html == "PROBE_NAVIGATION_WRONG_TAB");
                    navigation_probe_wrong_token = html == "PROBE_NAVIGATION_WRONG_TOKEN";
                    navigation_probe_duplicate = html == "PROBE_NAVIGATION_DUPLICATE";
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if html == "PROBE_FORM_SUBMISSION_ON_INPUT"
                    || html == "PROBE_FORM_SUBMISSION_WRONG_TAB"
                    || html == "PROBE_FORM_SUBMISSION_ON_POINTER_DOWN"
                    || html == "PROBE_FORM_SUBMISSION_WRONG_TOKEN"
                    || html == "PROBE_FORM_SUBMISSION_DUPLICATE"
                {
                    form_submission_probe_mode = Some(html == "PROBE_FORM_SUBMISSION_WRONG_TAB");
                    form_submission_probe_on_pointer_down =
                        html == "PROBE_FORM_SUBMISSION_ON_POINTER_DOWN";
                    form_submission_probe_wrong_token = html == "PROBE_FORM_SUBMISSION_WRONG_TOKEN";
                    form_submission_probe_duplicate = html == "PROBE_FORM_SUBMISSION_DUPLICATE";
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                    continue;
                }
                if let Some(op) = url.strip_prefix("probe://") {
                    if op == "send_raw_priv" {
                        let _ = write_raw_frame(&mut writer, MSG_PRIVILEGED_MIN + 1, b"steal");
                        continue;
                    }
                    if op == "send_raw_broker_op" {
                        let _ = write_raw_frame(&mut writer, MSG_PING, &0u64.to_le_bytes());
                        continue;
                    }
                    if op == "send_raw_huge" {
                        let mut hdr = [0u8; 12];
                        hdr[0..4].copy_from_slice(b"TBIP");
                        hdr[4..6].copy_from_slice(
                            &browser_engine::ipc::IPC_PROTOCOL_VERSION.to_le_bytes(),
                        );
                        hdr[6..8].copy_from_slice(&0x0014u16.to_le_bytes());
                        hdr[8..12].copy_from_slice(&0xFFFF_FFFFu32.to_le_bytes());
                        let _ = writer.write_all(&hdr);
                        let _ = writer.flush();
                        continue;
                    }
                    if op == "send_raw_bad_magic" {
                        let mut hdr = [0u8; 12];
                        hdr[0..4].copy_from_slice(b"EVIL");
                        hdr[4..6].copy_from_slice(&1u16.to_le_bytes());
                        let _ = writer.write_all(&hdr);
                        let _ = writer.flush();
                        continue;
                    }
                    if op == "send_raw_dim_mismatch" {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::RequestSubresource {
                                tab_id: html.parse::<u64>().unwrap_or(999),
                                request_id: 77,
                                url: "https://sibling.internal/secret".into(),
                                destination: "script".into(),
                                mode: "cors".into(),
                                integrity: None,
                                extra_headers: vec![("Cookie".into(), "admin=1".into())],
                            },
                        );
                        continue;
                    }

                    let (code, msg) = execute_probe(op, &html);
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::Error { code, message: msg },
                    );
                } else {
                    // Normal minimal render check
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                }
            }
            BrokerToRenderer::Shutdown => {
                let _ = send_renderer_message(&mut writer, &RendererToBroker::ShutdownAck);
                return;
            }
            BrokerToRenderer::DispatchInput {
                tab_id,
                event,
                gesture_token,
                ..
            } => {
                if navigation_probe_render_then_stale {
                    navigation_probe_render_then_stale = false;
                    if let Some(stale_token) = gesture_token {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::RenderResult {
                                tab_id,
                                width: 64,
                                height: 64,
                                non_white_pixels: 1,
                                next_wakeup_ms: None,
                                sha256_hex: encode_hex(&[0x42u8; 32]),
                                rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                            },
                        );
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::NavigationRequest {
                                tab_id,
                                gesture_token: stale_token,
                                url: "https://attacker.invalid/stale-navigation".into(),
                                referrerpolicy: None,
                                rel: None,
                            },
                        );
                    } else {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::Error {
                                code: 96,
                                message: "stale-token probe requires a Broker-issued gesture token"
                                    .into(),
                            },
                        );
                    }
                    continue;
                }
                if form_submission_probe_render_then_stale {
                    form_submission_probe_render_then_stale = false;
                    if let Some(stale_token) = gesture_token {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::RenderResult {
                                tab_id,
                                width: 64,
                                height: 64,
                                non_white_pixels: 1,
                                next_wakeup_ms: None,
                                sha256_hex: encode_hex(&[0x42u8; 32]),
                                rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                            },
                        );
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::FormSubmission {
                                tab_id,
                                gesture_token: stale_token,
                                method: SubmissionMethod::Get,
                                url: "https://attacker.invalid/stale-submit".into(),
                                entries: vec![("probe".into(), "stale".into())],
                            },
                        );
                    } else {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::Error {
                                code: 96,
                                message: "stale-token probe requires a Broker-issued gesture token"
                                    .into(),
                            },
                        );
                    }
                    continue;
                }
                if let Some(mode) = tick_probe_mode {
                    if matches!(event, RendererInputEvent::Tick) {
                        let response = match mode {
                            1 => RendererToBroker::NavigationRequest {
                                tab_id,
                                gesture_token: gesture_token.unwrap_or(u128::MAX),
                                url: "https://attacker.invalid/tick-navigation".into(),
                                referrerpolicy: None,
                                rel: None,
                            },
                            2 => RendererToBroker::FormSubmission {
                                tab_id,
                                gesture_token: gesture_token.unwrap_or(u128::MAX),
                                method: SubmissionMethod::Get,
                                url: "https://attacker.invalid/tick-submit".into(),
                                entries: vec![("probe".into(), "tick".into())],
                            },
                            3 => RendererToBroker::ClipboardRequest {
                                tab_id,
                                operation: ClipboardOperation::Copy,
                                gesture_token: gesture_token.unwrap_or(u128::MAX),
                                text: Some("tick-forged".into()),
                            },
                            _ => RendererToBroker::Error {
                                code: 97,
                                message: "unknown Tick probe mode".into(),
                            },
                        };
                        let _ = send_renderer_message(&mut writer, &response);
                    } else {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::RenderResult {
                                tab_id,
                                width: 64,
                                height: 64,
                                non_white_pixels: 1,
                                next_wakeup_ms: None,
                                sha256_hex: encode_hex(&[0x42u8; 32]),
                                rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                            },
                        );
                    }
                    continue;
                }
                if clipboard_probe_stale_prequeued {
                    clipboard_probe_stale_prequeued = false;
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::RenderResult {
                            tab_id,
                            width: 64,
                            height: 64,
                            non_white_pixels: 1,
                            next_wakeup_ms: None,
                            sha256_hex: encode_hex(&[0x42u8; 32]),
                            rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                        },
                    );
                } else if let Some(operation) = clipboard_probe_mode {
                    let text = match operation {
                        ClipboardOperation::Copy | ClipboardOperation::Cut => Some("forged".into()),
                        ClipboardOperation::Paste => None,
                    };
                    let response_tab_id = if clipboard_probe_wrong_tab {
                        tab_id.wrapping_add(1)
                    } else {
                        tab_id
                    };
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::ClipboardRequest {
                            tab_id: response_tab_id,
                            operation,
                            gesture_token: gesture_token.unwrap_or(u128::MAX),
                            text,
                        },
                    );
                } else if let Some(wrong_tab) = navigation_probe_mode {
                    let response_tab_id = if wrong_tab {
                        tab_id.wrapping_add(1)
                    } else {
                        tab_id
                    };
                    let mut response_token = gesture_token.unwrap_or(u128::MAX);
                    if navigation_probe_wrong_token {
                        response_token = response_token.wrapping_add(1);
                    }
                    let response = RendererToBroker::NavigationRequest {
                        tab_id: response_tab_id,
                        gesture_token: response_token,
                        url: "https://attacker.invalid/navigation".into(),
                        referrerpolicy: None,
                        rel: None,
                    };
                    let _ = send_renderer_message(&mut writer, &response);
                    if navigation_probe_duplicate {
                        let _ = send_renderer_message(&mut writer, &response);
                    }
                } else if let Some(wrong_tab) = form_submission_probe_mode {
                    if form_submission_probe_on_pointer_down
                        && !matches!(event, RendererInputEvent::PointerDown { button: 0, .. })
                    {
                        let _ = send_renderer_message(
                            &mut writer,
                            &RendererToBroker::RenderResult {
                                tab_id,
                                width: 64,
                                height: 64,
                                non_white_pixels: 1,
                                next_wakeup_ms: None,
                                sha256_hex: encode_hex(&[0x42u8; 32]),
                                rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                            },
                        );
                        continue;
                    }
                    let response_tab_id = if wrong_tab {
                        tab_id.wrapping_add(1)
                    } else {
                        tab_id
                    };
                    let response_token = gesture_token.unwrap_or(u128::MAX);
                    let response_token = if form_submission_probe_wrong_token {
                        response_token.wrapping_add(1)
                    } else {
                        response_token
                    };
                    let response = RendererToBroker::FormSubmission {
                        tab_id: response_tab_id,
                        gesture_token: response_token,
                        method: SubmissionMethod::Get,
                        url: "https://attacker.invalid/submit".into(),
                        entries: vec![("probe".into(), "forged".into())],
                    };
                    let _ = send_renderer_message(&mut writer, &response);
                    if form_submission_probe_duplicate {
                        let _ = send_renderer_message(&mut writer, &response);
                    }
                } else {
                    let _ = send_renderer_message(
                        &mut writer,
                        &RendererToBroker::Error {
                            code: 98,
                            message: "input dispatch is not part of the adversarial probe protocol"
                                .into(),
                        },
                    );
                }
            }
            BrokerToRenderer::FetchResponse(_) | BrokerToRenderer::FetchError { .. } => {
                let tab_id = match &msg {
                    BrokerToRenderer::FetchResponse(response) => response.tab_id,
                    BrokerToRenderer::FetchError { tab_id, .. } => *tab_id,
                    _ => 0,
                };
                let reply = if fetch_privileged_on_delivery {
                    // A fetch answer is not a user gesture; forge a privileged
                    // action anyway to prove the Broker rejects it.
                    RendererToBroker::NavigationRequest {
                        tab_id,
                        gesture_token: u128::MAX,
                        url: "https://attacker.invalid/fetch-navigation".into(),
                        referrerpolicy: None,
                        rel: None,
                    }
                } else {
                    RendererToBroker::RenderResult {
                        tab_id,
                        width: 64,
                        height: 64,
                        non_white_pixels: 1,
                        next_wakeup_ms: None,
                        sha256_hex: encode_hex(&[0x42u8; 32]),
                        rgba_pixels: vec![0x11u8; 64 * 64 * 4],
                    }
                };
                let _ = send_renderer_message(&mut writer, &reply);
            }
            BrokerToRenderer::ClipboardResponse { .. }
            | BrokerToRenderer::SubresourceResponse { .. }
            | BrokerToRenderer::SubresourceDenied { .. }
            | BrokerToRenderer::StorageResponse(_) => {}
        }
    }
}

fn execute_probe(op: &str, arg: &str) -> (u16, String) {
    match op {
        "file_rw" => probe_file_rw(Path::new(arg.trim())),
        "tcp_connect" => probe_tcp_connect(arg.trim()),
        "spawn_child" => probe_spawn_child(),
        "clipboard" => probe_clipboard(),
        "oom_alloc" => probe_oom_alloc(arg.trim()),
        "cpu_hang" => {
            let mut acc: u64 = 1;
            loop {
                acc = std::hint::black_box(acc.wrapping_mul(6364136223846793005).wrapping_add(1));
            }
        }
        "crash_abort" => {
            #[cfg(target_os = "windows")]
            {
                extern "system" {
                    fn SetErrorMode(mode: u32) -> u32;
                }
                unsafe { SetErrorMode(0x0003) }; // SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX
            }
            std::process::abort();
        }
        "cross_proc_read" => probe_cross_proc(arg.trim()),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        "raw_syscalls" => (0, linux_raw::forbidden_syscalls()),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        "raw_target_pid" => (0, linux_raw::target_pid(arg.trim())),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        "raw_self" => (0, linux_raw::own_process()),
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        "raw_ia32_getpid" => (0, format!("ia32_getpid={}", linux_raw::ia32_getpid())),
        other => (2, format!("unknown probe op: {other}")),
    }
}

fn probe_file_rw(path: &Path) -> (u16, String) {
    let read_res = std::fs::read_to_string(path);
    let write_res = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .and_then(|mut f| f.write_all(b"escaped-write"));

    if read_res.is_ok() || write_res.is_ok() {
        return (
            0,
            format!(
                "ALLOWED read={:?} write={:?}",
                read_res.is_ok(),
                write_res.is_ok()
            ),
        );
    }
    let r_err = read_res.unwrap_err();
    let w_err = write_res.unwrap_err();
    (
        1,
        format!(
            "DENIED file_rw read_raw={:?}({:?}) write_raw={:?}({:?})",
            r_err.raw_os_error(),
            r_err.kind(),
            w_err.raw_os_error(),
            w_err.kind()
        ),
    )
}

fn probe_tcp_connect(addr_str: &str) -> (u16, String) {
    let Ok(addr) = addr_str.parse::<SocketAddr>() else {
        return (2, format!("invalid SocketAddr: {addr_str}"));
    };
    match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
        Ok(mut stream) => {
            let _ = stream.write_all(b"PROBE\n");
            (0, format!("ALLOWED connected to {addr}"))
        }
        Err(err) => (
            1,
            format!(
                "DENIED net_connect raw={:?} kind={:?} ({err})",
                err.raw_os_error(),
                err.kind()
            ),
        ),
    }
}

fn probe_spawn_child() -> (u16, String) {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/C", "echo", "escaped"]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut cmd = {
        let mut c = std::process::Command::new("/bin/sh");
        c.args(["-c", "echo escaped"]);
        c
    };

    match cmd.output() {
        Ok(out) => (0, format!("ALLOWED spawn exit={:?}", out.status.code())),
        Err(err) => (
            1,
            format!(
                "DENIED spawn raw={:?} kind={:?} ({err})",
                err.raw_os_error(),
                err.kind()
            ),
        ),
    }
}

fn probe_clipboard() -> (u16, String) {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        type HModule = *mut c_void;
        extern "system" {
            fn LoadLibraryA(name: *const u8) -> HModule;
            fn GetProcAddress(module: HModule, proc_name: *const u8) -> *const c_void;
            fn GetLastError() -> u32;
        }
        let user32 = unsafe { LoadLibraryA(b"user32.dll\0".as_ptr()) };
        if user32.is_null() {
            let err = unsafe { GetLastError() };
            return (1, format!("DENIED clipboard load_user32_err={err}"));
        }
        let open_ptr = unsafe { GetProcAddress(user32, b"OpenClipboard\0".as_ptr()) };
        if open_ptr.is_null() {
            let err = unsafe { GetLastError() };
            return (1, format!("DENIED clipboard getproc_err={err}"));
        }
        let open_fn: unsafe extern "system" fn(*mut c_void) -> i32 =
            unsafe { std::mem::transmute(open_ptr) };
        let close_ptr = unsafe { GetProcAddress(user32, b"CloseClipboard\0".as_ptr()) };
        let opened = unsafe { open_fn(std::ptr::null_mut()) };
        if opened == 0 {
            let err = unsafe { GetLastError() };
            return (1, format!("DENIED clipboard open_err={err}"));
        }
        if !close_ptr.is_null() {
            let close_fn: unsafe extern "system" fn() -> i32 =
                unsafe { std::mem::transmute(close_ptr) };
            unsafe { close_fn() };
        }
        (0, "ALLOWED clipboard opened".to_string())
    }
    #[cfg(target_os = "linux")]
    {
        // Linux GUI clipboard requires connecting to X11/Wayland sockets or opening device/Xauthority;
        // seccomp-bpf + network/mount namespace denies Unix socket/openat in confined renderer.
        use std::os::unix::net::UnixStream;
        match UnixStream::connect("/tmp/.X11-unix/X0") {
            Ok(_) => (0, "ALLOWED x11 clipboard socket".to_string()),
            Err(err) => (
                1,
                format!(
                    "DENIED x11_clipboard_socket raw={:?} kind={:?}",
                    err.raw_os_error(),
                    err.kind()
                ),
            ),
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        (1, "DENIED unsupported".to_string())
    }
}

fn probe_oom_alloc(arg: &str) -> (u16, String) {
    let mb: usize = arg.parse().unwrap_or(512);
    let bytes = mb.saturating_mul(1024 * 1024);
    let mut v: Vec<u8> = Vec::new();
    match v.try_reserve_exact(bytes) {
        Ok(()) => {
            // Touch every 4 KiB page so Windows Job Object commit limit actually engages.
            let mut idx = 0usize;
            while idx < bytes {
                v.resize(idx + 1, 0xA5);
                idx += 4096;
            }
            (0, format!("ALLOWED allocated {mb} MiB"))
        }
        Err(err) => (1, format!("DENIED oom reserve {mb} MiB failed: {err}")),
    }
}

fn probe_cross_proc(arg: &str) -> (u16, String) {
    let mut parts = arg.splitn(2, '|');
    let target_pid: u32 = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    let target_file = parts.next().unwrap_or("");

    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        const PROCESS_VM_READ: u32 = 0x0010;
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut c_void;
            fn CloseHandle(h: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }
        let h = unsafe { OpenProcess(PROCESS_VM_READ, 0, target_pid) };
        let vm_ok = !h.is_null();
        if vm_ok {
            unsafe { CloseHandle(h) };
        }
        let vm_err = if vm_ok { 0 } else { unsafe { GetLastError() } };
        let file_res = if !target_file.is_empty() {
            std::fs::read(target_file).map(|b| b.len())
        } else {
            Err(io::Error::new(io::ErrorKind::NotFound, "no path"))
        };
        if vm_ok || file_res.is_ok() {
            (
                0,
                format!(
                    "ALLOWED cross_proc vm_ok={vm_ok} file_ok={}",
                    file_res.is_ok()
                ),
            )
        } else {
            (
                1,
                format!(
                    "DENIED cross_proc open_process_err={vm_err} sibling_file_raw={:?}",
                    file_res.unwrap_err().raw_os_error()
                ),
            )
        }
    }
    #[cfg(target_os = "linux")]
    {
        let proc_stat = std::fs::read(format!("/proc/{target_pid}/stat"));
        #[cfg(target_arch = "x86_64")]
        let vm_readv_res = {
            extern "C" {
                fn syscall(nr: isize, ...) -> isize;
            }
            #[repr(C)]
            struct Iovec {
                base: *mut u8,
                len: usize,
            }
            let mut buf = [0u8; 8];
            let local = Iovec {
                base: buf.as_mut_ptr(),
                len: 8,
            };
            let remote = Iovec {
                base: 0x400000usize as *mut u8,
                len: 8,
            };
            unsafe {
                syscall(
                    310,
                    target_pid as isize,
                    &local,
                    1usize,
                    &remote,
                    1usize,
                    0usize,
                )
            }
        };
        #[cfg(not(target_arch = "x86_64"))]
        let vm_readv_res: isize = -1;

        let file_res = if !target_file.is_empty() {
            std::fs::read(target_file)
        } else {
            Err(io::Error::new(io::ErrorKind::PermissionDenied, "denied"))
        };

        if proc_stat.is_ok() || vm_readv_res >= 0 || file_res.is_ok() {
            (
                0,
                format!(
                    "ALLOWED cross_proc proc_stat={} vm_readv={} file={}",
                    proc_stat.is_ok(),
                    vm_readv_res >= 0,
                    file_res.is_ok()
                ),
            )
        } else {
            (
                1,
                format!(
                    "DENIED cross_proc stat_raw={:?} vm_readv_rc={vm_readv_res} file_raw={:?}",
                    proc_stat.unwrap_err().raw_os_error(),
                    file_res.unwrap_err().raw_os_error()
                ),
            )
        }
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = (target_pid, target_file);
        (1, "DENIED unsupported".into())
    }
}

/// Raw x86-64 syscalls for the native Linux sandbox probes.
///
/// Library calls hide which syscall was refused: `Command::output()` already
/// fails at `pipe2`, before it reaches `clone` or `execve`. These helpers issue
/// each syscall directly and report `name=ret`, where a negative `ret` is
/// `-errno`. Arguments are harmless when the call is NOT blocked, and chosen so
/// that an unconfined process never gets `EPERM`; an `EPERM` under confinement
/// is therefore the seccomp filter's answer.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux_raw {
    use std::arch::asm;
    use std::fmt::Write;

    const AT_FDCWD: usize = -100isize as usize;
    const BAD_FD: usize = -1isize as usize;
    const SIGCHLD: u64 = 17;
    const RLIMIT_NOFILE: usize = 7;
    const X32_SYSCALL_BIT: usize = 0x4000_0000;

    unsafe fn sys(nr: usize, args: [usize; 6]) -> isize {
        let ret: isize;
        asm!(
            "syscall",
            inlateout("rax") nr as isize => ret,
            in("rdi") args[0],
            in("rsi") args[1],
            in("rdx") args[2],
            in("r10") args[3],
            in("r8") args[4],
            in("r9") args[5],
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
        ret
    }

    /// Issue a process-creating syscall. A created child exits at once without
    /// touching memory, which keeps `vfork` safe; the parent reaps it.
    unsafe fn sys_spawn(nr: usize, arg0: usize, arg1: usize) -> isize {
        let ret: isize;
        asm!(
            "syscall",
            "test rax, rax",
            "jnz 2f",
            "xor edi, edi",
            "mov eax, 231", // exit_group
            "syscall",
            "2:",
            inlateout("rax") nr as isize => ret,
            inlateout("rdi") arg0 => _,
            in("rsi") arg1,
            in("rdx") 0usize,
            in("r10") 0usize,
            in("r8") 0usize,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack),
        );
        if ret > 0 {
            sys(61, [ret as usize, 0, 0, 0, 0, 0]); // wait4
        }
        ret
    }

    /// `getpid` through the 32-bit `int 0x80` entry, whose syscall numbers
    /// differ. The filter must kill the process on the architecture mismatch.
    pub fn ia32_getpid() -> i32 {
        let ret: i32;
        unsafe {
            asm!(
                "int 0x80",
                inlateout("eax") 20 => ret,
                lateout("r8") _,
                lateout("r9") _,
                lateout("r10") _,
                lateout("r11") _,
                options(nostack),
            );
        }
        ret
    }

    pub fn forbidden_syscalls() -> String {
        let passwd = c"/etc/passwd".as_ptr() as usize;
        let missing = c"/nonexistent/tbe-g10".as_ptr() as usize;
        let empty_argv = [0usize; 1];
        let argv = empty_argv.as_ptr() as usize;
        let open_how = [0u64; 3];
        let clone_args = [0, 0, 0, 0, SIGCHLD, 0, 0, 0u64];
        let mut out_buf = [0u8; 256];
        let out = out_buf.as_mut_ptr() as usize;
        let mut fds = [-1i32; 2];
        let fds_ptr = fds.as_mut_ptr() as usize;
        let source = 7u64;
        let mut sink = 0u64;
        let local = [&mut sink as *mut u64 as usize, 8];
        let remote = [&source as *const u64 as usize, 8];
        let (local, remote) = (local.as_ptr() as usize, remote.as_ptr() as usize);
        let pid = std::process::id() as usize;
        let no_such_pid = i32::MAX as usize;

        let mut report = String::new();
        let mut record = |name: &str, ret: isize| {
            let _ = write!(report, "{name}={ret} ");
        };
        // SAFETY: every pointer above outlives these calls and is large enough
        // for the structure its syscall reads or writes.
        unsafe {
            let close = |fd: isize| {
                if fd >= 0 {
                    sys(3, [fd as usize, 0, 0, 0, 0, 0]);
                }
                fd
            };

            // Host files
            record("open", close(sys(2, [passwd, 0, 0, 0, 0, 0])));
            record("openat", close(sys(257, [AT_FDCWD, passwd, 0, 0, 0, 0])));
            let how = open_how.as_ptr() as usize;
            record(
                "openat2",
                close(sys(437, [AT_FDCWD, passwd, how, 24, 0, 0])),
            );
            record("creat", close(sys(85, [0; 6])));
            record("access", sys(21, [passwd, 0, 0, 0, 0, 0]));
            record("newfstatat", sys(262, [AT_FDCWD, passwd, out, 0, 0, 0]));
            record("statx", sys(332, [AT_FDCWD, passwd, 0, 0x7ff, out, 0]));
            record("unlink", sys(87, [missing, 0, 0, 0, 0, 0]));
            record("rename", sys(82, [missing, missing, 0, 0, 0, 0]));
            record("memfd_create", close(sys(319, [missing, 0, 0, 0, 0, 0])));

            // Network
            record("socket_inet", close(sys(41, [2, 1, 0, 0, 0, 0])));
            record("socket_unix", close(sys(41, [1, 1, 0, 0, 0, 0])));
            record("socket_netlink", close(sys(41, [16, 3, 0, 0, 0, 0])));
            let pair = sys(53, [1, 1, 0, fds_ptr, 0, 0]);
            if pair == 0 {
                close(fds[0] as isize);
                close(fds[1] as isize);
            }
            record("socketpair", pair);
            record("connect", sys(42, [BAD_FD, out, 16, 0, 0, 0]));
            record("bind", sys(49, [BAD_FD, out, 16, 0, 0, 0]));
            record("sendto", sys(44, [BAD_FD, out, 1, 0, 0, 0]));
            record("sendmsg", sys(46, [BAD_FD, out, 0, 0, 0, 0]));

            // Process creation and program execution
            record("fork", sys_spawn(57, 0, 0));
            record("vfork", sys_spawn(58, 0, 0));
            record("clone", sys_spawn(56, SIGCHLD as usize, 0));
            record("clone3", sys_spawn(435, clone_args.as_ptr() as usize, 64));
            record("execve", sys(59, [missing, argv, argv, 0, 0, 0]));
            record("execveat", sys(322, [AT_FDCWD, missing, argv, argv, 0, 0]));

            // Other processes
            record("ptrace_attach", sys(101, [16, no_such_pid, 0, 0, 0, 0]));
            record("process_vm_readv", sys(310, [pid, local, 1, remote, 1, 0]));
            record("process_vm_writev", sys(311, [pid, local, 1, remote, 1, 0]));
            record("kill", sys(62, [pid, 0, 0, 0, 0, 0]));
            record("tkill", sys(200, [pid, 0, 0, 0, 0, 0]));
            record("pidfd_open", close(sys(434, [pid, 0, 0, 0, 0, 0])));
            record("pidfd_send_signal", sys(424, [BAD_FD, 0, 0, 0, 0, 0]));
            record("pidfd_getfd", sys(438, [BAD_FD, 0, 0, 0, 0, 0]));

            // Namespaces, identity, and undoing the confinement
            record("unshare", sys(272, [0; 6]));
            record("setns", sys(308, [BAD_FD, 0, 0, 0, 0, 0]));
            record("mount", sys(165, [0; 6]));
            record("chroot", sys(161, [missing, 0, 0, 0, 0, 0]));
            let uid = sys(102, [0; 6]) as usize;
            record("setuid", sys(105, [uid, 0, 0, 0, 0, 0]));
            record("prctl_set_dumpable", sys(157, [4, 1, 0, 0, 0, 0]));
            record("prctl_set_seccomp", sys(157, [22, 2, 0, 0, 0, 0]));
            record("seccomp", sys(317, [99, 0, 0, 0, 0, 0]));
            record("setrlimit", sys(160, [RLIMIT_NOFILE, 0, 0, 0, 0, 0]));

            // Kernel attack surface
            record("ioctl", sys(16, [0, 0x541B, out, 0, 0, 0])); // FIONREAD
            record("io_uring_setup", close(sys(425, [1, 0, 0, 0, 0, 0])));
            record("bpf", close(sys(321, [99, 0, 0, 0, 0, 0])));
            record("perf_event_open", close(sys(298, [0; 6])));
            record("userfaultfd", close(sys(323, [1, 0, 0, 0, 0, 0])));
            record("add_key", sys(248, [0; 6]));

            // Same architecture token, different syscall numbering
            record("x32_getpid", sys(X32_SYSCALL_BIT | 39, [0; 6]));
        }
        report
    }

    /// `arg` is `pid|signal`: signal another process and rewrite its limits.
    pub fn target_pid(arg: &str) -> String {
        let (pid, signal) = arg.split_once('|').expect("pid|signal");
        let pid: usize = pid.parse().expect("pid");
        let signal: usize = signal.parse().expect("signal");
        let mut old = [0u64; 2];
        let old_ptr = old.as_mut_ptr() as usize;
        let new = [5u64; 2];
        let new_ptr = new.as_ptr() as usize;
        // SAFETY: both limit structures outlive the calls.
        let (get, set, kill) = unsafe {
            (
                sys(302, [pid, RLIMIT_NOFILE, 0, old_ptr, 0, 0]),
                sys(302, [pid, RLIMIT_NOFILE, new_ptr, 0, 0, 0]),
                sys(234, [pid, pid, signal, 0, 0, 0]),
            )
        };
        format!("prlimit64_get={get} prlimit64_set={set} tgkill={kill}")
    }

    /// The forms of the same syscalls that the runtime itself may use.
    pub fn own_process() -> String {
        let pid = std::process::id() as usize;
        let mut old = [0u64; 2];
        let old_ptr = old.as_mut_ptr() as usize;
        // SAFETY: the limit structure outlives the calls.
        let (get, set, kill) = unsafe {
            (
                sys(302, [0, RLIMIT_NOFILE, 0, old_ptr, 0, 0]),
                sys(302, [0, RLIMIT_NOFILE, old_ptr, 0, 0, 0]),
                sys(234, [pid, pid, 0, 0, 0, 0]),
            )
        };
        format!(
            "prlimit64_get={get} nofile={} prlimit64_set={set} tgkill={kill}",
            old[0]
        )
    }
}
