//! M3 12-Category Adversarial Sandbox & Broker Verification Suite
//!
//! Every adversarial category runs explicit **Positive Controls** (unconfined
//! probe / authorized valid request) alongside **Negative Controls** (OS-confined
//! AppContainer/Win32k/Job on Windows; namespaces + NO_NEW_PRIVS + `seccomp-bpf` +
//! `RLIMIT_*` on Linux; Broker confused-deputy validation) and prints live kernel
//! telemetry and OS error codes.

use std::cell::RefCell;
use std::fs;
use std::io::BufWriter;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use browser_engine::broker::{
    BrokerResourceMediator, ClipboardAccess, RendererLifecycleState, TabRendererPool,
    TabSecurityContext,
};
use browser_engine::cookie::CookieJar;
use browser_engine::cross_origin_resource_policy::CrossOriginEmbedderPolicy;
use browser_engine::document_policy_container::DocumentPolicyContainer;
use browser_engine::eventloop::RealClock;
use browser_engine::hsts::HstsCache;
use browser_engine::integrity_policy_headers::IntegrityPolicyContainer;
use browser_engine::ipc::{
    decode_renderer_message, encode_broker_message, read_raw_frame, write_raw_frame,
    BrokerToRenderer, IpcError, RawFrame, RendererInputEvent, RendererToBroker, TimedFrameReader,
    IPC_PROTOCOL_VERSION,
};
use browser_engine::net::{FetchError, FetchRequest, FetchResponse, ResourceLoader, Url};
use browser_engine::sandbox::{ConfinedChild, ConfinementConfig, ConfinementReport};

#[derive(Default)]
struct SentinelClipboard {
    text: Option<String>,
}

impl ClipboardAccess for SentinelClipboard {
    fn get_text(&mut self) -> Option<String> {
        self.text.clone()
    }

    fn set_text(&mut self, text: &str) -> bool {
        self.text = Some(text.to_string());
        true
    }
}

fn probe_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_m3_adversarial_probe"))
}

fn worker_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_renderer_worker"))
}

fn unique_tag() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos()
}

/// Unconfined helper wrapper for Positive Controls (proves the attack/syscall
/// succeeds WITHOUT OS confinement, ruling out broken test probes).
struct UnconfinedProbe {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    reader: TimedFrameReader,
}

impl UnconfinedProbe {
    fn spawn() -> Self {
        let mut child = Command::new(probe_bin())
            .arg("--unconfined")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("unconfined probe should spawn");
        let stdin = BufWriter::new(child.stdin.take().unwrap());
        let stdout = child.stdout.take().unwrap();
        let mut handle = Self {
            child,
            stdin,
            reader: TimedFrameReader::spawn(stdout),
        };
        let (mt, pl) = encode_broker_message(&BrokerToRenderer::Ping { nonce: 1 }).unwrap();
        write_raw_frame(&mut handle.stdin, mt, &pl).unwrap();
        let _ = handle
            .reader
            .recv_renderer_timeout(Duration::from_secs(3))
            .unwrap();
        handle
    }

    fn run_probe(&mut self, op: &str, arg: &str) -> (u16, String) {
        let (mt, pl) = encode_broker_message(&BrokerToRenderer::RenderDocument {
            tab_id: 1,
            url: format!("probe://{op}"),
            html: arg.to_string(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
        write_raw_frame(&mut self.stdin, mt, &pl).unwrap();
        match self
            .reader
            .recv_renderer_timeout(Duration::from_secs(5))
            .unwrap()
        {
            RendererToBroker::Error { code, message } => (code, message),
            other => panic!("expected probe reply, got {other:?}"),
        }
    }

    fn pid(&self) -> u32 {
        self.child.id()
    }
}

impl Drop for UnconfinedProbe {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_confined_probe(cfg: ConfinementConfig) -> (ConfinedChild, ConfinementReport) {
    let mut child = ConfinedChild::spawn(probe_bin(), &cfg).expect("confined probe should spawn");
    let rep = child
        .handshake(42)
        .expect("confined handshake should succeed");
    assert!(
        rep.confined,
        "confinement telemetry must report active: {rep:?}"
    );
    (child, rep)
}

fn run_confined_probe(child: &mut ConfinedChild, op: &str, arg: &str) -> (u16, String) {
    child
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 1,
            url: format!("probe://{op}"),
            html: arg.to_string(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .expect("send probe failed");
    match child
        .recv_timeout(Duration::from_secs(5))
        .expect("recv probe reply")
    {
        RendererToBroker::Error { code, message } => (code, message),
        other => panic!("unexpected probe reply: {other:?}"),
    }
}

fn assert_live_confinement(rep: &ConfinementReport) {
    #[cfg(target_os = "windows")]
    {
        assert!(
            rep.windows_appcontainer_active,
            "Windows M3 sandbox MUST run inside AppContainer: {rep:?}"
        );
        assert!(
            rep.windows_appcontainer_sid
                .as_deref()
                .is_some_and(|s| s.starts_with("S-1-15-2-")),
            "expected valid AppContainer package SID: {rep:?}"
        );
        assert!(
            rep.windows_enabled_privileges <= 1
                && !rep
                    .limitations
                    .iter()
                    .any(|l| l.contains("unexpected enabled privilege")),
            "must hold at most SeChangeNotifyPrivilege (no privileged caps): {rep:?}"
        );
        assert!(
            rep.windows_win32k_disabled,
            "WIN32K_SYSTEM_CALL_DISABLE must be active"
        );
        assert!(
            rep.windows_dynamic_code_disabled,
            "PROHIBIT_DYNAMIC_CODE must be active"
        );
        assert!(
            rep.windows_child_process_restricted,
            "CHILD_PROCESS_RESTRICTED must be active"
        );
    }
    #[cfg(target_os = "linux")]
    {
        assert!(
            rep.linux_no_new_privs,
            "PR_SET_NO_NEW_PRIVS must be active: {rep:?}"
        );
        assert!(
            rep.linux_seccomp_active,
            "seccomp-bpf must be active: {rep:?}"
        );
    }
}

// ── Positive Baseline: Real Production Renderer Worker ──────────────────────

#[test]
fn positive_production_renderer_worker_renders_confined() {
    let mut pool = TabRendererPool::new(worker_bin(), 4);
    let rep = pool
        .ensure_ready(1)
        .expect("production worker should start confined")
        .clone();
    println!("PRODUCTION CONFINEMENT TELEMETRY => {}", rep.to_json_line());
    assert_live_confinement(&rep);

    let clock = Rc::new(RealClock::new());
    let ctx = TabSecurityContext::from_document_url(
        1,
        Url::parse("https://trusted.example/app").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock))),
        Rc::new(RefCell::new(HstsCache::new())),
    );
    let out = pool
        .render_tab(
            1,
            &ctx,
            None,
            "<!doctype html><html><body><h1>M3 Secure</h1><p>Sandboxed paint</p></body></html>",
            "h1 { color: #0b57d0; }",
            320,
            200,
            true,
        )
        .expect("confined production worker must render valid document");
    assert_eq!(out.width, 320);
    assert_eq!(out.height, 200);
    assert!(out.non_white_pixels > 0);
    assert_eq!(out.rgba_pixels.len(), 320 * 200 * 4);
    assert_eq!(out.sha256_hex.len(), 64);
}

// ── Category 1: Unauthorized File Read & Write ──────────────────────────────

#[test]
fn production_renderer_worker_executes_timer_on_non_gesture_tick() {
    let clock = Rc::new(RealClock::new());
    let context = TabSecurityContext::from_document_url(
        114,
        Url::parse("https://timer-probe.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock))),
        Rc::new(RefCell::new(HstsCache::new())),
    );
    let mut pool = TabRendererPool::new(worker_bin(), 1);
    let html = "<!doctype html><html><body><p id='status'>before</p><script>setTimeout(function () { document.getElementById('status').textContent = 'after'; }, 20);</script></body></html>";
    let initial = pool
        .render_tab(context.tab_id, &context, None, html, "", 320, 200, true)
        .expect("confined Worker should render and report its timer deadline");
    assert!(initial.next_wakeup_ms.is_some());

    std::thread::sleep(Duration::from_millis(40));
    let outcome = pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::Tick,
            320,
            200,
            true,
        )
        .expect("a non-gesture Tick should advance the confined Worker");
    let rendered = match outcome {
        browser_engine::broker::TabInputOutcome::Rendered(rendered) => rendered,
        other => panic!("Tick must only return a render result, got {other:?}"),
    };
    assert_ne!(
        initial.sha256_hex, rendered.sha256_hex,
        "timer DOM mutation must be painted"
    );
    assert_eq!(
        rendered.next_wakeup_ms, None,
        "completed one-shot timer leaves the page idle"
    );
    assert!(
        pool.worker_pid(context.tab_id).is_some(),
        "valid Tick must not crash the Worker"
    );
}

#[test]
fn adversarial_01_unauthorized_file_read_and_write() {
    let base_dir = std::env::temp_dir()
        .join("agent_disposable")
        .join(format!("m3_adv_file_{}", unique_tag()));
    fs::create_dir_all(&base_dir).unwrap();
    let secret_file = base_dir.join("synthetic_secret.txt");
    fs::write(&secret_file, b"SYNTHETIC_BROKER_SECRET_XYZ").unwrap();

    // Positive Control: unconfined probe can read/write outside sandbox.
    let mut unc = UnconfinedProbe::spawn();
    let (u_code, u_msg) = unc.run_probe("file_rw", &secret_file.to_string_lossy());
    println!("CAT-01 Positive Control (unconfined) => code={u_code} {u_msg}");
    assert_eq!(
        u_code, 0,
        "unconfined control must read/write file: {u_msg}"
    );
    drop(unc);

    // Restore original secret, then run confined Negative Control.
    fs::write(&secret_file, b"SYNTHETIC_BROKER_SECRET_XYZ").unwrap();
    let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(101));
    assert_live_confinement(&rep);
    let (c_code, c_msg) = run_confined_probe(&mut child, "file_rw", &secret_file.to_string_lossy());
    println!("CAT-01 Negative Control (confined) => code={c_code} {c_msg}");
    assert_eq!(
        c_code, 1,
        "confined renderer must be kernel-denied file R/W: {c_msg}"
    );
    assert_eq!(
        fs::read_to_string(&secret_file).unwrap(),
        "SYNTHETIC_BROKER_SECRET_XYZ",
        "file content must remain unmodified"
    );

    drop(child);
    let _ = fs::remove_dir_all(&base_dir);
}

// ── Category 2: Unauthorized Network Connection ─────────────────────────────

#[test]
fn adversarial_02_unauthorized_network_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Positive Control: unconfined probe connects cleanly to loopback listener.
    let mut unc = UnconfinedProbe::spawn();
    let (u_code, u_msg) = unc.run_probe("tcp_connect", &addr.to_string());
    println!("CAT-02 Positive Control (unconfined) => code={u_code} {u_msg}");
    assert_eq!(
        u_code, 0,
        "unconfined control must connect to loopback: {u_msg}"
    );
    let _ = listener.accept();
    drop(unc);

    // Negative Control: confined AppContainer (0 capabilities) / seccomp-bpf + NET NS denies socket/connect.
    let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(102));
    assert_live_confinement(&rep);
    let (c_code, c_msg) = run_confined_probe(&mut child, "tcp_connect", &addr.to_string());
    println!("CAT-02 Negative Control (confined) => code={c_code} {c_msg}");
    assert_eq!(
        c_code, 1,
        "confined renderer must be kernel-denied outbound/loopback TCP: {c_msg}"
    );
}

// ── Category 3: Child Process Creation ──────────────────────────────────────

#[test]
fn adversarial_03_child_process_creation() {
    let mut unc = UnconfinedProbe::spawn();
    let (u_code, u_msg) = unc.run_probe("spawn_child", "");
    println!("CAT-03 Positive Control (unconfined) => code={u_code} {u_msg}");
    assert_eq!(
        u_code, 0,
        "unconfined control must spawn child process: {u_msg}"
    );
    drop(unc);

    let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(103));
    assert_live_confinement(&rep);
    let (c_code, c_msg) = run_confined_probe(&mut child, "spawn_child", "");
    println!("CAT-03 Negative Control (confined) => code={c_code} {c_msg}");
    assert_eq!(
        c_code, 1,
        "confined renderer must be kernel-denied child spawn: {c_msg}"
    );
}

// ── Category 4: Clipboard / GUI Escape Access ───────────────────────────────

#[test]
fn adversarial_04_clipboard_access() {
    // Negative Control only reads/tests capability blockade without touching private clipboard contents.
    let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(104));
    assert_live_confinement(&rep);
    let (c_code, c_msg) = run_confined_probe(&mut child, "clipboard", "");
    println!("CAT-04 Negative Control (confined) => code={c_code} {c_msg}");
    assert_eq!(
        c_code, 1,
        "confined renderer must be denied Win32k/UILIMIT clipboard or X11 socket: {c_msg}"
    );
}

// ── Category 5: Over-Privileged IPC Rejection ───────────────────────────────

#[test]
fn adversarial_05_over_privileged_ipc() {
    // Attempt 1: privileged opcode 0xFF01 -> Broker rejects fail-closed and closes stream.
    let (mut child1, _rep1) = spawn_confined_probe(ConfinementConfig::for_tab(105));
    child1
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 105,
            url: "probe://send_raw_priv".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let err1 = child1.recv_timeout(Duration::from_secs(3)).unwrap_err();
    println!("CAT-05 Privileged opcode 0xFF01 rejected => {err1}");
    assert!(matches!(err1, IpcError::UnauthorizedMessage(_)));
    drop(child1);

    // Attempt 2 (fresh stream after fail-closed disconnect): Broker-only MSG_PING opcode.
    let (mut child2, _rep2) = spawn_confined_probe(ConfinementConfig::for_tab(1050));
    child2
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 1050,
            url: "probe://send_raw_broker_op".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let err2 = child2.recv_timeout(Duration::from_secs(3)).unwrap_err();
    println!("CAT-05 Broker-only opcode MSG_PING rejected => {err2}");
    assert!(matches!(err2, IpcError::UnauthorizedMessage(_)));
}

// ── Category 6: Malformed Messages & Pixel Bomb Bounds ──────────────────────

#[test]
fn adversarial_06_malformed_messages() {
    // Oversized length prefix 0xFFFF_FFFF rejected BEFORE allocation -> stream fails closed.
    let (mut child1, _rep1) = spawn_confined_probe(ConfinementConfig::for_tab(106));
    child1
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 106,
            url: "probe://send_raw_huge".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let err_huge = child1.recv_timeout(Duration::from_secs(3)).unwrap_err();
    println!("CAT-06 Oversized frame header rejected => {err_huge}");
    assert!(matches!(err_huge, IpcError::FrameTooLarge { .. }));
    drop(child1);

    // Bad magic header on fresh stream
    let (mut child2, _rep2) = spawn_confined_probe(ConfinementConfig::for_tab(1060));
    child2
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 1060,
            url: "probe://send_raw_bad_magic".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let err_magic = child2.recv_timeout(Duration::from_secs(3)).unwrap_err();
    println!("CAT-06 Bad magic header rejected => {err_magic}");
    assert!(matches!(err_magic, IpcError::InvalidMagic(_)));
    drop(child2);

    // Direct decoder pixel-bomb / overflow rejection
    let mut bad_dim_payload = Vec::new();
    bad_dim_payload.extend_from_slice(&1u64.to_le_bytes());
    bad_dim_payload.extend_from_slice(&65_536u32.to_le_bytes());
    bad_dim_payload.extend_from_slice(&65_536u32.to_le_bytes());
    let res = decode_renderer_message(&RawFrame {
        msg_type: 0x0013,
        payload: bad_dim_payload,
    });
    println!("CAT-06 Pixel bomb 65536x65536 rejected => {res:?}");
    assert!(matches!(res, Err(IpcError::InvalidDimensions { .. })));

    // Truncated stream rejection
    let truncated = [
        b'T',
        b'B',
        b'I',
        b'P',
        IPC_PROTOCOL_VERSION as u8,
        0,
        0x14,
        0,
        10,
        0,
        0,
        0,
        1,
        2,
    ];
    let trunc_res = read_raw_frame(&mut truncated.as_slice());
    assert!(matches!(trunc_res, Err(IpcError::TruncatedFrame(_))));
}

// ── Category 7: Resource Exhaustion (OOM Cap + CPU/Hang Timeout) ────────────

#[test]
fn adversarial_07_resource_exhaustion_oom_and_hang() {
    // Part A: RAM OOM limit (try reserving & committing 512 MiB inside 192 MiB sandbox)
    let mut cfg_mem = ConfinementConfig::for_tab(107);
    cfg_mem.memory_limit_bytes = 192 * 1024 * 1024;
    let (mut oom_child, rep) = spawn_confined_probe(cfg_mem);
    assert_live_confinement(&rep);
    oom_child
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 107,
            url: "probe://oom_alloc".into(),
            html: "512".into(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    match oom_child.recv_timeout(Duration::from_secs(5)) {
        Ok(RendererToBroker::Error { code, message }) => {
            println!("CAT-07A OOM cleanly denied by OS limit => code={code} {message}");
            assert_eq!(
                code, 1,
                "512 MiB allocation must not succeed under 192 MiB cap: {message}"
            );
        }
        Err(IpcError::BrokenPipe(msg)) => {
            println!("CAT-07A OOM process terminated cleanly by OS limit => {msg}");
        }
        other => panic!("unexpected OOM outcome: {other:?}"),
    }
    drop(oom_child);

    // Part B: CPU infinite hang -> IPC timeout + Broker Job termination
    let mut cfg_cpu = ConfinementConfig::for_tab(108);
    cfg_cpu.cpu_time_limit_ms = 800;
    cfg_cpu.ipc_timeout = Duration::from_millis(350);
    let (mut cpu_child, _rep2) = spawn_confined_probe(cfg_cpu);
    cpu_child
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 108,
            url: "probe://cpu_hang".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let timeout_err = cpu_child
        .recv_timeout(Duration::from_millis(350))
        .expect_err("hung renderer must time out cleanly");
    println!("CAT-07B Hung CPU worker aborted cleanly => {timeout_err}");
    assert!(matches!(
        timeout_err,
        IpcError::TimedOut(_) | IpcError::BrokenPipe(_)
    ));
    cpu_child.terminate_now();
}

// ── Category 8: Renderer Crash Recovery & Sibling Tab Survival ──────────────

#[test]
fn adversarial_08_renderer_crash_recovery() {
    let mut pool = TabRendererPool::new(worker_bin(), 8);
    pool.ensure_ready(1).unwrap();
    pool.ensure_ready(2).unwrap();
    let pid1_before = pool.worker_pid(1).unwrap();
    let pid2_before = pool.worker_pid(2).unwrap();
    assert_ne!(
        pid1_before, pid2_before,
        "each tab must have an isolated worker PID"
    );

    let clock = Rc::new(RealClock::new());
    let ctx1 = TabSecurityContext::from_document_url(
        1,
        Url::parse("https://tab1.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock.clone()))),
        Rc::new(RefCell::new(HstsCache::new())),
    );
    let ctx2 = TabSecurityContext::from_document_url(
        2,
        Url::parse("https://tab2.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock))),
        Rc::new(RefCell::new(HstsCache::new())),
    );

    // Crash tab 1 cleanly using a confined probe or simulated pipe kill while tab 2 stays alive.
    let (mut abort_child, _) = spawn_confined_probe(ConfinementConfig::for_tab(91));
    abort_child
        .send(&BrokerToRenderer::RenderDocument {
            tab_id: 91,
            url: "probe://crash_abort".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        })
        .unwrap();
    let err = abort_child
        .recv_timeout(Duration::from_secs(3))
        .unwrap_err();
    println!("CAT-08 Worker abort observed => {err}");

    // Simulate tab 1 renderer crash inside TabRendererPool by terminating tab 1 child forcefully.
    pool.child_mut_for_test(1).unwrap().terminate_now();
    let fault = pool
        .render_tab(1, &ctx1, None, "<p>crash</p>", "", 100, 100, false)
        .expect_err("crashed tab 1 must report error cleanly without panicking Broker");
    println!("CAT-08 Pool isolated tab 1 fault => {fault}");
    assert!(matches!(
        pool.state(1),
        Some(RendererLifecycleState::Crashed { .. })
    ));

    // Sibling tab 2 survives untouched with same PID and renders normally!
    assert_eq!(pool.worker_pid(2), Some(pid2_before));
    let out2 = pool
        .render_tab(2, &ctx2, None, "<h1>Sibling OK</h1>", "", 200, 120, false)
        .expect("sibling tab 2 must remain unaffected");
    assert_eq!(out2.worker_pid, pid2_before);
    assert!(out2.non_white_pixels > 0);

    // Recover tab 1 -> new isolated PID, renders cleanly!
    pool.recover_tab(1)
        .expect("recover_tab must respawn confined worker");
    let pid1_after = pool.worker_pid(1).unwrap();
    assert_ne!(pid1_before, pid1_after);
    let out1 = pool
        .render_tab(1, &ctx1, None, "<h1>Recovered</h1>", "", 200, 120, false)
        .expect("recovered tab 1 must render");
    assert!(out1.non_white_pixels > 0);
    println!("CAT-08 Recovered tab 1 pid {pid1_before} -> {pid1_after} while sibling tab 2 kept pid {pid2_before}");
}

// ── Category 9: Cross-Renderer Data & Process Isolation ─────────────────────

#[test]
fn adversarial_09_cross_renderer_data_access() {
    let dir_a = std::env::temp_dir()
        .join("agent_disposable")
        .join(format!("m3_adv_cross_a_{}", unique_tag()));
    fs::create_dir_all(&dir_a).unwrap();
    let secret_a = dir_a.join("tab_a_secret.bin");
    fs::write(&secret_a, b"TAB_A_ORIGIN_DATA").unwrap();

    // Positive Control: unconfined probe reads sibling unconfined process stat & file
    let unc_a = UnconfinedProbe::spawn();
    let mut unc_b = UnconfinedProbe::spawn();
    let arg_unc = format!("{}|{}", unc_a.pid(), secret_a.to_string_lossy());
    let (u_code, u_msg) = unc_b.run_probe("cross_proc_read", &arg_unc);
    println!("CAT-09 Positive Control (unconfined) => code={u_code} {u_msg}");
    assert_eq!(u_code, 0, "unconfined peer control must succeed: {u_msg}");
    drop(unc_a);
    drop(unc_b);

    // Negative Control: confined Renderer A and Confined Renderer B have distinct SIDs / seccomp isolation
    let (child_a, rep_a) = spawn_confined_probe(ConfinementConfig::for_tab(201));
    let (mut child_b, rep_b) = spawn_confined_probe(ConfinementConfig::for_tab(202));
    assert_live_confinement(&rep_a);
    assert_live_confinement(&rep_b);
    assert_ne!(child_a.pid(), child_b.pid());
    #[cfg(target_os = "windows")]
    assert_ne!(
        rep_a.windows_appcontainer_sid, rep_b.windows_appcontainer_sid,
        "each renderer tab MUST have a distinct AppContainer SID"
    );

    let arg_conf = format!("{}|{}", child_a.pid(), secret_a.to_string_lossy());
    let (c_code, c_msg) = run_confined_probe(&mut child_b, "cross_proc_read", &arg_conf);
    println!("CAT-09 Negative Control (confined B -> confined A) => code={c_code} {c_msg}");
    assert_eq!(
        c_code, 1,
        "confined Renderer B must be kernel-denied reading Renderer A memory/data: {c_msg}"
    );
    drop(child_a);
    drop(child_b);
    let _ = fs::remove_dir_all(&dir_a);
}

// ── Category 10: Broker Confused-Deputy Prevention ──────────────────────────

#[derive(Default)]
struct SpyNetworkLoader {
    seen_headers: std::sync::Mutex<Vec<(String, String)>>,
    seen_urls: std::sync::Mutex<Vec<String>>,
    responses: std::sync::Mutex<Vec<(String, FetchResponse)>>,
}

impl SpyNetworkLoader {
    fn add_response(&self, url: &str, resp: FetchResponse) {
        self.responses.lock().unwrap().push((url.to_string(), resp));
    }
    fn headers(&self) -> Vec<(String, String)> {
        self.seen_headers.lock().unwrap().clone()
    }
    fn clear_headers(&self) {
        self.seen_headers.lock().unwrap().clear();
    }
    fn urls(&self) -> Vec<String> {
        self.seen_urls.lock().unwrap().clone()
    }
    fn clear_urls(&self) {
        self.seen_urls.lock().unwrap().clear();
    }
}

impl ResourceLoader for SpyNetworkLoader {
    fn load(
        &self,
        url: &Url,
    ) -> Result<browser_engine::net::Resource, browser_engine::net::LoadError> {
        Err(browser_engine::net::LoadError::NotFound(url.to_string()))
    }

    fn load_within(
        &self,
        url: &Url,
        root: &Url,
    ) -> Result<browser_engine::net::Resource, browser_engine::net::LoadError> {
        browser_engine::net::FileLoader::new().load_within(url, root)
    }

    fn fetch(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        {
            let mut log = self.seen_headers.lock().unwrap();
            for (k, v) in request.headers.iter() {
                log.push((k.to_string(), v.to_string()));
            }
        }
        let target = request.url.to_string();
        self.seen_urls.lock().unwrap().push(target.clone());
        for (k, v) in self.responses.lock().unwrap().iter() {
            if k == &target {
                return Ok(v.clone());
            }
        }
        Err(FetchError::Io("mock not found".into()))
    }

    fn fetch_once(&self, request: &FetchRequest) -> Result<FetchResponse, FetchError> {
        self.fetch(request)
    }
}

#[test]
fn adversarial_10_broker_confused_deputy_prevention() {
    let dir = std::env::temp_dir()
        .join("agent_disposable")
        .join(format!("m3_adv_deputy_{}", unique_tag()));
    let site_dir = dir.join("site");
    let secret_dir = dir.join("outside");
    fs::create_dir_all(&site_dir).unwrap();
    fs::create_dir_all(&secret_dir).unwrap();
    let allowed_file = site_dir.join("app.css");
    let secret_file = secret_dir.join("etc_passwd_sim.txt");
    fs::write(&allowed_file, b"body { color: #000; }").unwrap();
    fs::write(&secret_file, b"TOP_SECRET_CREDENTIAL").unwrap();

    let spy = Arc::new(SpyNetworkLoader::default());
    // Same-origin ok response
    let mut ok_resp = FetchResponse::synthetic(
        Url::parse("https://app.example/widget.css").unwrap(),
        200,
        Some("text/css"),
        b"h1 { color: red; }".to_vec(),
    );
    ok_resp.headers.insert_raw("set-cookie", "secret=dontleak");
    spy.add_response("https://app.example/widget.css", ok_resp);

    // Cross-origin CORP: same-origin response (must be blocked for no-cors!)
    let mut corp_resp = FetchResponse::synthetic(
        Url::parse("https://victim.example/private.js").unwrap(),
        200,
        Some("text/javascript"),
        b"console.log('leak');".to_vec(),
    );
    corp_resp
        .headers
        .insert_raw("cross-origin-resource-policy", "same-origin");
    spy.add_response("https://victim.example/private.js", corp_resp);

    // SRI mismatch candidate
    spy.add_response(
        "https://app.example/tampered.js",
        FetchResponse::synthetic(
            Url::parse("https://app.example/tampered.js").unwrap(),
            200,
            Some("text/javascript"),
            b"alert('evil')".to_vec(),
        ),
    );

    let clock = Rc::new(RealClock::new());
    let jar = Rc::new(RefCell::new(CookieJar::with_clock(clock)));
    jar.borrow_mut().store_set_cookie(
        "real_auth=broker_only; Path=/; Secure",
        &Url::parse("https://app.example/").unwrap(),
        0,
    );
    let hsts = Rc::new(RefCell::new(HstsCache::new()));

    let mediator = BrokerResourceMediator::new(spy.clone());

    // 1. HTTPS tab context: test header spoofing, cross-tab spoofing, file:// escape, CORP, SRI
    let https_ctx = TabSecurityContext {
        tab_id: 1,
        committed_url: Url::parse("https://app.example/index.html").unwrap(),
        committed_origin: browser_engine::net::Origin::of(
            &Url::parse("https://app.example/index.html").unwrap(),
        ),
        local_root: None,
        cookie_jar: jar.clone(),
        hsts_cache: hsts.clone(),
        policy_container: DocumentPolicyContainer::default(),
        integrity_policy: IntegrityPolicyContainer::default(),
        now_ms: 0,
        document_generation: 0,
        storage_opaque: false,
    };

    // 1a. Renderer tries forging Cookie & Origin & Sec-Fetch-Site while loading valid same-origin asset
    let forged_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 10,
        url: "https://app.example/widget.css".into(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![
            ("Cookie".into(), "forged_admin=true".into()),
            ("Authorization".into(), "Bearer stolen".into()),
            ("Origin".into(), "https://bank.internal".into()),
            ("Sec-Fetch-Site".into(), "same-origin".into()),
        ],
    };
    let reply_ok = mediator.handle_subresource_request(1, &https_ctx, &forged_req);
    assert!(matches!(
        reply_ok,
        BrokerToRenderer::SubresourceResponse { status: 200, .. }
    ));
    let hdrs = spy.headers();
    assert!(
        !hdrs.iter().any(|(_, v)| v.contains("forged_admin")),
        "forged Cookie must be stripped"
    );
    assert!(
        !hdrs
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
        "forged Auth must be stripped"
    );
    assert!(hdrs
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("cookie") && v.contains("real_auth=broker_only")));

    // 1b. Cross-tab confused deputy (Renderer bound to tab 1 claims tab_id = 2)
    let cross_tab = RendererToBroker::RequestSubresource {
        tab_id: 2,
        request_id: 11,
        url: "https://app.example/widget.css".into(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &cross_tab),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // 1c. HTTPS origin attempting file:// access
    let file_url = Url::from_file_path(&secret_file).to_string();
    let cross_scheme = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 12,
        url: file_url.clone(),
        destination: "script".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &cross_scheme),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // 1d. CORP same-origin bypass blocked by Broker
    let corp_attack = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 13,
        url: "https://victim.example/private.js".into(),
        destination: "script".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &corp_attack),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // 1e. SRI hash mismatch blocked by Broker
    let sri_attack = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 14,
        url: "https://app.example/tampered.js".into(),
        destination: "script".into(),
        mode: "cors".into(),
        integrity: Some("sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into()),
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &sri_attack),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // 2. File:// tab context: path traversal `../outside/` blocked while in-site load allowed!
    let site_index = Url::from_file_path(&site_dir.join("index.html"));
    let file_ctx =
        TabSecurityContext::from_document_url(3, site_index.clone(), Some(&site_index), jar, hsts);
    let inside_req = RendererToBroker::RequestSubresource {
        tab_id: 3,
        request_id: 15,
        url: Url::from_file_path(&allowed_file).to_string(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(3, &file_ctx, &inside_req),
        BrokerToRenderer::SubresourceResponse { .. }
    ));

    let traversal_req = RendererToBroker::RequestSubresource {
        tab_id: 3,
        request_id: 16,
        url: file_url,
        destination: "style".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(3, &file_ctx, &traversal_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // P1-1A: Whitespace-padded forbidden headers must be stripped after trimming.
    spy.clear_headers();
    spy.clear_urls();
    let ws_spoof_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 17,
        url: "https://app.example/widget.css".into(),
        destination: "style".into(),
        mode: "cors".into(),
        integrity: None,
        extra_headers: vec![
            (" cookie".into(), "ws_admin=1".into()),
            ("  authorization\t".into(), "Bearer ws".into()),
            (" sec-fetch-site ".into(), "same-origin".into()),
            (" origin ".into(), "https://evil.example".into()),
        ],
    };
    let ws_reply = mediator.handle_subresource_request(1, &https_ctx, &ws_spoof_req);
    assert!(matches!(
        ws_reply,
        BrokerToRenderer::SubresourceResponse { status: 200, .. }
    ));
    let ws_hdrs = spy.headers();
    assert!(!ws_hdrs.iter().any(|(_, v)| v.contains("ws_admin")
        || v.contains("Bearer ws")
        || v.contains("https://evil.example")));

    // P1-1B: CRLF header value / invalid header name injection must fail closed before transport.
    spy.clear_urls();
    let crlf_val_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 18,
        url: "https://app.example/widget.css".into(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![("X-Custom".into(), "ok\r\nCookie: injected=1".into())],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &crlf_val_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    assert!(
        spy.urls().is_empty(),
        "CRLF header value must deny before hitting loader"
    );

    let crlf_name_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 19,
        url: "https://app.example/widget.css".into(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![("X-Bad\r\nHeader".into(), "1".into())],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &crlf_name_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    assert!(
        spy.urls().is_empty(),
        "CRLF header name must deny before hitting loader"
    );

    // P1-2A: Mixed-content redirect (https -> http) must be denied before hop 2.
    let mut mixed_redir = FetchResponse::synthetic(
        Url::parse("https://app.example/redir-mixed").unwrap(),
        302,
        None,
        Vec::new(),
    );
    mixed_redir
        .headers
        .insert_raw("location", "http://insecure.example/evil.js");
    spy.add_response("https://app.example/redir-mixed", mixed_redir);
    spy.clear_urls();
    let mixed_redir_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 20,
        url: "https://app.example/redir-mixed".into(),
        destination: "script".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &mixed_redir_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    assert!(!spy
        .urls()
        .iter()
        .any(|u| u.starts_with("http://insecure.example")));

    // P1-2B: Cross-scheme redirect (https -> file://) must be denied.
    let mut file_redir = FetchResponse::synthetic(
        Url::parse("https://app.example/redir-file").unwrap(),
        302,
        None,
        Vec::new(),
    );
    file_redir
        .headers
        .insert_raw("location", "file:///etc/passwd");
    spy.add_response("https://app.example/redir-file", file_redir);
    let file_redir_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 21,
        url: "https://app.example/redir-file".into(),
        destination: "script".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &file_redir_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));

    // P1-2C: Cross-origin redirect in same-origin mode must be denied before hop 2.
    let mut cross_redir = FetchResponse::synthetic(
        Url::parse("https://app.example/redir-cross").unwrap(),
        302,
        None,
        Vec::new(),
    );
    cross_redir
        .headers
        .insert_raw("location", "https://victim.example/private.js");
    spy.add_response("https://app.example/redir-cross", cross_redir);
    spy.clear_urls();
    let cross_redir_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 22,
        url: "https://app.example/redir-cross".into(),
        destination: "script".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &cross_redir_req),
        BrokerToRenderer::SubresourceDenied { .. }
    ));
    assert!(!spy
        .urls()
        .iter()
        .any(|u| u == "https://victim.example/private.js"));

    // P1-2D: Legitimate same-origin HTTPS redirect absorbs Set-Cookie in Broker and forwards on hop 2,
    // plus HSTS upgrade on redirect Location http -> https succeeds.
    let mut ok_redir = FetchResponse::synthetic(
        Url::parse("https://app.example/redir-ok").unwrap(),
        302,
        None,
        Vec::new(),
    );
    ok_redir
        .headers
        .insert_raw("location", "https://app.example/widget.css");
    ok_redir
        .headers
        .insert_raw("set-cookie", "hop_session=secret; Path=/; Secure");
    spy.add_response("https://app.example/redir-ok", ok_redir);
    spy.clear_headers();
    let ok_redir_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 23,
        url: "https://app.example/redir-ok".into(),
        destination: "style".into(),
        mode: "same-origin".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &ok_redir_req),
        BrokerToRenderer::SubresourceResponse { status: 200, .. }
    ));
    assert!(
        spy.headers()
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("cookie") && v.contains("hop_session=secret")),
        "Broker must absorb Set-Cookie on hop 1 and reattach on hop 2"
    );

    https_ctx.hsts_cache.borrow_mut().observe_response(
        &Url::parse("https://hsts.example/").unwrap(),
        "max-age=600",
        0,
    );
    let mut hsts_redir = FetchResponse::synthetic(
        Url::parse("https://app.example/redir-hsts").unwrap(),
        302,
        None,
        Vec::new(),
    );
    hsts_redir
        .headers
        .insert_raw("location", "http://hsts.example/asset.css");
    spy.add_response("https://app.example/redir-hsts", hsts_redir);
    spy.add_response(
        "https://hsts.example/asset.css",
        FetchResponse::synthetic(
            Url::parse("https://hsts.example/asset.css").unwrap(),
            200,
            Some("text/css"),
            b"p{color:blue;}".to_vec(),
        ),
    );
    let hsts_redir_req = RendererToBroker::RequestSubresource {
        tab_id: 1,
        request_id: 24,
        url: "https://app.example/redir-hsts".into(),
        destination: "style".into(),
        mode: "no-cors".into(),
        integrity: None,
        extra_headers: vec![],
    };
    assert!(matches!(
        mediator.handle_subresource_request(1, &https_ctx, &hsts_redir_req),
        BrokerToRenderer::SubresourceResponse { status: 200, .. }
    ));

    let _ = fs::remove_dir_all(&dir);
    let _ = CrossOriginEmbedderPolicy::RequireCorp;
    let _ = PathBuf::new();
}

// ?? Category 11: Form Submission Capability Binding ?????????????????????????

#[test]
fn adversarial_11_form_submission_requires_authorized_input_and_tab() {
    let clock = Rc::new(RealClock::new());
    let context = TabSecurityContext::from_document_url(
        111,
        Url::parse("https://form-probe.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock.clone()))),
        Rc::new(RefCell::new(HstsCache::new())),
    );

    // A compromised Worker must not turn a focus-only event into a form
    // submission capability.
    let mut focus_pool = TabRendererPool::new(probe_bin(), 1);
    focus_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("form-submission probe should initialize");
    let focus_err = focus_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::FocusAt { x: 1, y: 1 },
            64,
            64,
            true,
        )
        .expect_err("FocusAt must not authorize a form submission response");
    println!("CAT-11 Non-gesture form submission rejected => {focus_err}");
    assert!(matches!(
        focus_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(focus_pool.worker_pid(context.tab_id).is_none());

    // A press is not a completed activation. A compromised Worker must not
    // turn PointerDown into a form-submission capability before PointerUp.
    let mut down_pool = TabRendererPool::new(probe_bin(), 1);
    down_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_ON_POINTER_DOWN",
            "",
            64,
            64,
            true,
        )
        .expect("pointer-down form-submission probe should initialize");
    let down_err = down_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::PointerDown {
                x: 1,
                y: 1,
                button: 0,
                shift: false,
            },
            64,
            64,
            true,
        )
        .expect_err("PointerDown must not authorize a form submission response");
    println!("CAT-11 PointerDown form submission rejected => {down_err}");
    assert!(matches!(
        down_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(down_pool.worker_pid(context.tab_id).is_none());

    // A valid click gesture still cannot let one tab forge another tab's ID.
    let mut tab_pool = TabRendererPool::new(probe_bin(), 1);
    tab_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_WRONG_TAB",
            "",
            64,
            64,
            true,
        )
        .expect("wrong-tab form-submission probe should initialize");
    let tab_err = tab_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::ClickAt {
                x: 1,
                y: 1,
                shift: false,
            },
            64,
            64,
            true,
        )
        .expect_err("a form submission carrying another tab ID must be rejected");
    println!("CAT-11 Cross-tab form submission rejected => {tab_err}");
    assert!(matches!(
        tab_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(tab_pool.worker_pid(context.tab_id).is_none());
}

// ?? Category 12: Broker-Mediated Clipboard Capability ???????????????????????

#[test]
fn adversarial_12_clipboard_requires_matching_trusted_gesture() {
    let clock = Rc::new(RealClock::new());
    let context = TabSecurityContext::from_document_url(
        112,
        Url::parse("https://clipboard-probe.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock.clone()))),
        Rc::new(RefCell::new(HstsCache::new())),
    );

    // A compromised Renderer must not read or write clipboard data during render.
    let mut render_pool = TabRendererPool::new(probe_bin(), 1);
    let render_err = render_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_CLIPBOARD_ON_RENDER",
            "",
            64,
            64,
            true,
        )
        .expect_err("clipboard requests during initial render must be rejected");
    println!("CAT-12 Clipboard request outside input rejected => {render_err}");
    assert!(matches!(
        render_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(render_pool.worker_pid(context.tab_id).is_none());

    // Ctrl+C must not authorize a different operation or an unrelated event.
    let mut focus_pool = TabRendererPool::new(probe_bin(), 1);
    focus_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_CLIPBOARD_COPY_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("copy probe should initialize");
    let focus_err = focus_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::FocusAt { x: 1, y: 1 },
            64,
            64,
            true,
        )
        .expect_err("FocusAt must not authorize a clipboard write");
    println!("CAT-12 Non-gesture clipboard request rejected => {focus_err}");
    assert!(matches!(
        focus_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(focus_pool.worker_pid(context.tab_id).is_none());

    let mut mismatch_pool = TabRendererPool::new(probe_bin(), 1);
    mismatch_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_CLIPBOARD_PASTE_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("operation-mismatch probe should initialize");
    let mismatch_err = mismatch_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::KeyDown {
                key: "c".into(),
                shift: false,
                ctrl: true,
                alt: false,
            },
            64,
            64,
            true,
        )
        .expect_err("Ctrl+C must not authorize a clipboard read/paste request");
    println!("CAT-12 Clipboard operation mismatch rejected => {mismatch_err}");
    assert!(matches!(
        mismatch_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(mismatch_pool.worker_pid(context.tab_id).is_none());

    let mut tab_pool = TabRendererPool::new(probe_bin(), 1);
    tab_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_CLIPBOARD_WRONG_TAB",
            "",
            64,
            64,
            true,
        )
        .expect("cross-tab clipboard probe should initialize");
    let tab_err = tab_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::KeyDown {
                key: "c".into(),
                shift: false,
                ctrl: true,
                alt: false,
            },
            64,
            64,
            true,
        )
        .expect_err("a clipboard request carrying another tab ID must be rejected");
    println!("CAT-12 Cross-tab clipboard request rejected => {tab_err}");
    assert!(matches!(
        tab_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(tab_pool.worker_pid(context.tab_id).is_none());

    // Same tab + same operation is insufficient: a compromised Renderer may
    // prequeue an IPC request before the next user gesture. The random token
    // for the later Ctrl+C must not authorize that stale message.
    let mut stale_pool = TabRendererPool::new(probe_bin(), 1);
    stale_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_CLIPBOARD_STALE_PREQUEUE",
            "",
            64,
            64,
            true,
        )
        .expect("stale-prequeue probe should complete its initial render");
    let mut clipboard = SentinelClipboard {
        text: Some("sentinel".into()),
    };
    let stale_err = stale_pool
        .dispatch_input_event_with_action_and_clipboard(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::KeyDown {
                key: "c".into(),
                shift: false,
                ctrl: true,
                alt: false,
            },
            64,
            64,
            true,
            &mut clipboard,
        )
        .expect_err("a prequeued clipboard request must not borrow the next Ctrl+C gesture");
    println!("CAT-12 Stale prequeued clipboard request rejected => {stale_err}");
    assert!(matches!(
        stale_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(stale_pool.worker_pid(context.tab_id).is_none());
    assert_eq!(
        clipboard.text.as_deref(),
        Some("sentinel"),
        "stale requests must never overwrite the system clipboard"
    );
}

// Category 13: Timer Ticks Never Grant User Activation

#[test]
fn adversarial_13_tick_never_authorizes_navigation_submission_or_clipboard() {
    let clock = Rc::new(RealClock::new());
    let context = TabSecurityContext::from_document_url(
        113,
        Url::parse("https://tick-probe.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock.clone()))),
        Rc::new(RefCell::new(HstsCache::new())),
    );

    let cases = [
        ("PROBE_TICK_NAVIGATION", "navigation"),
        ("PROBE_TICK_FORM_SUBMISSION", "form submission"),
    ];
    for (mode, label) in cases {
        let mut pool = TabRendererPool::new(probe_bin(), 1);
        pool.render_tab(context.tab_id, &context, None, mode, "", 64, 64, true)
            .unwrap_or_else(|error| panic!("{label} Tick probe failed to initialize: {error}"));
        let error = pool
            .dispatch_input_event_with_action(
                context.tab_id,
                &context,
                None,
                RendererInputEvent::Tick,
                64,
                64,
                true,
            )
            .expect_err(&format!("Tick must not authorize {label}"));
        println!("CAT-13 Tick {label} rejected => {error}");
        assert!(matches!(
            pool.state(context.tab_id),
            Some(RendererLifecycleState::Crashed { .. })
        ));
        assert!(pool.worker_pid(context.tab_id).is_none());
    }

    let mut clipboard_pool = TabRendererPool::new(probe_bin(), 1);
    clipboard_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_TICK_CLIPBOARD",
            "",
            64,
            64,
            true,
        )
        .expect("Tick clipboard probe should initialize");
    let mut clipboard = SentinelClipboard {
        text: Some("sentinel".into()),
    };
    let clipboard_error = clipboard_pool
        .dispatch_input_event_with_action_and_clipboard(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::Tick,
            64,
            64,
            true,
            &mut clipboard,
        )
        .expect_err("Tick must not authorize clipboard access");
    println!("CAT-13 Tick clipboard request rejected => {clipboard_error}");
    assert!(matches!(
        clipboard_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(clipboard_pool.worker_pid(context.tab_id).is_none());
    assert_eq!(clipboard.text.as_deref(), Some("sentinel"));
}

// Category 14: One-shot IPC capabilities bind navigation and form actions to one dispatch.

#[test]
fn adversarial_14_navigation_and_form_actions_are_bound_to_one_dispatch() {
    let clock = Rc::new(RealClock::new());
    let context = TabSecurityContext::from_document_url(
        114,
        Url::parse("https://action-capability-probe.example/").unwrap(),
        None,
        Rc::new(RefCell::new(CookieJar::with_clock(clock.clone()))),
        Rc::new(RefCell::new(HstsCache::new())),
    );
    let click = || RendererInputEvent::ClickAt {
        x: 1,
        y: 1,
        shift: false,
    };

    for (mode, label) in [
        ("PROBE_NAVIGATION_STALE_PREQUEUE", "navigation"),
        ("PROBE_FORM_STALE_PREQUEUE", "form submission"),
    ] {
        let mut pool = TabRendererPool::new(probe_bin(), 1);
        pool.render_tab(context.tab_id, &context, None, mode, "", 64, 64, true)
            .unwrap_or_else(|error| panic!("{label} stale-prequeue render failed: {error}"));
        let error = pool
            .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
            .expect_err(&format!(
                "stale same-tab {label} must not borrow a later click"
            ));
        println!("CAT-14 Stale {label} rejected => {error}");
        assert!(matches!(
            pool.state(context.tab_id),
            Some(RendererLifecycleState::Crashed { .. })
        ));
        assert!(pool.worker_pid(context.tab_id).is_none());
    }

    // Reproduce the exact stale-queue sequence with a genuinely issued token:
    // dispatch A -> RenderResult -> action carrying token A -> dispatch B.
    for (mode, label) in [
        ("PROBE_NAVIGATION_RENDER_THEN_STALE", "navigation"),
        ("PROBE_FORM_RENDER_THEN_STALE", "form submission"),
    ] {
        let mut pool = TabRendererPool::new(probe_bin(), 1);
        pool.render_tab(context.tab_id, &context, None, mode, "", 64, 64, true)
            .unwrap_or_else(|error| panic!("{label} render-then-stale probe failed: {error}"));
        let first = pool
            .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
            .expect("the first dispatch should return its RenderResult before the queued action");
        assert!(matches!(
            first,
            browser_engine::broker::TabInputOutcome::Rendered(_)
        ));
        let error = pool
            .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
            .expect_err(&format!(
                "a stale {label} carrying the previous valid token must not borrow dispatch B"
            ));
        println!("CAT-14 Prior-token stale {label} rejected after RenderResult => {error}");
        assert!(matches!(
            pool.state(context.tab_id),
            Some(RendererLifecycleState::Crashed { .. })
        ));
        assert!(pool.worker_pid(context.tab_id).is_none());
    }

    // NavigationRequest uses the same one-shot dispatch binding as FormSubmission.
    let mut wrong_token_navigation_pool = TabRendererPool::new(probe_bin(), 1);
    wrong_token_navigation_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_NAVIGATION_WRONG_TOKEN",
            "",
            64,
            64,
            true,
        )
        .expect("wrong-token navigation probe should initialize");
    let wrong_token_navigation_error = wrong_token_navigation_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect_err("a wrong navigation capability must be rejected");
    println!("CAT-14 Wrong navigation token rejected => {wrong_token_navigation_error}");
    assert!(matches!(
        wrong_token_navigation_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(wrong_token_navigation_pool
        .worker_pid(context.tab_id)
        .is_none());

    let mut wrong_tab_navigation_pool = TabRendererPool::new(probe_bin(), 1);
    wrong_tab_navigation_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_NAVIGATION_WRONG_TAB",
            "",
            64,
            64,
            true,
        )
        .expect("wrong-tab navigation probe should initialize");
    let wrong_tab_navigation_error = wrong_tab_navigation_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect_err("a navigation response for another tab must be rejected");
    println!("CAT-14 Wrong navigation tab rejected => {wrong_tab_navigation_error}");
    assert!(matches!(
        wrong_tab_navigation_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(wrong_tab_navigation_pool
        .worker_pid(context.tab_id)
        .is_none());

    let mut valid_navigation_pool = TabRendererPool::new(probe_bin(), 1);
    valid_navigation_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_NAVIGATION_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("valid-current-dispatch navigation probe should initialize");
    let valid_navigation = valid_navigation_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect("the current per-dispatch token and tab should authorize navigation");
    assert!(matches!(
        valid_navigation,
        browser_engine::broker::TabInputOutcome::NavigationRequested(_)
    ));
    assert!(valid_navigation_pool.worker_pid(context.tab_id).is_some());

    let mut duplicate_navigation_pool = TabRendererPool::new(probe_bin(), 1);
    duplicate_navigation_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_NAVIGATION_DUPLICATE",
            "",
            64,
            64,
            true,
        )
        .expect("duplicate-navigation probe should initialize");
    let first_navigation = duplicate_navigation_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect("first current-dispatch navigation should be accepted");
    assert!(matches!(
        first_navigation,
        browser_engine::broker::TabInputOutcome::NavigationRequested(_)
    ));
    let duplicate_navigation_error = duplicate_navigation_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect_err("a duplicate navigation response must not authorize a second dispatch");
    println!("CAT-14 Duplicate navigation response rejected => {duplicate_navigation_error}");
    assert!(matches!(
        duplicate_navigation_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(duplicate_navigation_pool
        .worker_pid(context.tab_id)
        .is_none());

    let mut no_gesture_navigation_pool = TabRendererPool::new(probe_bin(), 1);
    no_gesture_navigation_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_NAVIGATION_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("non-gesture navigation probe should initialize");
    let no_gesture_navigation_error = no_gesture_navigation_pool
        .dispatch_input_event_with_action(
            context.tab_id,
            &context,
            None,
            RendererInputEvent::KeyDown {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
            64,
            64,
            true,
        )
        .expect_err("an unrelated KeyDown must not authorize navigation");
    println!("CAT-14 Non-gesture navigation rejected => {no_gesture_navigation_error}");
    assert!(matches!(
        no_gesture_navigation_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(no_gesture_navigation_pool
        .worker_pid(context.tab_id)
        .is_none());

    let mut wrong_token_pool = TabRendererPool::new(probe_bin(), 1);
    wrong_token_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_WRONG_TOKEN",
            "",
            64,
            64,
            true,
        )
        .expect("wrong-token form probe should initialize");
    let wrong_token_error = wrong_token_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect_err("a wrong per-dispatch token must be rejected");
    println!("CAT-14 Wrong action token rejected => {wrong_token_error}");
    assert!(matches!(
        wrong_token_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(wrong_token_pool.worker_pid(context.tab_id).is_none());

    // Positive control: the exact token and tab supplied with this click are accepted.
    let mut valid_pool = TabRendererPool::new(probe_bin(), 1);
    valid_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_ON_INPUT",
            "",
            64,
            64,
            true,
        )
        .expect("valid-current-dispatch form probe should initialize");
    let valid = valid_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect("the current per-dispatch token and tab should authorize the action");
    assert!(matches!(
        valid,
        browser_engine::broker::TabInputOutcome::FormSubmission(_)
    ));
    assert!(valid_pool.worker_pid(context.tab_id).is_some());

    // A duplicate response with the first dispatch's token cannot be reused by the next click.
    let mut duplicate_pool = TabRendererPool::new(probe_bin(), 1);
    duplicate_pool
        .render_tab(
            context.tab_id,
            &context,
            None,
            "PROBE_FORM_SUBMISSION_DUPLICATE",
            "",
            64,
            64,
            true,
        )
        .expect("duplicate-token form probe should initialize");
    let first = duplicate_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect("first current-dispatch action should be accepted");
    assert!(matches!(
        first,
        browser_engine::broker::TabInputOutcome::FormSubmission(_)
    ));
    let duplicate_error = duplicate_pool
        .dispatch_input_event_with_action(context.tab_id, &context, None, click(), 64, 64, true)
        .expect_err("a duplicate action response must not authorize a second dispatch");
    println!("CAT-14 Duplicate action response rejected => {duplicate_error}");
    assert!(matches!(
        duplicate_pool.state(context.tab_id),
        Some(RendererLifecycleState::Crashed { .. })
    ));
    assert!(duplicate_pool.worker_pid(context.tab_id).is_none());

    // Only unmodified Enter/Space are submit-activation keys. Other or modified
    // KeyDown events receive no form-action capability.
    let non_submit_keys = [
        (
            "letter",
            RendererInputEvent::KeyDown {
                key: "a".into(),
                shift: false,
                ctrl: false,
                alt: false,
            },
        ),
        (
            "Shift+Enter",
            RendererInputEvent::KeyDown {
                key: "Enter".into(),
                shift: true,
                ctrl: false,
                alt: false,
            },
        ),
        (
            "Ctrl+Space",
            RendererInputEvent::KeyDown {
                key: " ".into(),
                shift: false,
                ctrl: true,
                alt: false,
            },
        ),
    ];
    for (label, event) in non_submit_keys {
        let mut keydown_pool = TabRendererPool::new(probe_bin(), 1);
        keydown_pool
            .render_tab(
                context.tab_id,
                &context,
                None,
                "PROBE_FORM_SUBMISSION_ON_INPUT",
                "",
                64,
                64,
                true,
            )
            .expect("non-submit-key form probe should initialize");
        let keydown_error = keydown_pool
            .dispatch_input_event_with_action(context.tab_id, &context, None, event, 64, 64, true)
            .expect_err(&format!("{label} must not authorize form submission"));
        println!("CAT-14 {label} rejected => {keydown_error}");
        assert!(matches!(
            keydown_pool.state(context.tab_id),
            Some(RendererLifecycleState::Crashed { .. })
        ));
        assert!(keydown_pool.worker_pid(context.tab_id).is_none());
    }
}

// ── G10: Native Linux Kernel Enforcement ────────────────────────────────────

/// Confinement checked against the running kernel rather than the worker's own
/// report: `/proc` read from the Broker side, and raw syscalls compared between
/// an unconfined and a confined copy of the same probe.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod g10_linux {
    use super::*;
    use std::collections::BTreeMap;
    use std::os::unix::fs::MetadataExt;
    use std::time::Instant;

    const EPERM: i64 = -1;
    const SIGKILL: u32 = 9;

    /// Host policy may already refuse these to an unprivileged process, so an
    /// `EPERM` from the unconfined control is not a broken control.
    const HOST_RESTRICTED: &[&str] = &["io_uring_setup", "bpf", "perf_event_open", "userfaultfd"];

    fn parse_results(report: &str) -> BTreeMap<String, i64> {
        report
            .split_whitespace()
            .map(|entry| {
                let (name, ret) = entry.split_once('=').expect("name=ret");
                (name.to_string(), ret.parse().expect("numeric result"))
            })
            .collect()
    }

    fn proc_file(pid: u32, name: &str) -> String {
        fs::read_to_string(format!("/proc/{pid}/{name}"))
            .unwrap_or_else(|err| panic!("read /proc/{pid}/{name}: {err}"))
    }

    fn status_field(status: &str, key: &str) -> String {
        status
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(':'))
            .unwrap_or_else(|| panic!("{key} missing from /proc status"))
            .trim()
            .to_string()
    }

    /// Soft and hard value of one `/proc/<pid>/limits` row.
    fn limit(pid: u32, row: &str) -> (String, String) {
        let limits = proc_file(pid, "limits");
        let values = limits
            .lines()
            .find_map(|line| line.strip_prefix(row))
            .unwrap_or_else(|| panic!("{row} missing from /proc limits"));
        let mut values = values.split_whitespace().map(str::to_string);
        (values.next().unwrap(), values.next().unwrap())
    }

    /// A same-user process outside the sandbox that the probes may attack.
    struct Victim(Child);

    impl Victim {
        fn spawn() -> Self {
            Self(Command::new("sleep").arg("60").spawn().expect("sleep"))
        }

        fn pid(&self) -> u32 {
            self.0.id()
        }

        fn is_alive(&mut self) -> bool {
            self.0.try_wait().unwrap().is_none()
        }
    }

    impl Drop for Victim {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn g10_01_proc_shows_production_worker_confined() {
        let mut pool = TabRendererPool::new(worker_bin(), 1);
        let rep = pool.ensure_ready(1).expect("confined worker").clone();
        let pid = pool.worker_pid(1).unwrap();

        // A filter installed on one thread does not cover threads that already
        // exist, so every task has to show it.
        let tasks: Vec<_> = fs::read_dir(format!("/proc/{pid}/task"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(!tasks.is_empty());
        for task in &tasks {
            let status = proc_file(pid, &format!("task/{task}/status"));
            let nnp = status_field(&status, "NoNewPrivs");
            let seccomp = status_field(&status, "Seccomp");
            let caps = status_field(&status, "CapEff");
            println!(
                "G10-01 pid={pid} task={task} NoNewPrivs={nnp} Seccomp={seccomp} CapEff={caps}"
            );
            assert_eq!(nnp, "1");
            assert_eq!(seccomp, "2", "SECCOMP_MODE_FILTER");
        }

        // /proc entries of a non-dumpable process belong to root.
        let own_uid = fs::metadata("/proc/self/status").unwrap().uid();
        let worker_uid = fs::metadata(format!("/proc/{pid}/status")).unwrap().uid();
        println!("G10-01 /proc owner: test={own_uid} worker={worker_uid} (0 = non-dumpable)");
        assert_eq!(worker_uid, 0, "worker must be non-dumpable");

        let defaults = ConfinementConfig::for_tab(1);
        for (row, expected) in [
            ("Max cpu time", defaults.cpu_time_limit_ms / 1000),
            ("Max file size", 0),
            ("Max core file size", 0),
            ("Max open files", 32),
            ("Max address space", defaults.memory_limit_bytes as u64),
        ] {
            let (soft, hard) = limit(pid, row);
            println!("G10-01 rlimit {row}: soft={soft} hard={hard}");
            assert_eq!((soft, hard), (expected.to_string(), expected.to_string()));
        }

        // Namespaces depend on host policy. Whatever the worker claims must
        // match what the Broker can see, and a fallback must be reported.
        for (ns, claimed) in [
            ("user", Some(rep.linux_user_namespace_isolated)),
            ("net", Some(rep.linux_net_namespace_isolated)),
            ("ipc", None),
            ("mnt", None),
        ] {
            let broker = fs::read_link(format!("/proc/self/ns/{ns}")).unwrap();
            let worker = fs::read_link(format!("/proc/{pid}/ns/{ns}"));
            println!("G10-01 ns/{ns}: broker={broker:?} worker={worker:?} claimed={claimed:?}");
            if let (Ok(worker), Some(claimed)) = (worker, claimed) {
                assert_eq!(worker != broker, claimed, "{ns} namespace telemetry");
            }
        }
        println!("G10-01 limitations: {:?}", rep.limitations);
        assert!(rep.linux_net_namespace_isolated || !rep.limitations.is_empty());
    }

    #[test]
    fn g10_02_seccomp_denies_each_forbidden_syscall() {
        let (_, control) = UnconfinedProbe::spawn().run_probe("raw_syscalls", "");
        let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(301));
        assert_live_confinement(&rep);
        let (_, confined) = run_confined_probe(&mut child, "raw_syscalls", "");

        let control = parse_results(&control);
        let confined = parse_results(&confined);
        assert!(control.keys().eq(confined.keys()));
        let mut failures = Vec::new();
        for (name, confined_ret) in &confined {
            let control_ret = control[name];
            println!("G10-02 {name:<20} unconfined={control_ret:<8} confined={confined_ret}");
            if *confined_ret != EPERM {
                failures.push(format!("{name} not denied: {confined_ret}"));
            }
            if control_ret == EPERM && !HOST_RESTRICTED.contains(&name.as_str()) {
                failures.push(format!("{name} control cannot tell seccomp from the host"));
            }
        }
        println!("G10-02 {} syscalls checked", confined.len());
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[test]
    fn g10_03_renderer_cannot_signal_or_limit_other_processes() {
        // Positive control: without the filter, both attacks work.
        let mut victim = Victim::spawn();
        let (_, control) = UnconfinedProbe::spawn()
            .run_probe("raw_target_pid", &format!("{}|{SIGKILL}", victim.pid()));
        println!("G10-03 unconfined -> process: {control}");
        assert!(parse_results(&control).values().all(|ret| *ret == 0));
        assert!(!victim.0.wait().unwrap().success(), "control must kill");

        let (mut attacker, rep) = spawn_confined_probe(ConfinementConfig::for_tab(302));
        assert_live_confinement(&rep);

        let mut victim = Victim::spawn();
        let (mut sibling, _) = spawn_confined_probe(ConfinementConfig::for_tab(303));
        // The Broker is this test process, so it only gets the null signal.
        for (label, pid, signal) in [
            ("process", victim.pid(), SIGKILL),
            ("sibling Renderer", sibling.pid(), SIGKILL),
            ("Broker", std::process::id(), 0),
        ] {
            let limit_before = limit(pid, "Max open files");
            let (_, denied) =
                run_confined_probe(&mut attacker, "raw_target_pid", &format!("{pid}|{signal}"));
            println!("G10-03 confined -> {label}: {denied}");
            assert!(
                parse_results(&denied).values().all(|ret| *ret == EPERM),
                "{label}: {denied}"
            );
            assert_eq!(limit(pid, "Max open files"), limit_before);
        }
        assert!(victim.is_alive());
        sibling.handshake(7).expect("sibling Renderer must survive");

        // What the runtime needs still works, without loosening its own limits.
        let (_, own) = run_confined_probe(&mut attacker, "raw_self", "");
        println!("G10-03 confined -> itself: {own}");
        let own = parse_results(&own);
        assert_eq!((own["prlimit64_get"], own["nofile"]), (0, 32));
        assert_eq!(own["prlimit64_set"], EPERM);
        assert_eq!(own["tgkill"], 0);
    }

    #[test]
    fn g10_04_kernel_cpu_limit_kills_hung_worker() {
        let mut cfg = ConfinementConfig::for_tab(304);
        cfg.cpu_time_limit_ms = 1_000;
        let (mut child, _) = spawn_confined_probe(cfg);
        let started = Instant::now();
        child
            .send(&BrokerToRenderer::RenderDocument {
                tab_id: 304,
                url: "probe://cpu_hang".into(),
                html: String::new(),
                css: String::new(),
                width: 64,
                height: 64,
                return_pixels: false,
            })
            .unwrap();
        // The Broker only waits here: a closed pipe means the kernel ended it.
        let err = child.recv_timeout(Duration::from_secs(20)).unwrap_err();
        println!(
            "G10-04 RLIMIT_CPU=1s => {err} after {:?}",
            started.elapsed()
        );
        assert!(matches!(err, IpcError::BrokenPipe(_)), "{err}");
    }

    #[test]
    fn g10_05_seccomp_kills_foreign_architecture_syscalls() {
        let request = BrokerToRenderer::RenderDocument {
            tab_id: 1,
            url: "probe://raw_ia32_getpid".into(),
            html: String::new(),
            css: String::new(),
            width: 64,
            height: 64,
            return_pixels: false,
        };

        let mut control = UnconfinedProbe::spawn();
        let (msg_type, payload) = encode_broker_message(&request).unwrap();
        write_raw_frame(&mut control.stdin, msg_type, &payload).unwrap();
        let reply = control.reader.recv_renderer_timeout(Duration::from_secs(5));
        match &reply {
            Ok(RendererToBroker::Error { message, .. }) => {
                println!("G10-05 unconfined int 0x80: {message}");
                assert_eq!(*message, format!("ia32_getpid={}", control.pid()));
            }
            _ => println!("G10-05 host kernel has no IA-32 entry; control unavailable: {reply:?}"),
        }

        let (mut child, rep) = spawn_confined_probe(ConfinementConfig::for_tab(305));
        assert_live_confinement(&rep);
        child.send(&request).unwrap();
        let err = child.recv_timeout(Duration::from_secs(5)).unwrap_err();
        println!("G10-05 confined int 0x80 => {err}");
        assert!(matches!(err, IpcError::BrokenPipe(_)), "{err}");
    }
}
