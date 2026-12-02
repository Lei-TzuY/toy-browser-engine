//! Live OS-confinement and crash-recovery tests for the M2-R6 Mission D renderer PoC.
//!
//! Strictly lives on `exp/m2-r6-renderer-sandbox-poc` (never merged into PR #291 or `main`).

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use browser_engine::sandbox_poc::ConfinedRendererBroker;

fn worker_bin() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_sandbox_poc_worker"))
}

fn spawn_confined() -> ConfinedRendererBroker {
    ConfinedRendererBroker::spawn(worker_bin()).expect("confined worker should spawn")
}

#[test]
fn positive_confined_worker_renders_html_over_ipc() {
    let mut broker = spawn_confined();
    let summary = broker
        .render_html(
            320,
            200,
            "<!doctype html><html><body><h1>Sandbox IPC</h1><p>Render check</p></body></html>",
        )
        .expect("confined worker should render trusted HTML over IPC");
    assert_eq!(summary.width, 320);
    assert_eq!(summary.height, 200);
    assert!(summary.non_white_pixels > 0, "expected rendered text pixels");
    assert_eq!(summary.sha256_hex.len(), 64);
    assert_eq!(broker.shutdown().unwrap(), "OK shutdown");
}

#[cfg(target_os = "windows")]
#[test]
fn negative_worker_runs_with_restricted_low_integrity_token_and_zero_privileges() {
    let mut broker = spawn_confined();
    let report = broker.probe_token().expect("PROBE_TOKEN should succeed");
    println!("PROBE_TOKEN => {report:?}");
    assert!(report.restricted, "worker token must be restricted");
    assert_eq!(
        report.enabled_privileges, 0,
        "worker token must hold 0 enabled privileges"
    );
    assert!(
        report.integrity_rid <= 0x1000,
        "expected Low/Untrusted IL (<= 0x1000), got {:#x}",
        report.integrity_rid
    );
    let _ = broker.shutdown();
}

#[cfg(target_os = "windows")]
#[test]
fn negative_worker_cannot_write_medium_il_file() {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let probe_path = std::env::temp_dir().join(format!("m2_r6_sandbox_deny_{unique}.txt"));
    let mut broker = spawn_confined();
    let reply = broker
        .round_trip(&format!("PROBE_WRITE {}", probe_path.display()))
        .expect("PROBE_WRITE IPC should reply");
    println!("PROBE_WRITE => {reply}");
    assert!(
        reply.starts_with("DENIED ") && reply.contains("raw=Some(5)"),
        "expected Win32 ERROR_ACCESS_DENIED (5) due to Low IL NO_WRITE_UP, got: {reply}"
    );
    assert!(
        !probe_path.exists(),
        "confined worker must not create Medium-IL file"
    );
    let _ = broker.shutdown();
}

#[cfg(target_os = "windows")]
#[test]
fn negative_worker_cannot_spawn_child_process() {
    let mut broker = spawn_confined();
    let reply = broker
        .round_trip("PROBE_SPAWN")
        .expect("PROBE_SPAWN IPC should reply");
    println!("PROBE_SPAWN => {reply}");
    assert!(
        reply.starts_with("DENIED "),
        "expected Job ACTIVE_PROCESS=1 to deny child creation, got: {reply}"
    );
    let _ = broker.shutdown();
}

#[cfg(target_os = "windows")]
#[test]
fn negative_worker_cannot_read_system_clipboard() {
    // Seed a synthetic text item or simply verify Job UILIMIT_READCLIPBOARD blocks read/open.
    let mut broker = spawn_confined();
    let reply = broker
        .round_trip("PROBE_CLIPBOARD")
        .expect("PROBE_CLIPBOARD IPC should reply");
    println!("PROBE_CLIPBOARD => {reply}");
    assert!(
        reply.starts_with("DENIED "),
        "expected JOB_OBJECT_UILIMIT_ALL/READCLIPBOARD to block clipboard read, got: {reply}"
    );
    let _ = broker.shutdown();
}

#[test]
fn crash_recovery_broker_survives_worker_abort_and_respawns() {
    let mut broker1 = spawn_confined();
    let pre = broker1
        .render_html(240, 120, "<p>before crash</p>")
        .expect("initial render should succeed");
    assert!(pre.non_white_pixels > 0);

    // Trigger genuine abnormal termination (`std::process::abort`) in worker1.
    let crash_err = broker1
        .round_trip("CRASH")
        .expect_err("worker abort must break IPC pipe without panicking Broker");
    println!("CRASH observed by Broker => {crash_err}");
    drop(broker1);

    // Respawn fresh confined worker and verify recovery.
    let mut broker2 = spawn_confined();
    let recovered = broker2
        .render_html(240, 120, "<p>recovered cleanly</p>")
        .expect("respawned worker should render after prior crash");
    assert!(recovered.non_white_pixels > 0);
    assert_eq!(broker2.shutdown().unwrap(), "OK shutdown");
}
