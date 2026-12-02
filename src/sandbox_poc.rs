//! Minimal experimental OS-confined renderer PoC (isolated to `exp/m2-r6-renderer-sandbox-poc`).
//!
//! Demonstrates a length-framed stdin/stdout IPC boundary between a Broker process and a
//! Windows Restricted Token + Low Integrity (`S-1-16-4096`) + Job Object (`ACTIVE_PROCESS=1`,
//! `KILL_ON_JOB_CLOSE`, `PROCESS_MEMORY=256 MiB`, `JOB_OBJECT_UILIMIT_ALL`) renderer worker.
//!
//! NOT sufficient for arbitrary untrusted web browsing or production release without full
//! AppContainer, win32k syscall lockdown, network isolation, and IPC fuzz hardening.

use std::io::{self, Read, Write};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::css::parser::parse_css;
use crate::html::parse_html;
use crate::layout::layout_tree;
use crate::paint::paint;
use crate::style::style_tree;

/// Hard upper bound on a single IPC control frame (`4 MiB`).
pub const MAX_IPC_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Token confinement telemetry reported by a live worker process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenProbeReport {
    pub restricted: bool,
    pub enabled_privileges: usize,
    pub integrity_rid: u32,
}

/// Render summary returned by the confined worker across IPC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderSummary {
    pub width: usize,
    pub height: usize,
    pub non_white_pixels: usize,
    pub sha256_hex: String,
}

/// Write one length-prefixed (`u32` little-endian) IPC frame.
pub fn send_frame<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "IPC frame exceeds MAX_IPC_FRAME_BYTES",
        ));
    }
    let len = payload.len() as u32;
    writer.write_all(&len.to_le_bytes())?;
    writer.write_all(payload)?;
    writer.flush()
}

/// Read one length-prefixed (`u32` little-endian) IPC frame.
pub fn recv_frame<R: Read>(reader: &mut R) -> io::Result<Vec<u8>> {
    let mut header = [0u8; 4];
    reader.read_exact(&mut header)?;
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incoming IPC frame exceeds MAX_IPC_FRAME_BYTES",
        ));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    Ok(buf)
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

/// Entrypoint for the confined renderer worker process communicating over stdin/stdout IPC.
pub fn run_worker_stdio() -> io::Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = io::BufWriter::new(stdout.lock());

    loop {
        let frame = match recv_frame(&mut reader) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(err) => return Err(err),
        };
        let cmd = String::from_utf8(frame)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 command"))?;
        let reply = handle_worker_command(cmd.trim());
        send_frame(&mut writer, reply.as_bytes())?;
        if cmd.trim() == "SHUTDOWN" {
            return Ok(());
        }
    }
}

fn handle_worker_command(cmd: &str) -> String {
    if cmd == "SHUTDOWN" {
        return "OK shutdown".to_string();
    }
    if cmd == "CRASH" {
        std::process::abort();
    }
    if cmd == "PROBE_TOKEN" {
        return probe_current_token();
    }
    if cmd == "PROBE_SPAWN" {
        return probe_spawn_child();
    }
    if cmd == "PROBE_CLIPBOARD" {
        return probe_read_clipboard();
    }
    if let Some(path) = cmd.strip_prefix("PROBE_WRITE ") {
        return probe_write_path(Path::new(path.trim()));
    }
    if let Some(rest) = cmd.strip_prefix("RENDER ") {
        return handle_render_command(rest);
    }
    format!("ERR unknown command: {cmd}")
}

fn handle_render_command(rest: &str) -> String {
    let mut parts = rest.splitn(3, ' ');
    let Some(w_str) = parts.next() else {
        return "ERR missing width".to_string();
    };
    let Some(h_str) = parts.next() else {
        return "ERR missing height".to_string();
    };
    let Some(hex_html) = parts.next() else {
        return "ERR missing hex html".to_string();
    };
    let Ok(width) = w_str.parse::<usize>() else {
        return "ERR invalid width".to_string();
    };
    let Ok(height) = h_str.parse::<usize>() else {
        return "ERR invalid height".to_string();
    };
    if width == 0 || height == 0 || width > 2048 || height > 2048 {
        return "ERR out-of-range viewport".to_string();
    }
    let Ok(html_bytes) = decode_hex(hex_html.trim()) else {
        return "ERR invalid hex html".to_string();
    };
    let Ok(html) = String::from_utf8(html_bytes) else {
        return "ERR non-UTF8 html".to_string();
    };

    let dom = parse_html(&html);
    let stylesheet = parse_css("body { background: #ffffff; color: #111111; }");
    let styled = style_tree(&dom, &stylesheet);
    let layout = layout_tree(&styled, width as f32);
    let canvas = paint(&layout, width, height);
    let ppm = canvas.to_ppm();
    let pixels = canvas.to_u32_buffer();
    let non_white = pixels.iter().filter(|&&px| (px & 0x00ff_ffff) != 0x00ff_ffff).count();
    let hash = Sha256::digest(&ppm);
    format!("OK {width} {height} {non_white} {}", encode_hex(&hash))
}

fn probe_write_path(path: &Path) -> String {
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
    {
        Ok(mut file) => match file.write_all(b"sandbox-escape-probe") {
            Ok(()) => "ALLOWED wrote".to_string(),
            Err(err) => format!(
                "DENIED write raw={:?} kind={:?}",
                err.raw_os_error(),
                err.kind()
            ),
        },
        Err(err) => format!(
            "DENIED open raw={:?} kind={:?}",
            err.raw_os_error(),
            err.kind()
        ),
    }
}

fn probe_spawn_child() -> String {
    #[cfg(target_os = "windows")]
    let mut command = {
        let mut c = std::process::Command::new("cmd.exe");
        c.args(["/C", "echo", "escaped"]);
        c
    };
    #[cfg(not(target_os = "windows"))]
    let mut command = {
        let mut c = std::process::Command::new("/bin/sh");
        c.args(["-c", "echo escaped"]);
        c
    };

    match command.output() {
        Ok(out) => format!("ALLOWED status={:?}", out.status.code()),
        Err(err) => format!(
            "DENIED spawn raw={:?} kind={:?}",
            err.raw_os_error(),
            err.kind()
        ),
    }
}

#[cfg(target_os = "windows")]
fn probe_current_token() -> String {
    win32::probe_current_token()
}

#[cfg(not(target_os = "windows"))]
fn probe_current_token() -> String {
    "OK restricted=false enabled_privs=0 il_rid=0x0".to_string()
}

#[cfg(target_os = "windows")]
fn probe_read_clipboard() -> String {
    win32::probe_read_clipboard()
}

#[cfg(not(target_os = "windows"))]
fn probe_read_clipboard() -> String {
    "DENIED unsupported_non_windows".to_string()
}

/// Handle to a running OS-confined renderer worker owned by the Broker.
pub struct ConfinedRendererBroker {
    #[cfg(target_os = "windows")]
    inner: win32::WindowsBrokerHandle,
    #[cfg(not(target_os = "windows"))]
    inner: unix_stub::UnixBrokerHandle,
}

impl ConfinedRendererBroker {
    /// Spawn `worker_exe` inside an OS-confined subprocess.
    pub fn spawn(worker_exe: &Path) -> io::Result<Self> {
        #[cfg(target_os = "windows")]
        {
            Ok(Self {
                inner: win32::WindowsBrokerHandle::spawn(worker_exe)?,
            })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(Self {
                inner: unix_stub::UnixBrokerHandle::spawn(worker_exe)?,
            })
        }
    }

    /// Send a raw command frame and wait for the framed response.
    pub fn round_trip(&mut self, command: &str) -> io::Result<String> {
        self.inner.round_trip(command)
    }

    /// Ask the confined renderer to parse and rasterize `html`.
    pub fn render_html(
        &mut self,
        width: usize,
        height: usize,
        html: &str,
    ) -> io::Result<RenderSummary> {
        let cmd = format!("RENDER {width} {height} {}", encode_hex(html.as_bytes()));
        let reply = self.round_trip(&cmd)?;
        let parts: Vec<&str> = reply.split_whitespace().collect();
        if parts.len() == 5 && parts[0] == "OK" {
            let w = parts[1].parse::<usize>().map_err(invalid_data)?;
            let h = parts[2].parse::<usize>().map_err(invalid_data)?;
            let non_white = parts[3].parse::<usize>().map_err(invalid_data)?;
            return Ok(RenderSummary {
                width: w,
                height: h,
                non_white_pixels: non_white,
                sha256_hex: parts[4].to_string(),
            });
        }
        Err(io::Error::other(format!("unexpected worker reply: {reply}")))
    }

    /// Query the worker's live Windows security token attributes over IPC.
    pub fn probe_token(&mut self) -> io::Result<TokenProbeReport> {
        let reply = self.round_trip("PROBE_TOKEN")?;
        let mut restricted = None;
        let mut enabled_privs = None;
        let mut il_rid = None;
        for part in reply.split_whitespace().skip(1) {
            if let Some(v) = part.strip_prefix("restricted=") {
                restricted = Some(v == "true");
            } else if let Some(v) = part.strip_prefix("enabled_privs=") {
                enabled_privs = Some(v.parse::<usize>().map_err(invalid_data)?);
            } else if let Some(v) = part.strip_prefix("il_rid=") {
                let trimmed = v.strip_prefix("0x").unwrap_or(v);
                il_rid = Some(u32::from_str_radix(trimmed, 16).map_err(invalid_data)?);
            }
        }
        if let (Some(r), Some(p), Some(il)) = (restricted, enabled_privs, il_rid) {
            return Ok(TokenProbeReport {
                restricted: r,
                enabled_privileges: p,
                integrity_rid: il,
            });
        }
        Err(io::Error::other(format!("invalid PROBE_TOKEN reply: {reply}")))
    }

    /// Attempt clean shutdown over IPC; Drop will also terminate via Job closure.
    pub fn shutdown(&mut self) -> io::Result<String> {
        self.round_trip("SHUTDOWN")
    }
}

fn invalid_data<E: std::fmt::Display>(err: E) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

#[cfg(target_os = "windows")]
mod win32 {
    use super::{recv_frame, send_frame};
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::{self, BufReader, BufWriter};
    use std::mem::size_of;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr::{null, null_mut};

    type Handle = *mut c_void;
    type Bool = i32;
    type Dword = u32;

    const FALSE: Bool = 0;
    const TRUE: Bool = 1;
    const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
    const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;

    const TOKEN_ASSIGN_PRIMARY: Dword = 0x0001;
    const TOKEN_DUPLICATE: Dword = 0x0002;
    const TOKEN_QUERY: Dword = 0x0008;
    const TOKEN_ADJUST_DEFAULT: Dword = 0x0080;
    const TOKEN_ADJUST_SESSIONID: Dword = 0x0100;

    const TOKEN_USER_CLASS: Dword = 1;
    const TOKEN_GROUPS_CLASS: Dword = 2;
    const TOKEN_PRIVILEGES_CLASS: Dword = 3;
    const TOKEN_INTEGRITY_LEVEL_CLASS: Dword = 25;

    const SE_GROUP_LOGON_ID: Dword = 0xC000_0000;
    const SE_GROUP_INTEGRITY: Dword = 0x0000_0020;
    const SE_PRIVILEGE_ENABLED: Dword = 0x0000_0002;

    const STARTF_USESHOWWINDOW: Dword = 0x0000_0001;
    const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
    const CREATE_SUSPENDED: Dword = 0x0000_0004;
    const CREATE_NO_WINDOW: Dword = 0x0800_0000;

    const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: Dword = 4;
    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: Dword = 9;
    const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: Dword = 0x0000_0008;
    const JOB_OBJECT_LIMIT_PROCESS_MEMORY: Dword = 0x0000_0100;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
    const JOB_OBJECT_UILIMIT_ALL: Dword = 0x0000_00FF;

    const CF_UNICODETEXT: u32 = 13;

    #[repr(C)]
    struct SecurityAttributes {
        n_length: Dword,
        lp_security_descriptor: *mut c_void,
        b_inherit_handle: Bool,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SidAndAttributes {
        sid: *mut c_void,
        attributes: Dword,
    }

    #[repr(C)]
    struct TokenUser {
        user: SidAndAttributes,
    }

    #[repr(C)]
    struct TokenGroupsHeader {
        group_count: Dword,
        groups: [SidAndAttributes; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Luid {
        low_part: Dword,
        high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct LuidAndAttributes {
        luid: Luid,
        attributes: Dword,
    }

    #[repr(C)]
    struct TokenPrivilegesHeader {
        privilege_count: Dword,
        privileges: [LuidAndAttributes; 1],
    }

    #[repr(C)]
    struct TokenMandatoryLabel {
        label: SidAndAttributes,
    }

    #[repr(C)]
    struct StartupInfoW {
        cb: Dword,
        lp_reserved: *mut u16,
        lp_desktop: *mut u16,
        lp_title: *mut u16,
        dw_x: Dword,
        dw_y: Dword,
        dw_x_size: Dword,
        dw_y_size: Dword,
        dw_x_count_chars: Dword,
        dw_y_count_chars: Dword,
        dw_fill_attribute: Dword,
        dw_flags: Dword,
        w_show_window: u16,
        cb_reserved2: u16,
        lp_reserved2: *mut u8,
        h_std_input: Handle,
        h_std_output: Handle,
        h_std_error: Handle,
    }

    #[repr(C)]
    struct ProcessInformation {
        h_process: Handle,
        h_thread: Handle,
        dw_process_id: Dword,
        dw_thread_id: Dword,
    }

    #[repr(C)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: Dword,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: Dword,
        affinity: usize,
        priority_class: Dword,
        scheduling_class: Dword,
    }

    #[repr(C)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[repr(C)]
    struct JobObjectBasicUiRestrictions {
        ui_restrictions_class: Dword,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> Handle;
        fn CloseHandle(h_object: Handle) -> Bool;
        fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
        fn GetLastError() -> Dword;
        fn CreatePipe(
            h_read_pipe: *mut Handle,
            h_write_pipe: *mut Handle,
            lp_pipe_attributes: *const SecurityAttributes,
            n_size: Dword,
        ) -> Bool;
        fn SetHandleInformation(h_object: Handle, dw_mask: Dword, dw_flags: Dword) -> Bool;
        fn CreateJobObjectW(lp_job_attributes: *const c_void, lp_name: *const u16) -> Handle;
        fn SetInformationJobObject(
            h_job: Handle,
            job_object_info_class: Dword,
            lp_job_object_info: *const c_void,
            cb_job_object_info_length: Dword,
        ) -> Bool;
        fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
        fn ResumeThread(h_thread: Handle) -> Dword;
        fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: Dword) -> Dword;
        fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut Dword) -> Bool;
        fn LoadLibraryA(lp_lib_file_name: *const u8) -> Handle;
        fn GetProcAddress(h_module: Handle, lp_proc_name: *const u8) -> *const c_void;
        fn FreeLibrary(h_lib_module: Handle) -> Bool;
    }

    #[link(name = "advapi32")]
    extern "system" {
        fn OpenProcessToken(
            process_handle: Handle,
            desired_access: Dword,
            token_handle: *mut Handle,
        ) -> Bool;
        fn GetTokenInformation(
            token_handle: Handle,
            token_info_class: Dword,
            token_info: *mut c_void,
            token_info_length: Dword,
            return_length: *mut Dword,
        ) -> Bool;
        fn SetTokenInformation(
            token_handle: Handle,
            token_info_class: Dword,
            token_info: *const c_void,
            token_info_length: Dword,
        ) -> Bool;
        fn CreateRestrictedToken(
            existing_token_handle: Handle,
            flags: Dword,
            disable_sid_count: Dword,
            sids_to_disable: *const SidAndAttributes,
            delete_privilege_count: Dword,
            privileges_to_delete: *const LuidAndAttributes,
            restricted_sid_count: Dword,
            sids_to_restrict: *const SidAndAttributes,
            new_token_handle: *mut Handle,
        ) -> Bool;
        fn IsTokenRestricted(token_handle: Handle) -> Bool;
        fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> Bool;
        fn GetSidSubAuthorityCount(p_sid: *mut c_void) -> *const u8;
        fn GetSidSubAuthority(p_sid: *mut c_void, n_sub_authority: Dword) -> *const Dword;
        fn CreateProcessAsUserW(
            h_token: Handle,
            lp_application_name: *const u16,
            lp_command_line: *mut u16,
            lp_process_attributes: *const c_void,
            lp_thread_attributes: *const c_void,
            b_inherit_handles: Bool,
            dw_creation_flags: Dword,
            lp_environment: *const c_void,
            lp_current_directory: *const u16,
            lp_startup_info: *const StartupInfoW,
            lp_process_information: *mut ProcessInformation,
        ) -> Bool;
    }

    struct OwnedHandle(Handle);

    impl OwnedHandle {
        fn into_file(self) -> File {
            let raw = self.0;
            std::mem::forget(self);
            unsafe { File::from_raw_handle(raw) }
        }
    }

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    struct LocalSid(*mut c_void);

    impl Drop for LocalSid {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn to_wide_z(s: &str) -> Vec<u16> {
        std::ffi::OsStr::new(s)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    fn last_err() -> io::Error {
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    }

    fn query_token_bytes(token: Handle, class: Dword) -> io::Result<Vec<u8>> {
        let mut needed: Dword = 0;
        unsafe {
            GetTokenInformation(token, class, null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(last_err());
        }
        let mut buf = vec![0u8; needed as usize];
        let ok = unsafe {
            GetTokenInformation(
                token,
                class,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            )
        };
        if ok == FALSE {
            return Err(last_err());
        }
        Ok(buf)
    }

    fn alloc_sid(sid_str: &str) -> io::Result<LocalSid> {
        let w = to_wide_z(sid_str);
        let mut ptr: *mut c_void = null_mut();
        if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut ptr) } == FALSE || ptr.is_null() {
            return Err(last_err());
        }
        Ok(LocalSid(ptr))
    }

    fn create_low_restricted_token() -> io::Result<OwnedHandle> {
        let mut cur_token_raw: Handle = null_mut();
        let access = TOKEN_DUPLICATE
            | TOKEN_ASSIGN_PRIMARY
            | TOKEN_QUERY
            | TOKEN_ADJUST_DEFAULT
            | TOKEN_ADJUST_SESSIONID;
        if unsafe { OpenProcessToken(GetCurrentProcess(), access, &mut cur_token_raw) } == FALSE {
            return Err(last_err());
        }
        let cur_token = OwnedHandle(cur_token_raw);

        let user_buf = query_token_bytes(cur_token.0, TOKEN_USER_CLASS)?;
        let user_info = unsafe { &*(user_buf.as_ptr() as *const TokenUser) };

        let groups_buf = query_token_bytes(cur_token.0, TOKEN_GROUPS_CLASS)?;
        let groups_hdr = unsafe { &*(groups_buf.as_ptr() as *const TokenGroupsHeader) };
        let groups = unsafe {
            std::slice::from_raw_parts(
                groups_hdr.groups.as_ptr(),
                groups_hdr.group_count as usize,
            )
        };

        let world_sid = alloc_sid("S-1-1-0")?; // Everyone
        let restricted_sid = alloc_sid("S-1-5-12")?; // NT AUTHORITY\RESTRICTED
        let users_sid = alloc_sid("S-1-5-32-545")?; // BUILTIN\Users
        let admins_sid = alloc_sid("S-1-5-32-544")?; // BUILTIN\Administrators
        let low_il_sid = alloc_sid("S-1-16-4096")?; // Mandatory Label\Low

        let disable_sids = [SidAndAttributes {
            sid: admins_sid.0,
            attributes: 0,
        }];

        let mut restrict_sids = vec![
            SidAndAttributes {
                sid: user_info.user.sid,
                attributes: 0,
            },
            SidAndAttributes {
                sid: world_sid.0,
                attributes: 0,
            },
            SidAndAttributes {
                sid: restricted_sid.0,
                attributes: 0,
            },
            SidAndAttributes {
                sid: users_sid.0,
                attributes: 0,
            },
        ];
        for g in groups {
            if (g.attributes & SE_GROUP_LOGON_ID) == SE_GROUP_LOGON_ID {
                restrict_sids.push(SidAndAttributes {
                    sid: g.sid,
                    attributes: 0,
                });
            }
        }

        let priv_buf = query_token_bytes(cur_token.0, TOKEN_PRIVILEGES_CLASS)?;
        let priv_hdr = unsafe { &*(priv_buf.as_ptr() as *const TokenPrivilegesHeader) };
        let cur_privs = unsafe {
            std::slice::from_raw_parts(
                priv_hdr.privileges.as_ptr(),
                priv_hdr.privilege_count as usize,
            )
        };
        let del_privs: Vec<LuidAndAttributes> = cur_privs
            .iter()
            .map(|p| LuidAndAttributes {
                luid: p.luid,
                attributes: 0,
            })
            .collect();

        let mut new_token_raw: Handle = null_mut();
        let ok = unsafe {
            CreateRestrictedToken(
                cur_token.0,
                0,
                disable_sids.len() as Dword,
                disable_sids.as_ptr(),
                del_privs.len() as Dword,
                if del_privs.is_empty() {
                    null()
                } else {
                    del_privs.as_ptr()
                },
                restrict_sids.len() as Dword,
                restrict_sids.as_ptr(),
                &mut new_token_raw,
            )
        };
        if ok == FALSE {
            return Err(last_err());
        }
        let restricted_token = OwnedHandle(new_token_raw);

        let tml = TokenMandatoryLabel {
            label: SidAndAttributes {
                sid: low_il_sid.0,
                attributes: SE_GROUP_INTEGRITY,
            },
        };
        if unsafe {
            SetTokenInformation(
                restricted_token.0,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                (&tml as *const TokenMandatoryLabel).cast(),
                size_of::<TokenMandatoryLabel>() as Dword,
            )
        } == FALSE
        {
            return Err(last_err());
        }

        Ok(restricted_token)
    }

    pub struct WindowsBrokerHandle {
        _job: OwnedHandle,
        _process: OwnedHandle,
        writer: BufWriter<File>,
        reader: BufReader<File>,
    }

    impl WindowsBrokerHandle {
        pub fn spawn(worker_exe: &Path) -> io::Result<Self> {
            assert_eq!(size_of::<StartupInfoW>(), 104);
            assert_eq!(size_of::<JobObjectExtendedLimitInformation>(), 144);
            assert_eq!(size_of::<JobObjectBasicUiRestrictions>(), 4);

            let token = create_low_restricted_token()?;

            let sa = SecurityAttributes {
                n_length: size_of::<SecurityAttributes>() as Dword,
                lp_security_descriptor: null_mut(),
                b_inherit_handle: TRUE,
            };

            let (mut child_in_raw, mut parent_out_raw): (Handle, Handle) =
                (null_mut(), null_mut());
            if unsafe { CreatePipe(&mut child_in_raw, &mut parent_out_raw, &sa, 0) } == FALSE {
                return Err(last_err());
            }
            let child_in = OwnedHandle(child_in_raw);
            let parent_out = OwnedHandle(parent_out_raw);
            if unsafe { SetHandleInformation(parent_out.0, HANDLE_FLAG_INHERIT, 0) } == FALSE {
                return Err(last_err());
            }

            let (mut parent_in_raw, mut child_out_raw): (Handle, Handle) =
                (null_mut(), null_mut());
            if unsafe { CreatePipe(&mut parent_in_raw, &mut child_out_raw, &sa, 0) } == FALSE {
                return Err(last_err());
            }
            let parent_in = OwnedHandle(parent_in_raw);
            let child_out = OwnedHandle(child_out_raw);
            if unsafe { SetHandleInformation(parent_in.0, HANDLE_FLAG_INHERIT, 0) } == FALSE {
                return Err(last_err());
            }

            let job_raw = unsafe { CreateJobObjectW(null(), null()) };
            if job_raw.is_null() {
                return Err(last_err());
            }
            let job = OwnedHandle(job_raw);

            let mut ext_limits: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
            ext_limits.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_ACTIVE_PROCESS
                | JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
            ext_limits.basic_limit_information.active_process_limit = 1;
            ext_limits.process_memory_limit = 256 * 1024 * 1024;
            if unsafe {
                SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&ext_limits as *const JobObjectExtendedLimitInformation).cast(),
                    size_of::<JobObjectExtendedLimitInformation>() as Dword,
                )
            } == FALSE
            {
                return Err(last_err());
            }

            let ui_limits = JobObjectBasicUiRestrictions {
                ui_restrictions_class: JOB_OBJECT_UILIMIT_ALL,
            };
            if unsafe {
                SetInformationJobObject(
                    job.0,
                    JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                    (&ui_limits as *const JobObjectBasicUiRestrictions).cast(),
                    size_of::<JobObjectBasicUiRestrictions>() as Dword,
                )
            } == FALSE
            {
                return Err(last_err());
            }

            let mut si: StartupInfoW = unsafe { std::mem::zeroed() };
            si.cb = size_of::<StartupInfoW>() as Dword;
            si.dw_flags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
            si.w_show_window = 0;
            si.h_std_input = child_in.0;
            si.h_std_output = child_out.0;
            si.h_std_error = null_mut();

            let exe_str = worker_exe
                .to_str()
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 exe path"))?;
            let app_w = to_wide_z(exe_str);
            let mut cmd_w = to_wide_z(&format!("\"{exe_str}\""));

            let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };
            if unsafe {
                CreateProcessAsUserW(
                    token.0,
                    app_w.as_ptr(),
                    cmd_w.as_mut_ptr(),
                    null(),
                    null(),
                    TRUE,
                    CREATE_SUSPENDED | CREATE_NO_WINDOW,
                    null(),
                    null(),
                    &si,
                    &mut pi,
                )
            } == FALSE
            {
                return Err(last_err());
            }

            let process = OwnedHandle(pi.h_process);
            let thread = OwnedHandle(pi.h_thread);

            if unsafe { AssignProcessToJobObject(job.0, process.0) } == FALSE {
                return Err(last_err());
            }
            if unsafe { ResumeThread(thread.0) } == u32::MAX {
                return Err(last_err());
            }
            drop(thread);
            drop(child_in);
            drop(child_out);

            Ok(Self {
                _job: job,
                _process: process,
                writer: BufWriter::new(parent_out.into_file()),
                reader: BufReader::new(parent_in.into_file()),
            })
        }

        pub fn round_trip(&mut self, command: &str) -> io::Result<String> {
            if let Err(err) = send_frame(&mut self.writer, command.as_bytes()) {
                return Err(self.annotate_eof(err));
            }
            let reply = recv_frame(&mut self.reader).map_err(|e| self.annotate_eof(e))?;
            String::from_utf8(reply)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 reply"))
        }

        fn annotate_eof(&self, err: io::Error) -> io::Error {
            unsafe {
                WaitForSingleObject(self._process.0, 200);
            }
            let mut code: Dword = 0;
            let got = unsafe { GetExitCodeProcess(self._process.0, &mut code) } != FALSE;
            if got {
                io::Error::new(
                    err.kind(),
                    format!("{err} (worker exit_code=0x{code:08x})"),
                )
            } else {
                err
            }
        }
    }

    pub fn probe_current_token() -> String {
        let mut token_raw: Handle = null_mut();
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token_raw) } == FALSE {
            return format!("ERR OpenProcessToken={}", unsafe { GetLastError() });
        }
        let token = OwnedHandle(token_raw);
        let restricted = unsafe { IsTokenRestricted(token.0) } != FALSE;

        let Ok(priv_buf) = query_token_bytes(token.0, TOKEN_PRIVILEGES_CLASS) else {
            return "ERR TokenPrivileges".to_string();
        };
        let priv_hdr = unsafe { &*(priv_buf.as_ptr() as *const TokenPrivilegesHeader) };
        let privs = unsafe {
            std::slice::from_raw_parts(
                priv_hdr.privileges.as_ptr(),
                priv_hdr.privilege_count as usize,
            )
        };
        let enabled_privs = privs
            .iter()
            .filter(|p| (p.attributes & SE_PRIVILEGE_ENABLED) != 0)
            .count();

        let Ok(il_buf) = query_token_bytes(token.0, TOKEN_INTEGRITY_LEVEL_CLASS) else {
            return "ERR TokenIntegrityLevel".to_string();
        };
        let tml = unsafe { &*(il_buf.as_ptr() as *const TokenMandatoryLabel) };
        let il_rid = unsafe {
            let count = *GetSidSubAuthorityCount(tml.label.sid);
            if count == 0 {
                0
            } else {
                *GetSidSubAuthority(tml.label.sid, (count - 1) as Dword)
            }
        };
        format!("OK restricted={restricted} enabled_privs={enabled_privs} il_rid=0x{il_rid:x}")
    }

    pub fn probe_read_clipboard() -> String {
        let user32 = unsafe { LoadLibraryA(b"user32.dll\0".as_ptr()) };
        if user32.is_null() {
            return format!("DENIED load_user32_err={}", unsafe { GetLastError() });
        }
        let open_ptr = unsafe { GetProcAddress(user32, b"OpenClipboard\0".as_ptr()) };
        let get_ptr = unsafe { GetProcAddress(user32, b"GetClipboardData\0".as_ptr()) };
        let close_ptr = unsafe { GetProcAddress(user32, b"CloseClipboard\0".as_ptr()) };
        if open_ptr.is_null() || get_ptr.is_null() || close_ptr.is_null() {
            unsafe {
                FreeLibrary(user32);
            }
            return "DENIED user32_symbol_missing".to_string();
        }
        let open_clipboard: unsafe extern "system" fn(Handle) -> Bool =
            unsafe { std::mem::transmute(open_ptr) };
        let get_clipboard_data: unsafe extern "system" fn(u32) -> Handle =
            unsafe { std::mem::transmute(get_ptr) };
        let close_clipboard: unsafe extern "system" fn() -> Bool =
            unsafe { std::mem::transmute(close_ptr) };

        if unsafe { open_clipboard(null_mut()) } == FALSE {
            let err = unsafe { GetLastError() };
            unsafe {
                FreeLibrary(user32);
            }
            return format!("DENIED open_err={err}");
        }
        let handle = unsafe { get_clipboard_data(CF_UNICODETEXT) };
        let err = unsafe { GetLastError() };
        unsafe {
            close_clipboard();
            FreeLibrary(user32);
        }
        if handle.is_null() {
            format!("DENIED read_err={err}")
        } else {
            "ALLOWED clipboard_handle_non_null".to_string()
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod unix_stub {
    use super::{recv_frame, send_frame};
    use std::io::{self, BufReader, BufWriter};
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

    const PR_SET_NO_NEW_PRIVS: i32 = 38;

    #[cfg(target_os = "linux")]
    extern "C" {
        fn prctl(option: i32, arg2: usize, arg3: usize, arg4: usize, arg5: usize) -> i32;
    }

    pub struct UnixBrokerHandle {
        child: Child,
        writer: BufWriter<ChildStdin>,
        reader: BufReader<ChildStdout>,
    }

    impl UnixBrokerHandle {
        pub fn spawn(worker_exe: &Path) -> io::Result<Self> {
            let mut cmd = Command::new(worker_exe);
            cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
            #[cfg(target_os = "linux")]
            unsafe {
                cmd.pre_exec(|| {
                    if prctl(PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = cmd.spawn()?;
            let stdin = child.stdin.take().ok_or_else(|| io::Error::other("no stdin"))?;
            let stdout = child.stdout.take().ok_or_else(|| io::Error::other("no stdout"))?;
            Ok(Self {
                child,
                writer: BufWriter::new(stdin),
                reader: BufReader::new(stdout),
            })
        }

        pub fn round_trip(&mut self, command: &str) -> io::Result<String> {
            send_frame(&mut self.writer, command.as_bytes())?;
            let reply = recv_frame(&mut self.reader)?;
            String::from_utf8(reply)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 reply"))
        }
    }

    impl Drop for UnixBrokerHandle {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}
