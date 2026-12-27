//! Cross-platform OS-level process confinement for untrusted Renderer workers.
//!
//! Combines kernel-enforced sandboxing primitives rather than relying on
//! process separation alone:
//! - **Windows (`windows.rs`)**: Capabilityless per-renderer **AppContainer**
//!   (`CreateAppContainerProfile`, `CapabilityCount = 0`), mitigation policy
//!   attributes (`WIN32K_SYSTEM_CALL_DISABLE`, `PROHIBIT_DYNAMIC_CODE`,
//!   `EXTENSION_POINT_DISABLE`, `CHILD_PROCESS_RESTRICTED`), explicit pipe
//!   `HANDLE_LIST`, and **Job Object** (`ACTIVE_PROCESS`, `KILL_ON_JOB_CLOSE`,
//!   `PROCESS_MEMORY`, `JOB_TIME`, `JOB_OBJECT_UILIMIT_ALL`), with honest
//!   telemetry and Restricted-Token Low-IL fallback if AppContainer creation
//!   fails.
//! - **Linux (`linux.rs`)**: Child `pre_exec` fd hygiene, `PR_SET_DUMPABLE=0`,
//!   namespace `unshare` (`CLONE_NEWUSER|NEWNET|NEWIPC|NEWNS` when permitted by
//!   host kernel), `PR_SET_NO_NEW_PRIVS=1`, `RLIMIT_*` caps, and a worker-side
//!   strict **`seccomp-bpf` allowlist** (`SECCOMP_SET_MODE_FILTER` returning
//!   `EPERM` on filesystem/network/exec/ptrace syscalls).

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "windows")]
pub mod windows;
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
mod fallback {
    use std::time::Duration;

    use crate::ipc::{IpcError, TimedFrameReader};
    pub struct UnsupportedProcess;
    impl UnsupportedProcess {
        pub fn write_frame_timeout(
            &mut self,
            _msg_type: u16,
            _payload: &[u8],
            _timeout: Duration,
        ) -> Result<(), IpcError> {
            Err(IpcError::BrokenPipe("unsupported platform".into()))
        }
        pub fn reader(&self) -> &TimedFrameReader {
            unreachable!()
        }
        pub fn terminate_now(&mut self) {}
        pub fn try_exit_code(&mut self) -> Option<i32> {
            None
        }
    }
}

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::ipc::{
    decode_renderer_message, encode_broker_message, write_raw_frame, BrokerToRenderer, IpcError,
    RendererToBroker, TimedFrameReader, DEFAULT_IPC_TIMEOUT,
};

/// Configuration governing OS confinement & resource limits for one worker.
#[derive(Debug, Clone)]
pub struct ConfinementConfig {
    /// Stable per-instance identifier (e.g., `"tab-1"`).
    pub instance_id: String,
    /// Memory cap in bytes enforced via Win32 Job Object or Linux `RLIMIT_AS`.
    pub memory_limit_bytes: usize,
    /// User/CPU time cap in milliseconds (`0` disables OS CPU limit).
    pub cpu_time_limit_ms: u64,
    /// Maximum concurrent active processes inside the sandbox (`1` blocks children).
    pub max_processes: u32,
    /// Enable Windows AppContainer (`CapabilityCount = 0`).
    pub require_appcontainer: bool,
    /// Enable Windows `WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON` & exploit mitigations.
    pub enable_win32k_lockdown: bool,
    /// Enable Linux `seccomp-bpf` filter inside worker.
    pub enable_seccomp: bool,
    /// Attempt Linux `unshare` namespace isolation in child `pre_exec`.
    pub enable_namespaces: bool,
    /// Default IPC response timeout enforced by Broker.
    pub ipc_timeout: Duration,
}

impl ConfinementConfig {
    pub fn for_tab(tab_id: u64) -> Self {
        Self {
            instance_id: format!("tab-{tab_id}"),
            memory_limit_bytes: 256 * 1024 * 1024,
            cpu_time_limit_ms: 15_000,
            max_processes: 1,
            require_appcontainer: true,
            enable_win32k_lockdown: true,
            enable_seccomp: true,
            enable_namespaces: true,
            ipc_timeout: DEFAULT_IPC_TIMEOUT,
        }
    }
}

/// Live OS confinement telemetry queried from the worker kernel context.
///
/// Limitations are recorded explicitly; fallback states are never concealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfinementReport {
    pub platform: String,
    pub pid: u32,
    pub confined: bool,
    pub windows_appcontainer_active: bool,
    pub windows_appcontainer_sid: Option<String>,
    pub windows_restricted_token: bool,
    pub windows_enabled_privileges: usize,
    pub windows_integrity_rid: u32,
    pub windows_win32k_disabled: bool,
    pub windows_dynamic_code_disabled: bool,
    pub windows_child_process_restricted: bool,
    pub windows_job_ui_restricted: bool,
    pub linux_no_new_privs: bool,
    pub linux_seccomp_active: bool,
    pub linux_net_namespace_isolated: bool,
    pub linux_user_namespace_isolated: bool,
    pub limitations: Vec<String>,
}

impl Default for ConfinementReport {
    fn default() -> Self {
        Self {
            platform: std::env::consts::OS.to_string(),
            pid: 0,
            confined: false,
            windows_appcontainer_active: false,
            windows_appcontainer_sid: None,
            windows_restricted_token: false,
            windows_enabled_privileges: 0,
            windows_integrity_rid: 0,
            windows_win32k_disabled: false,
            windows_dynamic_code_disabled: false,
            windows_child_process_restricted: false,
            windows_job_ui_restricted: false,
            linux_no_new_privs: false,
            linux_seccomp_active: false,
            linux_net_namespace_isolated: false,
            linux_user_namespace_isolated: false,
            limitations: Vec::new(),
        }
    }
}

impl ConfinementReport {
    pub fn to_json_line(&self) -> String {
        fn esc(s: &str) -> String {
            s.replace('\\', "\\\\").replace('"', "\\\"")
        }
        let ac_sid = match &self.windows_appcontainer_sid {
            Some(s) => format!("\"{}\"", esc(s)),
            None => "null".to_string(),
        };
        let lims: Vec<String> = self
            .limitations
            .iter()
            .map(|l| format!("\"{}\"", esc(l)))
            .collect();
        format!(
            concat!(
                "{{",
                "\"platform\":\"{}\",",
                "\"pid\":{},",
                "\"confined\":{},",
                "\"win_appcontainer\":{},",
                "\"win_ac_sid\":{},",
                "\"win_restricted\":{},",
                "\"win_privs\":{},",
                "\"win_il_rid\":{},",
                "\"win_win32k_off\":{},",
                "\"win_dyn_code_off\":{},",
                "\"win_no_child\":{},",
                "\"win_job_uilimit\":{},",
                "\"linux_nnp\":{},",
                "\"linux_seccomp\":{},",
                "\"linux_net_ns\":{},",
                "\"linux_user_ns\":{},",
                "\"limitations\":[{}]",
                "}}"
            ),
            esc(&self.platform),
            self.pid,
            self.confined,
            self.windows_appcontainer_active,
            ac_sid,
            self.windows_restricted_token,
            self.windows_enabled_privileges,
            self.windows_integrity_rid,
            self.windows_win32k_disabled,
            self.windows_dynamic_code_disabled,
            self.windows_child_process_restricted,
            self.windows_job_ui_restricted,
            self.linux_no_new_privs,
            self.linux_seccomp_active,
            self.linux_net_namespace_isolated,
            self.linux_user_namespace_isolated,
            lims.join(",")
        )
    }

    pub fn from_json_line(line: &str) -> Option<Self> {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return None;
        }
        let mut rep = Self::default();
        rep.platform = extract_json_str(trimmed, "\"platform\":").unwrap_or_default();
        rep.pid = extract_json_num(trimmed, "\"pid\":").unwrap_or(0) as u32;
        rep.confined = extract_json_bool(trimmed, "\"confined\":").unwrap_or(false);
        rep.windows_appcontainer_active =
            extract_json_bool(trimmed, "\"win_appcontainer\":").unwrap_or(false);
        rep.windows_appcontainer_sid = extract_json_str_opt(trimmed, "\"win_ac_sid\":");
        rep.windows_restricted_token =
            extract_json_bool(trimmed, "\"win_restricted\":").unwrap_or(false);
        rep.windows_enabled_privileges =
            extract_json_num(trimmed, "\"win_privs\":").unwrap_or(0) as usize;
        rep.windows_integrity_rid =
            extract_json_num(trimmed, "\"win_il_rid\":").unwrap_or(0) as u32;
        rep.windows_win32k_disabled =
            extract_json_bool(trimmed, "\"win_win32k_off\":").unwrap_or(false);
        rep.windows_dynamic_code_disabled =
            extract_json_bool(trimmed, "\"win_dyn_code_off\":").unwrap_or(false);
        rep.windows_child_process_restricted =
            extract_json_bool(trimmed, "\"win_no_child\":").unwrap_or(false);
        rep.windows_job_ui_restricted =
            extract_json_bool(trimmed, "\"win_job_uilimit\":").unwrap_or(false);
        rep.linux_no_new_privs = extract_json_bool(trimmed, "\"linux_nnp\":").unwrap_or(false);
        rep.linux_seccomp_active =
            extract_json_bool(trimmed, "\"linux_seccomp\":").unwrap_or(false);
        rep.linux_net_namespace_isolated =
            extract_json_bool(trimmed, "\"linux_net_ns\":").unwrap_or(false);
        rep.linux_user_namespace_isolated =
            extract_json_bool(trimmed, "\"linux_user_ns\":").unwrap_or(false);
        if let Some(arr) = extract_json_array(trimmed, "\"limitations\":") {
            rep.limitations = arr;
        }
        Some(rep)
    }
}

fn extract_json_value_slice<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let idx = json.find(key)?;
    Some(json[idx + key.len()..].trim_start())
}

fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let rest = extract_json_value_slice(json, key)?;
    if rest.starts_with("true") {
        Some(true)
    } else if rest.starts_with("false") {
        Some(false)
    } else {
        None
    }
}

fn extract_json_num(json: &str, key: &str) -> Option<u64> {
    let rest = extract_json_value_slice(json, key)?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse::<u64>().ok()
}

fn extract_json_str_opt(json: &str, key: &str) -> Option<String> {
    let rest = extract_json_value_slice(json, key)?;
    if rest.starts_with("null") {
        return None;
    }
    extract_json_str(json, key)
}

fn extract_json_str(json: &str, key: &str) -> Option<String> {
    let rest = extract_json_value_slice(json, key)?;
    let after_quote = rest.strip_prefix('"')?;
    let mut out = String::new();
    let mut chars = after_quote.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return Some(out),
            '\\' => {
                if let Some(esc) = chars.next() {
                    out.push(esc);
                }
            }
            c => out.push(c),
        }
    }
    None
}

fn extract_json_array(json: &str, key: &str) -> Option<Vec<String>> {
    let rest = extract_json_value_slice(json, key)?;
    let inner = rest.strip_prefix('[')?;
    let end = inner.find(']')?;
    let body = inner[..end].trim();
    if body.is_empty() {
        return Some(Vec::new());
    }
    let mut items = Vec::new();
    let mut cur = body;
    while let Some(q1) = cur.find('"') {
        let after = &cur[q1 + 1..];
        let mut s = String::new();
        let mut chars = after.char_indices();
        let mut consumed = after.len();
        while let Some((idx, ch)) = chars.next() {
            if ch == '\\' {
                if let Some((_, esc)) = chars.next() {
                    s.push(esc);
                }
            } else if ch == '"' {
                consumed = idx + 1;
                break;
            } else {
                s.push(ch);
            }
        }
        items.push(s);
        cur = &after[consumed..];
    }
    Some(items)
}

/// Platform-neutral handle to a live confined child process communicating over
/// framed stdin/stdout IPC.
pub struct ConfinedChild {
    pid: u32,
    timeout: Duration,
    launch_report: ConfinementReport,
    #[cfg(target_os = "windows")]
    inner: windows::WindowsConfinedProcess,
    #[cfg(target_os = "linux")]
    inner: linux::LinuxConfinedProcess,
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    inner: fallback::UnsupportedProcess,
}

impl ConfinedChild {
    /// Spawn `worker_exe` inside strict OS confinement with `config`.
    pub fn spawn(worker_exe: &Path, config: &ConfinementConfig) -> io::Result<Self> {
        #[cfg(target_os = "windows")]
        {
            let (inner, pid, launch_report) =
                windows::WindowsConfinedProcess::spawn(worker_exe, config)?;
            Ok(Self {
                pid,
                timeout: config.ipc_timeout,
                launch_report,
                inner,
            })
        }
        #[cfg(target_os = "linux")]
        {
            let (inner, pid, launch_report) =
                linux::LinuxConfinedProcess::spawn(worker_exe, config)?;
            Ok(Self {
                pid,
                timeout: config.ipc_timeout,
                launch_report,
                inner,
            })
        }
        #[cfg(not(any(target_os = "windows", target_os = "linux")))]
        {
            let _ = (worker_exe, config);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "OS renderer sandbox only implemented on Windows and Linux",
            ))
        }
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn timeout(&self) -> Duration {
        self.timeout
    }

    pub fn launch_report(&self) -> &ConfinementReport {
        &self.launch_report
    }

    /// Send one validated Broker message to the confined worker using the
    /// configured default IPC timeout.
    pub fn send(&mut self, msg: &BrokerToRenderer) -> Result<(), IpcError> {
        self.send_with_timeout(msg, self.timeout)
    }

    /// Send one validated Broker message to the confined worker with an
    /// explicit wall-clock write timeout.
    pub fn send_with_timeout(
        &mut self,
        msg: &BrokerToRenderer,
        timeout: Duration,
    ) -> Result<(), IpcError> {
        let (msg_type, payload) = encode_broker_message(msg)?;
        self.inner.write_frame_timeout(msg_type, &payload, timeout)
    }

    /// Receive one validated Renderer message with Broker-enforced wall-clock timeout.
    pub fn recv_timeout(&mut self, timeout: Duration) -> Result<RendererToBroker, IpcError> {
        self.inner.reader().recv_renderer_timeout(timeout)
    }

    /// Receive one raw frame without role decode (used in negative tests).
    pub fn recv_raw_timeout(
        &mut self,
        timeout: Duration,
    ) -> Result<crate::ipc::RawFrame, IpcError> {
        self.inner.reader().recv_raw_timeout(timeout)
    }

    /// Send a raw frame header+payload directly using the configured default
    /// IPC timeout (used in IPC negative tests).
    pub fn send_raw(&mut self, msg_type: u16, payload: &[u8]) -> Result<(), IpcError> {
        self.send_raw_with_timeout(msg_type, payload, self.timeout)
    }

    /// Send a raw frame header+payload directly with an explicit write timeout.
    pub fn send_raw_with_timeout(
        &mut self,
        msg_type: u16,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), IpcError> {
        self.inner.write_frame_timeout(msg_type, payload, timeout)
    }

    /// Perform a single `Ping` / `Pong` handshake, updating launch telemetry with
    /// live kernel facts reported from inside the worker.
    pub fn handshake(&mut self, nonce: u64) -> Result<ConfinementReport, IpcError> {
        let deadline = Instant::now() + self.timeout;
        let send_remaining = deadline.saturating_duration_since(Instant::now());
        if send_remaining.is_zero() {
            return Err(IpcError::TimedOut(self.timeout));
        }
        self.send_with_timeout(&BrokerToRenderer::Ping { nonce }, send_remaining)?;
        let recv_remaining = deadline.saturating_duration_since(Instant::now());
        if recv_remaining.is_zero() {
            return Err(IpcError::TimedOut(self.timeout));
        }
        match self.recv_timeout(recv_remaining)? {
            RendererToBroker::Pong {
                nonce: got,
                pid,
                confinement_json,
            } => {
                if got != nonce {
                    return Err(IpcError::BrokenPipe(format!(
                        "ping nonce mismatch: expected {nonce}, got {got}"
                    )));
                }
                let mut rep =
                    ConfinementReport::from_json_line(&confinement_json).ok_or_else(|| {
                        IpcError::BrokenPipe(
                            "renderer returned a malformed confinement report".into(),
                        )
                    })?;
                if rep.pid == 0 {
                    rep.pid = pid;
                }
                for lim in &self.launch_report.limitations {
                    if !rep.limitations.contains(lim) {
                        rep.limitations.push(lim.clone());
                    }
                }
                if self.launch_report.windows_job_ui_restricted {
                    rep.windows_job_ui_restricted = true;
                }
                if self.launch_report.windows_appcontainer_active
                    && !rep.windows_appcontainer_active
                {
                    rep.windows_appcontainer_sid =
                        self.launch_report.windows_appcontainer_sid.clone();
                }
                Ok(rep)
            }
            other => Err(IpcError::BrokenPipe(format!(
                "expected Pong during handshake, got {other:?}"
            ))),
        }
    }

    /// Immediately terminate the confined worker and its OS job/process group.
    pub fn terminate_now(&mut self) {
        self.inner.terminate_now();
    }

    /// Check whether the confined OS process has already exited.
    pub fn try_exit_code(&mut self) -> Option<i32> {
        self.inner.try_exit_code()
    }
}

/// Apply worker-side OS lockdown at binary startup (`seccomp-bpf` on Linux; no-op
/// on Windows since AppContainer/Mitigations/Job apply at `CreateProcessW`).
pub fn apply_worker_lockdown_at_startup(config_enable_seccomp: bool) -> ConfinementReport {
    #[cfg(target_os = "windows")]
    {
        let _ = config_enable_seccomp;
        windows::probe_worker_confinement()
    }
    #[cfg(target_os = "linux")]
    {
        linux::apply_worker_seccomp_and_probe(config_enable_seccomp)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux")))]
    {
        let _ = config_enable_seccomp;
        ConfinementReport::default()
    }
}

#[allow(dead_code)]
fn _keep_imports(_: &TimedFrameReader, _: &fn(&mut Vec<u8>, u16, &[u8]) -> Result<(), IpcError>) {
    let _ = write_raw_frame::<Vec<u8>>;
    let _ = decode_renderer_message;
}

impl ConfinementReport {
    /// Whether the live worker report satisfies the minimum platform-specific
    /// isolation required before any untrusted document is sent to the worker.
    ///
    /// Restricted+LowIL on Windows is useful telemetry, but it is not a
    /// substitute for AppContainer network/filesystem isolation. On Linux,
    /// NO_NEW_PRIVS without the seccomp allowlist is likewise insufficient.
    pub fn satisfies_required_isolation(&self) -> bool {
        match self.platform.as_str() {
            "windows" => {
                self.confined
                    && self.windows_appcontainer_active
                    && self.windows_integrity_rid == 0x1000
                    && self.windows_win32k_disabled
                    && self.windows_dynamic_code_disabled
                    && self.windows_child_process_restricted
                    && self.windows_job_ui_restricted
            }
            "linux" => self.confined && self.linux_no_new_privs && self.linux_seccomp_active,
            _ => false,
        }
    }
}

#[cfg(test)]
mod admission_tests {
    use super::ConfinementReport;

    #[test]
    fn malformed_confinement_report_is_not_accepted() {
        assert!(ConfinementReport::from_json_line("").is_none());
        assert!(ConfinementReport::from_json_line("not-json").is_none());
    }

    #[test]
    fn windows_restricted_low_il_fallback_is_not_admitted() {
        let report = ConfinementReport {
            platform: "windows".into(),
            confined: true,
            windows_restricted_token: true,
            windows_integrity_rid: 0x1000,
            ..ConfinementReport::default()
        };
        assert!(!report.satisfies_required_isolation());
    }

    #[test]
    fn windows_appcontainer_requires_all_mitigations_and_job_limits() {
        let report = ConfinementReport {
            platform: "windows".into(),
            confined: true,
            windows_appcontainer_active: true,
            windows_integrity_rid: 0x1000,
            windows_win32k_disabled: true,
            windows_dynamic_code_disabled: true,
            windows_child_process_restricted: true,
            windows_job_ui_restricted: true,
            ..ConfinementReport::default()
        };
        assert!(report.satisfies_required_isolation());

        let mut missing_integrity = report.clone();
        missing_integrity.windows_integrity_rid = 0;
        assert!(
            !missing_integrity.satisfies_required_isolation(),
            "missing integrity telemetry must not be treated as Low IL"
        );

        let mut medium_integrity = report.clone();
        medium_integrity.windows_integrity_rid = 0x2000;
        assert!(
            !medium_integrity.satisfies_required_isolation(),
            "Medium IL must not satisfy the Low IL admission policy"
        );

        let mut missing_mitigation = report.clone();
        missing_mitigation.windows_win32k_disabled = false;
        assert!(!missing_mitigation.satisfies_required_isolation());

        let mut missing_job_limit = report;
        missing_job_limit.windows_job_ui_restricted = false;
        assert!(!missing_job_limit.satisfies_required_isolation());
    }

    #[test]
    fn linux_requires_both_no_new_privs_and_seccomp() {
        let report = ConfinementReport {
            platform: "linux".into(),
            confined: true,
            linux_no_new_privs: true,
            linux_seccomp_active: true,
            ..ConfinementReport::default()
        };
        assert!(report.satisfies_required_isolation());

        let mut no_seccomp = report.clone();
        no_seccomp.linux_seccomp_active = false;
        assert!(!no_seccomp.satisfies_required_isolation());

        let mut no_nnp = report;
        no_nnp.linux_no_new_privs = false;
        assert!(!no_nnp.satisfies_required_isolation());
    }
}
