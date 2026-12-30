//! Windows OS-confinement for Renderer workers:
//! - Per-renderer capabilityless AppContainer (`CreateAppContainerProfile`)
//! - Kernel exploit & syscall mitigations (`PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`
//!   with `WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON`, `EXTENSION_POINT_DISABLE`,
//!   `PROHIBIT_DYNAMIC_CODE`, `DEP_ENABLE`, `SEHOP_ENABLE`,
//!   `IMAGE_LOAD_PREFER_SYSTEM32`, plus `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY`)
//! - Strict handle inheritance list (`PROC_THREAD_ATTRIBUTE_HANDLE_LIST`)
//! - Win32 Job Object (`ACTIVE_PROCESS`, `KILL_ON_JOB_CLOSE`, `PROCESS_MEMORY`,
//!   `JOB_TIME`, `JOB_OBJECT_UILIMIT_ALL`)
//! - Restricted-Token Low-IL fallback if AppContainer creation fails unexpectedly,
//!   explicitly recorded in [`ConfinementReport::limitations`].

use std::ffi::c_void;
use std::fs::{self, File};
use std::io;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::ipc::{IpcError, TimedFrameReader, TimedFrameWriter};
use crate::sandbox::{ConfinementConfig, ConfinementReport};

type Handle = *mut c_void;
type Bool = i32;
type Dword = u32;
type HResult = i32;

const TRUE: Bool = 1;
const INVALID_HANDLE_VALUE: Handle = (-1isize) as Handle;
const HANDLE_FLAG_INHERIT: Dword = 0x0000_0001;
const STILL_ACTIVE: Dword = 259;

const ERROR_ALREADY_EXISTS: Dword = 183;
const ERROR_INSUFFICIENT_BUFFER: Dword = 122;

// Wait constants
const WAIT_TIMEOUT_MS: Dword = 1000;

// Job limits & UI restrictions
const JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS: Dword = 4;
const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: Dword = 9;
const JOB_OBJECT_LIMIT_JOB_TIME: Dword = 0x0000_0004;
const JOB_OBJECT_LIMIT_ACTIVE_PROCESS: Dword = 0x0000_0008;
const JOB_OBJECT_LIMIT_PROCESS_MEMORY: Dword = 0x0000_0100;
const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: Dword = 0x0000_2000;
const JOB_OBJECT_UILIMIT_ALL: Dword = 0x0000_00FF;

// Startup & CreateProcess flags
const STARTF_USESHOWWINDOW: Dword = 0x0000_0001;
const STARTF_USESTDHANDLES: Dword = 0x0000_0100;
const CREATE_SUSPENDED: Dword = 0x0000_0004;
const DETACHED_PROCESS: Dword = 0x0000_0008;
const EXTENDED_STARTUPINFO_PRESENT: Dword = 0x0008_0000;

// ProcThreadAttribute values verified against Windows SDK 10.0.26100 WinBase.h
const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
const PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY: usize = 0x0002_0007;
const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;
const PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY: usize = 0x0002_000E;

const PROCESS_CREATION_CHILD_PROCESS_RESTRICTED: Dword = 0x01;

// Mitigation bits verified against Windows SDK 10.0.26100 WinBase.h
const PROCESS_CREATION_MITIGATION_POLICY_DEP_ENABLE: u64 = 0x01;
const PROCESS_CREATION_MITIGATION_POLICY_SEHOP_ENABLE: u64 = 0x04;
const PROCESS_CREATION_MITIGATION_POLICY_WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON: u64 = 0x01u64 << 28;
const PROCESS_CREATION_MITIGATION_POLICY_EXTENSION_POINT_DISABLE_ALWAYS_ON: u64 = 0x01u64 << 32;
const PROCESS_CREATION_MITIGATION_POLICY_PROHIBIT_DYNAMIC_CODE_ALWAYS_ON: u64 = 0x01u64 << 36;
const PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_PREFER_SYSTEM32_ALWAYS_ON: u64 = 0x01u64 << 60;

// Token information classes (winnt.h)
const TOKEN_QUERY: Dword = 0x0008;
const TOKEN_DUPLICATE: Dword = 0x0002;
const TOKEN_ASSIGN_PRIMARY: Dword = 0x0001;
const TOKEN_ADJUST_DEFAULT: Dword = 0x0080;

const TOKEN_USER_CLASS: Dword = 1;
const TOKEN_GROUPS_CLASS: Dword = 2;
const TOKEN_PRIVILEGES_CLASS: Dword = 3;
const TOKEN_INTEGRITY_LEVEL_CLASS: Dword = 25;
const TOKEN_IS_APP_CONTAINER_CLASS: Dword = 29;
const TOKEN_APP_CONTAINER_SID_CLASS: Dword = 31;

const SE_GROUP_LOGON_ID: Dword = 0xC000_0000;
const SE_GROUP_INTEGRITY: Dword = 0x0000_0020;
const SE_PRIVILEGE_ENABLED: Dword = 0x0000_0002;

// Process mitigation query classes (winnt.h PROCESS_MITIGATION_POLICY)
const PROCESS_DYNAMIC_CODE_POLICY: Dword = 2;
const PROCESS_SYSTEM_CALL_DISABLE_POLICY: Dword = 4;
const PROCESS_CHILD_PROCESS_POLICY: Dword = 13;

// ACL / Security info constants (AccCtrl.h)
const SE_FILE_OBJECT: Dword = 1;
const DACL_SECURITY_INFORMATION: Dword = 4;
const GRANT_ACCESS: Dword = 1;
const SUB_CONTAINERS_AND_OBJECTS_INHERIT: Dword = 3;
const NO_INHERITANCE: Dword = 0;
const TRUSTEE_IS_SID: Dword = 0;
const TRUSTEE_IS_UNKNOWN: Dword = 0;
const FILE_GENERIC_READ_EXECUTE: Dword = 0x0012_00A9;

static NEXT_STAGE_SEQ: AtomicU64 = AtomicU64::new(1);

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
struct SecurityCapabilities {
    app_container_sid: *mut c_void,
    capabilities: *mut SidAndAttributes,
    capability_count: Dword,
    reserved: Dword,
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
struct TokenAppContainerInformation {
    token_app_container: *mut c_void,
}

#[repr(C)]
struct TrusteeW {
    p_multiple_trustee: *mut c_void,
    multiple_trustee_operation: Dword,
    trustee_form: Dword,
    trustee_type: Dword,
    ptstr_name: *mut c_void,
}

#[repr(C)]
struct ExplicitAccessW {
    grf_access_permissions: Dword,
    grf_access_mode: Dword,
    grf_inheritance: Dword,
    trustee: TrusteeW,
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
struct StartupInfoExW {
    startup_info: StartupInfoW,
    lp_attribute_list: *mut c_void,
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
    fn GetCurrentProcessId() -> Dword;
    fn CloseHandle(h_object: Handle) -> Bool;
    fn LocalFree(h_mem: *mut c_void) -> *mut c_void;
    fn CreatePipe(
        h_read_pipe: *mut Handle,
        h_write_pipe: *mut Handle,
        lp_pipe_attributes: *const SecurityAttributes,
        n_size: Dword,
    ) -> Bool;
    fn SetHandleInformation(h_object: Handle, dw_mask: Dword, dw_flags: Dword) -> Bool;
    fn InitializeProcThreadAttributeList(
        lp_attribute_list: *mut c_void,
        dw_attribute_count: Dword,
        dw_flags: Dword,
        lp_size: *mut usize,
    ) -> Bool;
    fn UpdateProcThreadAttribute(
        lp_attribute_list: *mut c_void,
        dw_flags: Dword,
        attribute: usize,
        lp_value: *const c_void,
        cb_size: usize,
        lp_previous_value: *mut c_void,
        lp_return_size: *mut usize,
    ) -> Bool;
    fn DeleteProcThreadAttributeList(lp_attribute_list: *mut c_void);
    fn CreateProcessW(
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *const SecurityAttributes,
        lp_thread_attributes: *const SecurityAttributes,
        b_inherit_handles: Bool,
        dw_creation_flags: Dword,
        lp_environment: *mut c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const StartupInfoExW,
        lp_process_information: *mut ProcessInformation,
    ) -> Bool;
    fn ResumeThread(h_thread: Handle) -> Dword;
    fn TerminateProcess(h_process: Handle, u_exit_code: Dword) -> Bool;
    fn WaitForSingleObject(h_handle: Handle, dw_milliseconds: Dword) -> Dword;
    fn GetExitCodeProcess(h_process: Handle, lp_exit_code: *mut Dword) -> Bool;
    fn CreateJobObjectW(
        lp_job_attributes: *const SecurityAttributes,
        lp_name: *const u16,
    ) -> Handle;
    fn SetInformationJobObject(
        h_job: Handle,
        job_object_information_class: Dword,
        lp_job_object_information: *const c_void,
        cb_job_object_information_length: Dword,
    ) -> Bool;
    fn AssignProcessToJobObject(h_job: Handle, h_process: Handle) -> Bool;
    fn TerminateJobObject(h_job: Handle, u_exit_code: Dword) -> Bool;
    fn GetProcessMitigationPolicy(
        h_process: Handle,
        mitigation_policy: Dword,
        lp_buffer: *mut c_void,
        dw_length: usize,
    ) -> Bool;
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
        token_information_class: Dword,
        token_information: *mut c_void,
        token_information_length: Dword,
        return_length: *mut Dword,
    ) -> Bool;
    fn SetTokenInformation(
        token_handle: Handle,
        token_information_class: Dword,
        token_information: *mut c_void,
        token_information_length: Dword,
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
    fn CreateProcessAsUserW(
        h_token: Handle,
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *const SecurityAttributes,
        lp_thread_attributes: *const SecurityAttributes,
        b_inherit_handles: Bool,
        dw_creation_flags: Dword,
        lp_environment: *mut c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const StartupInfoExW,
        lp_process_information: *mut ProcessInformation,
    ) -> Bool;
    fn ConvertStringSidToSidW(string_sid: *const u16, sid: *mut *mut c_void) -> Bool;
    fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> Bool;
    fn FreeSid(p_sid: *mut c_void) -> *mut c_void;
    fn GetSidSubAuthorityCount(p_sid: *mut c_void) -> *mut u8;
    fn GetSidSubAuthority(p_sid: *mut c_void, n_sub_authority: Dword) -> *mut Dword;
    fn GetNamedSecurityInfoW(
        p_object_name: *const u16,
        object_type: Dword,
        security_info: Dword,
        pp_sid_owner: *mut *mut c_void,
        pp_sid_group: *mut *mut c_void,
        pp_dacl: *mut *mut c_void,
        pp_sacl: *mut *mut c_void,
        pp_security_descriptor: *mut *mut c_void,
    ) -> Dword;
    fn SetEntriesInAclW(
        c_count_of_explicit_entries: Dword,
        p_list_of_explicit_entries: *const ExplicitAccessW,
        old_acl: *mut c_void,
        new_acl: *mut *mut c_void,
    ) -> Dword;
    fn SetNamedSecurityInfoW(
        p_object_name: *mut u16,
        object_type: Dword,
        security_info: Dword,
        p_sid_owner: *mut c_void,
        p_sid_group: *mut c_void,
        p_dacl: *mut c_void,
        p_sacl: *mut c_void,
    ) -> Dword;
}

#[link(name = "userenv")]
extern "system" {
    fn CreateAppContainerProfile(
        psz_app_container_name: *const u16,
        psz_display_name: *const u16,
        psz_description: *const u16,
        p_capabilities: *mut SidAndAttributes,
        dw_capability_count: Dword,
        pp_sid_app_container_sid: *mut *mut c_void,
    ) -> HResult;
    fn DeriveAppContainerSidFromAppContainerName(
        psz_app_container_name: *const u16,
        ppsid_app_container_sid: *mut *mut c_void,
    ) -> HResult;
    fn DeleteAppContainerProfile(psz_app_container_name: *const u16) -> HResult;
}

fn to_wide_nul(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn to_wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn sid_to_string(sid: *mut c_void) -> Option<String> {
    if sid.is_null() {
        return None;
    }
    let mut ptr: *mut u16 = null_mut();
    let ok = unsafe { ConvertSidToStringSidW(sid, &mut ptr) };
    if ok == 0 || ptr.is_null() {
        return None;
    }
    let mut len = 0usize;
    unsafe {
        while *ptr.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(ptr, len);
        let text = String::from_utf16_lossy(slice);
        LocalFree(ptr as *mut c_void);
        Some(text)
    }
}

fn token_info_buf(token: Handle, class: Dword) -> io::Result<Vec<u8>> {
    let mut needed: Dword = 0;
    unsafe { GetTokenInformation(token, class, null_mut(), 0, &mut needed) };
    if needed == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe {
        GetTokenInformation(
            token,
            class,
            buf.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(buf)
}

fn query_mitigation_flag(policy: Dword) -> bool {
    let mut flags: Dword = 0;
    let ok = unsafe {
        GetProcessMitigationPolicy(
            GetCurrentProcess(),
            policy,
            &mut flags as *mut Dword as *mut c_void,
            size_of::<Dword>(),
        )
    };
    ok != 0 && (flags & 1) != 0
}

/// Inspect the current Windows process's kernel token and mitigation policies.
pub fn probe_worker_confinement() -> ConfinementReport {
    let mut report = ConfinementReport {
        platform: "windows".to_string(),
        pid: unsafe { GetCurrentProcessId() },
        ..ConfinementReport::default()
    };

    let mut token: Handle = null_mut();
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 || token.is_null() {
        report
            .limitations
            .push("OpenProcessToken(TOKEN_QUERY) failed".into());
        return report;
    }

    if let Ok(buf) = token_info_buf(token, TOKEN_IS_APP_CONTAINER_CLASS) {
        if buf.len() >= size_of::<Dword>() {
            let val = Dword::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
            report.windows_appcontainer_active = val != 0;
        }
    }

    if let Ok(buf) = token_info_buf(token, TOKEN_APP_CONTAINER_SID_CLASS) {
        if buf.len() >= size_of::<TokenAppContainerInformation>() {
            let info = unsafe { &*(buf.as_ptr() as *const TokenAppContainerInformation) };
            report.windows_appcontainer_sid = sid_to_string(info.token_app_container);
        }
    }

    // `TokenRestrictedSids` (class 11) tells us whether the token has restricting SIDs.
    if let Ok(buf) = token_info_buf(token, 11) {
        if buf.len() >= size_of::<Dword>() {
            let count = Dword::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
            report.windows_restricted_token = count > 0;
        }
    }

    let mut unexpected_privs = 0usize;
    let privileges_verified = match token_info_buf(token, TOKEN_PRIVILEGES_CLASS) {
        Ok(buf) if buf.len() >= size_of::<TokenPrivilegesHeader>() => {
            let hdr = unsafe { &*(buf.as_ptr() as *const TokenPrivilegesHeader) };
            let mut enabled = 0usize;
            for i in 0..hdr.privilege_count as usize {
                let entry = unsafe { *hdr.privileges.as_ptr().add(i) };
                if (entry.attributes & SE_PRIVILEGE_ENABLED) != 0 {
                    enabled += 1;
                    let is_change_notify = entry.luid.low_part == 23 && entry.luid.high_part == 0;
                    if !is_change_notify {
                        unexpected_privs += 1;
                        report.limitations.push(format!(
                            "unexpected enabled privilege LUID={}:{}",
                            entry.luid.high_part, entry.luid.low_part
                        ));
                    }
                }
            }
            report.windows_enabled_privileges = enabled;
            true
        }
        Ok(_) => {
            report
                .limitations
                .push("TokenPrivileges query returned a truncated buffer".into());
            false
        }
        Err(error) => {
            report
                .limitations
                .push(format!("TokenPrivileges query failed: {error}"));
            false
        }
    };

    let integrity_verified = match token_info_buf(token, TOKEN_INTEGRITY_LEVEL_CLASS) {
        Ok(buf) if buf.len() >= size_of::<TokenMandatoryLabel>() => {
            let label = unsafe { &*(buf.as_ptr() as *const TokenMandatoryLabel) };
            if label.label.sid.is_null() {
                false
            } else {
                let count_ptr = unsafe { GetSidSubAuthorityCount(label.label.sid) };
                if count_ptr.is_null() {
                    false
                } else {
                    let count = unsafe { *count_ptr } as Dword;
                    if count == 0 {
                        false
                    } else {
                        let rid_ptr = unsafe { GetSidSubAuthority(label.label.sid, count - 1) };
                        if rid_ptr.is_null() {
                            false
                        } else {
                            report.windows_integrity_rid = unsafe { *rid_ptr };
                            report.windows_integrity_rid == 0x1000
                        }
                    }
                }
            }
        }
        Ok(_) => {
            report
                .limitations
                .push("TokenIntegrityLevel query returned a truncated buffer".into());
            false
        }
        Err(error) => {
            report
                .limitations
                .push(format!("TokenIntegrityLevel query failed: {error}"));
            false
        }
    };

    unsafe { CloseHandle(token) };

    report.windows_win32k_disabled = query_mitigation_flag(PROCESS_SYSTEM_CALL_DISABLE_POLICY);
    report.windows_dynamic_code_disabled = query_mitigation_flag(PROCESS_DYNAMIC_CODE_POLICY);
    report.windows_child_process_restricted = query_mitigation_flag(PROCESS_CHILD_PROCESS_POLICY);

    // Windows AppContainer retains only SeChangeNotifyPrivilege (LUID 23, bypass traverse
    // checking); any other enabled privilege breaks confinement.
    report.confined = report.windows_appcontainer_active
        && privileges_verified
        && integrity_verified
        && unexpected_privs == 0
        && report.windows_integrity_rid == 0x1000;
    report
}

fn create_app_container(profile_name: &str) -> io::Result<(String, *mut c_void)> {
    let w_name = to_wide_nul(profile_name);
    let w_disp = to_wide_nul("ToyBrowserRenderer");
    let w_desc = to_wide_nul("Toy Browser Engine capabilityless renderer sandbox");
    let mut sid: *mut c_void = null_mut();
    let hr = unsafe {
        CreateAppContainerProfile(
            w_name.as_ptr(),
            w_disp.as_ptr(),
            w_desc.as_ptr(),
            null_mut(),
            0,
            &mut sid,
        )
    };
    if hr < 0 {
        let hr_already_exists = 0x8007_00B7u32 as i32; // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS)
        if hr == hr_already_exists {
            let hr2 =
                unsafe { DeriveAppContainerSidFromAppContainerName(w_name.as_ptr(), &mut sid) };
            if hr2 < 0 || sid.is_null() {
                return Err(io::Error::other(format!(
                    "DeriveAppContainerSidFromAppContainerName failed: 0x{hr2:08x}"
                )));
            }
        } else {
            return Err(io::Error::other(format!(
                "CreateAppContainerProfile failed: 0x{hr:08x}"
            )));
        }
    }
    if sid.is_null() {
        return Err(io::Error::other(
            "CreateAppContainerProfile returned null SID",
        ));
    }
    Ok((profile_name.to_string(), sid))
}

fn grant_sid_rx_on_path(path: &Path, sid: *mut c_void, inherit: bool) -> io::Result<()> {
    let mut w_path = to_wide_path(path);
    let mut old_dacl: *mut c_void = null_mut();
    let mut sd: *mut c_void = null_mut();
    let rc = unsafe {
        GetNamedSecurityInfoW(
            w_path.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            &mut old_dacl,
            null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc as i32));
    }

    let ea = ExplicitAccessW {
        grf_access_permissions: FILE_GENERIC_READ_EXECUTE,
        grf_access_mode: GRANT_ACCESS,
        grf_inheritance: if inherit {
            SUB_CONTAINERS_AND_OBJECTS_INHERIT
        } else {
            NO_INHERITANCE
        },
        trustee: TrusteeW {
            p_multiple_trustee: null_mut(),
            multiple_trustee_operation: 0,
            trustee_form: TRUSTEE_IS_SID,
            trustee_type: TRUSTEE_IS_UNKNOWN,
            ptstr_name: sid,
        },
    };
    let mut new_dacl: *mut c_void = null_mut();
    let rc2 = unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) };
    if rc2 != 0 {
        if !sd.is_null() {
            unsafe { LocalFree(sd) };
        }
        return Err(io::Error::from_raw_os_error(rc2 as i32));
    }
    let rc3 = unsafe {
        SetNamedSecurityInfoW(
            w_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            new_dacl,
            null_mut(),
        )
    };
    if !new_dacl.is_null() {
        unsafe { LocalFree(new_dacl) };
    }
    if !sd.is_null() {
        unsafe { LocalFree(sd) };
    }
    if rc3 != 0 {
        return Err(io::Error::from_raw_os_error(rc3 as i32));
    }
    Ok(())
}

fn create_restricted_low_il_token() -> io::Result<Handle> {
    let mut current_token: Handle = null_mut();
    if unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
            &mut current_token,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }

    let result = (|| -> io::Result<Handle> {
        let user_buf = token_info_buf(current_token, TOKEN_USER_CLASS)?;
        let user_sid = unsafe { &*(user_buf.as_ptr() as *const TokenUser) }
            .user
            .sid;

        let groups_buf = token_info_buf(current_token, TOKEN_GROUPS_CLASS)?;
        let groups_hdr = unsafe { &*(groups_buf.as_ptr() as *const TokenGroupsHeader) };
        let mut logon_sid: Option<*mut c_void> = None;
        for i in 0..groups_hdr.group_count as usize {
            let g = unsafe { *groups_hdr.groups.as_ptr().add(i) };
            if (g.attributes & SE_GROUP_LOGON_ID) == SE_GROUP_LOGON_ID {
                logon_sid = Some(g.sid);
                break;
            }
        }

        let priv_buf = token_info_buf(current_token, TOKEN_PRIVILEGES_CLASS)?;
        let priv_hdr = unsafe { &*(priv_buf.as_ptr() as *const TokenPrivilegesHeader) };
        let mut privs_to_delete = Vec::with_capacity(priv_hdr.privilege_count as usize);
        for i in 0..priv_hdr.privilege_count as usize {
            privs_to_delete.push(unsafe { *priv_hdr.privileges.as_ptr().add(i) });
        }

        let mut well_known_sids: Vec<*mut c_void> = Vec::new();
        let mut restrict_sids = vec![SidAndAttributes {
            sid: user_sid,
            attributes: 0,
        }];
        if let Some(lsid) = logon_sid {
            restrict_sids.push(SidAndAttributes {
                sid: lsid,
                attributes: 0,
            });
        }
        for sid_str in ["S-1-1-0", "S-1-5-12", "S-1-5-32-545"] {
            let w = to_wide_nul(sid_str);
            let mut s: *mut c_void = null_mut();
            if unsafe { ConvertStringSidToSidW(w.as_ptr(), &mut s) } != 0 && !s.is_null() {
                well_known_sids.push(s);
                restrict_sids.push(SidAndAttributes {
                    sid: s,
                    attributes: 0,
                });
            }
        }

        let mut restricted: Handle = null_mut();
        let ok = unsafe {
            CreateRestrictedToken(
                current_token,
                0,
                0,
                null(),
                privs_to_delete.len() as Dword,
                if privs_to_delete.is_empty() {
                    null()
                } else {
                    privs_to_delete.as_ptr()
                },
                restrict_sids.len() as Dword,
                restrict_sids.as_ptr(),
                &mut restricted,
            )
        };
        for s in well_known_sids {
            unsafe { FreeSid(s) };
        }
        if ok == 0 || restricted.is_null() {
            return Err(io::Error::last_os_error());
        }

        let w_low = to_wide_nul("S-1-16-4096");
        let mut low_sid: *mut c_void = null_mut();
        if unsafe { ConvertStringSidToSidW(w_low.as_ptr(), &mut low_sid) } == 0 || low_sid.is_null()
        {
            let e = io::Error::last_os_error();
            unsafe { CloseHandle(restricted) };
            return Err(e);
        }
        let tml = TokenMandatoryLabel {
            label: SidAndAttributes {
                sid: low_sid,
                attributes: SE_GROUP_INTEGRITY,
            },
        };
        let ok_il = unsafe {
            SetTokenInformation(
                restricted,
                TOKEN_INTEGRITY_LEVEL_CLASS,
                &tml as *const TokenMandatoryLabel as *mut c_void,
                size_of::<TokenMandatoryLabel>() as Dword,
            )
        };
        unsafe { FreeSid(low_sid) };
        if ok_il == 0 {
            let e = io::Error::last_os_error();
            unsafe { CloseHandle(restricted) };
            return Err(e);
        }
        Ok(restricted)
    })();

    unsafe { CloseHandle(current_token) };
    result
}

struct AttrListGuard(*mut c_void);
impl Drop for AttrListGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { DeleteProcThreadAttributeList(self.0) };
        }
    }
}

fn cleanup_spawn_handles(
    handles: &[Handle],
    h_job: Handle,
    ac_profile_name: &Option<String>,
    ac_sid: *mut c_void,
    stage_dir: &Path,
) {
    unsafe {
        for &h in handles {
            if !h.is_null() && h != INVALID_HANDLE_VALUE {
                CloseHandle(h);
            }
        }
        if !h_job.is_null() {
            TerminateJobObject(h_job, 1);
            CloseHandle(h_job);
        }
        if let Some(ref prof) = ac_profile_name {
            let wp = to_wide_nul(prof);
            DeleteAppContainerProfile(wp.as_ptr());
        }
        if !ac_sid.is_null() {
            FreeSid(ac_sid);
        }
    }
    let _ = fs::remove_dir_all(stage_dir);
}

pub struct WindowsConfinedProcess {
    h_job: Handle,
    h_process: Handle,
    writer: TimedFrameWriter,
    reader: TimedFrameReader,
    ac_profile_name: Option<String>,
    ac_sid: *mut c_void,
    stage_dir: Option<PathBuf>,
}

// Handles and raw SID pointers are owned exclusively by this struct and only
// cleaned up on Drop; worker uses no thread-local Win32 handles across calls.
unsafe impl Send for WindowsConfinedProcess {}

impl WindowsConfinedProcess {
    pub fn spawn(
        worker_exe: &Path,
        config: &ConfinementConfig,
    ) -> io::Result<(Self, u32, ConfinementReport)> {
        if !worker_exe.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("renderer worker binary missing: {}", worker_exe.display()),
            ));
        }

        let mut report = ConfinementReport {
            platform: "windows".to_string(),
            ..ConfinementReport::default()
        };

        // Always stage a per-renderer copy inside %TEMP%\agent_disposable\ so
        // per-tab AppContainer ACL grants remain isolated from sibling tabs and
        // never mutate repository or `target/` ACLs.
        let seq = NEXT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let broker_pid = unsafe { GetCurrentProcessId() };
        let clean_inst: String = config
            .instance_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(18)
            .collect();
        let stage_dir = std::env::temp_dir()
            .join("agent_disposable")
            .join(format!("tbe_ac_{broker_pid}_{clean_inst}_{seq}"));
        fs::create_dir_all(&stage_dir)?;
        let staged_exe = stage_dir.join("renderer_worker.exe");
        fs::copy(worker_exe, &staged_exe)?;

        let mut ac_profile_name: Option<String> = None;
        let mut ac_sid: *mut c_void = null_mut();
        let mut launch_exe = staged_exe.clone();

        if config.require_appcontainer {
            let prof_name = format!("tbe.m3.{broker_pid}.{clean_inst}.{seq}");
            match create_app_container(&prof_name) {
                Ok((name, sid)) => {
                    // Grant RX strictly to this renderer's AppContainer SID (and
                    // SYSTEM / ALL APPLICATION PACKAGES only if needed; check
                    // per-AppContainer SID first for strict cross-renderer isolation).
                    let acl_res = grant_sid_rx_on_path(&stage_dir, sid, true)
                        .and_then(|()| grant_sid_rx_on_path(&staged_exe, sid, false));
                    if let Err(err) = acl_res {
                        report.limitations.push(format!(
                            "AppContainer staging ACL failed ({err}); falling back to Restricted+LowIL"
                        ));
                        let w_name = to_wide_nul(&name);
                        unsafe {
                            DeleteAppContainerProfile(w_name.as_ptr());
                            FreeSid(sid);
                        }
                    } else {
                        report.windows_appcontainer_active = true;
                        report.windows_appcontainer_sid = sid_to_string(sid);
                        ac_profile_name = Some(name);
                        ac_sid = sid;
                    }
                }
                Err(err) => {
                    report.limitations.push(format!(
                        "AppContainer profile creation failed ({err}); falling back to Restricted+LowIL"
                    ));
                }
            }
        } else {
            report
                .limitations
                .push("AppContainer explicitly disabled by config".into());
        }

        // Create pipes with inheritable child ends and non-inheritable Broker ends.
        let pipe_sa = SecurityAttributes {
            n_length: size_of::<SecurityAttributes>() as Dword,
            lp_security_descriptor: null_mut(),
            b_inherit_handle: TRUE,
        };
        let mut stdin_read: Handle = null_mut();
        let mut stdin_write: Handle = null_mut();
        let mut stdout_read: Handle = null_mut();
        let mut stdout_write: Handle = null_mut();
        if unsafe { CreatePipe(&mut stdin_read, &mut stdin_write, &pipe_sa, 0) } == 0 {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(io::Error::last_os_error());
        }
        if unsafe { CreatePipe(&mut stdout_read, &mut stdout_write, &pipe_sa, 0) } == 0 {
            let e = io::Error::last_os_error();
            unsafe {
                CloseHandle(stdin_read);
                CloseHandle(stdin_write);
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(e);
        }
        unsafe {
            SetHandleInformation(stdin_write, HANDLE_FLAG_INHERIT, 0);
            SetHandleInformation(stdout_read, HANDLE_FLAG_INHERIT, 0);
        }

        // Build StartupInfoExW attributes.
        let mut attr_count: Dword = 1; // HANDLE_LIST
        if config.enable_win32k_lockdown {
            attr_count += 2; // MITIGATION_POLICY + CHILD_PROCESS_POLICY
        }
        if ac_profile_name.is_some() {
            attr_count += 1; // SECURITY_CAPABILITIES
        }

        let mut list_size: usize = 0;
        unsafe { InitializeProcThreadAttributeList(null_mut(), attr_count, 0, &mut list_size) };
        let mut attr_buf = vec![0u8; list_size];
        let attr_ptr = attr_buf.as_mut_ptr() as *mut c_void;
        if unsafe { InitializeProcThreadAttributeList(attr_ptr, attr_count, 0, &mut list_size) }
            == 0
        {
            let e = io::Error::last_os_error();
            unsafe {
                CloseHandle(stdin_read);
                CloseHandle(stdin_write);
                CloseHandle(stdout_read);
                CloseHandle(stdout_write);
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(e);
        }
        let _attr_guard = AttrListGuard(attr_ptr);

        let mut inherit_handles = [stdin_read, stdout_write];
        if unsafe {
            UpdateProcThreadAttribute(
                attr_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherit_handles.as_mut_ptr() as *const c_void,
                inherit_handles.len() * size_of::<Handle>(),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let mitigation_flags: u64;
        let child_policy: Dword = PROCESS_CREATION_CHILD_PROCESS_RESTRICTED;
        if config.enable_win32k_lockdown {
            mitigation_flags = PROCESS_CREATION_MITIGATION_POLICY_DEP_ENABLE
                | PROCESS_CREATION_MITIGATION_POLICY_SEHOP_ENABLE
                | PROCESS_CREATION_MITIGATION_POLICY_WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON
                | PROCESS_CREATION_MITIGATION_POLICY_EXTENSION_POINT_DISABLE_ALWAYS_ON
                | PROCESS_CREATION_MITIGATION_POLICY_PROHIBIT_DYNAMIC_CODE_ALWAYS_ON
                | PROCESS_CREATION_MITIGATION_POLICY_IMAGE_LOAD_PREFER_SYSTEM32_ALWAYS_ON;
            if unsafe {
                UpdateProcThreadAttribute(
                    attr_ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY,
                    &mitigation_flags as *const u64 as *const c_void,
                    size_of::<u64>(),
                    null_mut(),
                    null_mut(),
                )
            } == 0
            {
                let e = io::Error::last_os_error();
                cleanup_spawn_handles(
                    &[stdin_read, stdin_write, stdout_read, stdout_write],
                    null_mut(),
                    &ac_profile_name,
                    ac_sid,
                    &stage_dir,
                );
                return Err(e);
            }

            if unsafe {
                UpdateProcThreadAttribute(
                    attr_ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY,
                    &child_policy as *const Dword as *const c_void,
                    size_of::<Dword>(),
                    null_mut(),
                    null_mut(),
                )
            } == 0
            {
                let e = io::Error::last_os_error();
                cleanup_spawn_handles(
                    &[stdin_read, stdin_write, stdout_read, stdout_write],
                    null_mut(),
                    &ac_profile_name,
                    ac_sid,
                    &stage_dir,
                );
                return Err(e);
            }
            report.windows_win32k_disabled = true;
            report.windows_dynamic_code_disabled = true;
            report.windows_child_process_restricted = true;
        }

        let sec_caps = SecurityCapabilities {
            app_container_sid: ac_sid,
            capabilities: null_mut(),
            capability_count: 0,
            reserved: 0,
        };
        if ac_profile_name.is_some()
            && unsafe {
                UpdateProcThreadAttribute(
                    attr_ptr,
                    0,
                    PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
                    &sec_caps as *const SecurityCapabilities as *const c_void,
                    size_of::<SecurityCapabilities>(),
                    null_mut(),
                    null_mut(),
                )
            } == 0
        {
            let e = io::Error::last_os_error();
            cleanup_spawn_handles(
                &[stdin_read, stdin_write, stdout_read, stdout_write],
                null_mut(),
                &ac_profile_name,
                ac_sid,
                &stage_dir,
            );
            return Err(e);
        }

        // Create Job Object first so child can be assigned before resuming.
        let h_job = unsafe { CreateJobObjectW(null(), null()) };
        if h_job.is_null() {
            let e = io::Error::last_os_error();
            cleanup_spawn_handles(
                &[stdin_read, stdin_write, stdout_read, stdout_write],
                null_mut(),
                &ac_profile_name,
                ac_sid,
                &stage_dir,
            );
            return Err(e);
        }
        let mut ext: JobObjectExtendedLimitInformation = unsafe { std::mem::zeroed() };
        ext.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS
            | JOB_OBJECT_LIMIT_PROCESS_MEMORY;
        if config.cpu_time_limit_ms > 0 {
            ext.basic_limit_information.limit_flags |= JOB_OBJECT_LIMIT_JOB_TIME;
            ext.basic_limit_information.per_job_user_time_limit =
                (config.cpu_time_limit_ms as i64).saturating_mul(10_000);
        }
        ext.basic_limit_information.active_process_limit = config.max_processes.max(1);
        ext.process_memory_limit = config.memory_limit_bytes;
        if unsafe {
            SetInformationJobObject(
                h_job,
                JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                &ext as *const JobObjectExtendedLimitInformation as *const c_void,
                size_of::<JobObjectExtendedLimitInformation>() as Dword,
            )
        } == 0
        {
            let e = io::Error::last_os_error();
            cleanup_spawn_handles(
                &[stdin_read, stdin_write, stdout_read, stdout_write],
                h_job,
                &ac_profile_name,
                ac_sid,
                &stage_dir,
            );
            return Err(e);
        }
        let ui_limit = JobObjectBasicUiRestrictions {
            ui_restrictions_class: JOB_OBJECT_UILIMIT_ALL,
        };
        if unsafe {
            SetInformationJobObject(
                h_job,
                JOB_OBJECT_BASIC_UI_RESTRICTIONS_CLASS,
                &ui_limit as *const JobObjectBasicUiRestrictions as *const c_void,
                size_of::<JobObjectBasicUiRestrictions>() as Dword,
            )
        } == 0
        {
            let e = io::Error::last_os_error();
            cleanup_spawn_handles(
                &[stdin_read, stdin_write, stdout_read, stdout_write],
                h_job,
                &ac_profile_name,
                ac_sid,
                &stage_dir,
            );
            return Err(e);
        }
        report.windows_job_ui_restricted = true;

        // Spawn process suspended under either AppContainer OR Restricted+LowIL token.
        let mut si: StartupInfoExW = unsafe { std::mem::zeroed() };
        si.startup_info.cb = size_of::<StartupInfoExW>() as Dword;
        si.startup_info.dw_flags = STARTF_USESTDHANDLES | STARTF_USESHOWWINDOW;
        si.startup_info.w_show_window = 0;
        si.startup_info.h_std_input = stdin_read;
        si.startup_info.h_std_output = stdout_write;
        si.startup_info.h_std_error = null_mut();
        si.lp_attribute_list = attr_ptr;

        let mut cmdline = to_wide_nul(&format!("\"{}\"", launch_exe.display()));
        let w_app = to_wide_path(&launch_exe);
        let w_cwd = to_wide_path(&stage_dir);
        let mut pi: ProcessInformation = unsafe { std::mem::zeroed() };
        let flags = CREATE_SUSPENDED | DETACHED_PROCESS | EXTENDED_STARTUPINFO_PRESENT;

        let spawn_ok = if ac_profile_name.is_some() {
            unsafe {
                CreateProcessW(
                    w_app.as_ptr(),
                    cmdline.as_mut_ptr(),
                    null(),
                    null(),
                    TRUE,
                    flags,
                    null_mut(),
                    w_cwd.as_ptr(),
                    &si,
                    &mut pi,
                )
            }
        } else {
            let tok = create_restricted_low_il_token()?;
            report.windows_restricted_token = true;
            report.windows_integrity_rid = 0x1000;
            let ok = unsafe {
                CreateProcessAsUserW(
                    tok,
                    w_app.as_ptr(),
                    cmdline.as_mut_ptr(),
                    null(),
                    null(),
                    TRUE,
                    flags,
                    null_mut(),
                    w_cwd.as_ptr(),
                    &si,
                    &mut pi,
                )
            };
            unsafe { CloseHandle(tok) };
            ok
        };

        unsafe {
            CloseHandle(stdin_read);
            CloseHandle(stdout_write);
        }

        if spawn_ok == 0 {
            let err = io::Error::last_os_error();
            unsafe {
                CloseHandle(stdin_write);
                CloseHandle(stdout_read);
                CloseHandle(h_job);
                if let Some(ref prof) = ac_profile_name {
                    let wp = to_wide_nul(prof);
                    DeleteAppContainerProfile(wp.as_ptr());
                }
                if !ac_sid.is_null() {
                    FreeSid(ac_sid);
                }
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }

        if unsafe { AssignProcessToJobObject(h_job, pi.h_process) } == 0 {
            let err = io::Error::last_os_error();
            unsafe {
                TerminateProcess(pi.h_process, 1);
                CloseHandle(pi.h_thread);
                CloseHandle(pi.h_process);
                CloseHandle(stdin_write);
                CloseHandle(stdout_read);
                CloseHandle(h_job);
                if let Some(ref prof) = ac_profile_name {
                    let wp = to_wide_nul(prof);
                    DeleteAppContainerProfile(wp.as_ptr());
                }
                if !ac_sid.is_null() {
                    FreeSid(ac_sid);
                }
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }

        if unsafe { ResumeThread(pi.h_thread) } == u32::MAX {
            let err = io::Error::last_os_error();
            unsafe {
                TerminateJobObject(h_job, 1);
                CloseHandle(pi.h_thread);
                CloseHandle(pi.h_process);
                CloseHandle(stdin_write);
                CloseHandle(stdout_read);
                CloseHandle(h_job);
            }
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }
        unsafe { CloseHandle(pi.h_thread) };

        let _ = &mut launch_exe;
        report.pid = pi.dw_process_id;
        report.confined = report.windows_appcontainer_active;

        let stdin_file = unsafe { File::from_raw_handle(stdin_write) };
        let stdout_file = unsafe { File::from_raw_handle(stdout_read) };

        let proc_handle = Self {
            h_job,
            h_process: pi.h_process,
            writer: TimedFrameWriter::spawn(stdin_file),
            reader: TimedFrameReader::spawn(stdout_file),
            ac_profile_name,
            ac_sid,
            stage_dir: Some(stage_dir),
        };
        Ok((proc_handle, pi.dw_process_id, report))
    }

    pub fn write_frame_timeout(
        &mut self,
        msg_type: u16,
        payload: &[u8],
        timeout: Duration,
    ) -> Result<(), IpcError> {
        self.writer.write_frame_timeout(msg_type, payload, timeout)
    }

    pub fn reader(&self) -> &TimedFrameReader {
        &self.reader
    }

    pub fn terminate_now(&mut self) {
        if !self.h_job.is_null() {
            unsafe { TerminateJobObject(self.h_job, 1) };
        }
        if !self.h_process.is_null() {
            unsafe { WaitForSingleObject(self.h_process, WAIT_TIMEOUT_MS) };
        }
    }

    pub fn try_exit_code(&mut self) -> Option<i32> {
        if self.h_process.is_null() {
            return None;
        }
        let mut code: Dword = 0;
        let ok = unsafe { GetExitCodeProcess(self.h_process, &mut code) };
        if ok != 0 && code != STILL_ACTIVE {
            Some(code as i32)
        } else {
            None
        }
    }
}

impl Drop for WindowsConfinedProcess {
    fn drop(&mut self) {
        if !self.h_job.is_null() {
            unsafe {
                TerminateJobObject(self.h_job, 0);
                CloseHandle(self.h_job);
            }
            self.h_job = null_mut();
        }
        if !self.h_process.is_null() {
            // Wait briefly so Windows releases image lock on staged .exe before cleanup.
            unsafe {
                WaitForSingleObject(self.h_process, WAIT_TIMEOUT_MS);
                CloseHandle(self.h_process);
            }
            self.h_process = null_mut();
        }
        if let Some(ref prof) = self.ac_profile_name {
            let wp = to_wide_nul(prof);
            unsafe { DeleteAppContainerProfile(wp.as_ptr()) };
        }
        if !self.ac_sid.is_null() {
            unsafe { FreeSid(self.ac_sid) };
            self.ac_sid = null_mut();
        }
        if let Some(dir) = self.stage_dir.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

#[allow(dead_code)]
const _KEEP_ALREADY_EXISTS: Dword = ERROR_ALREADY_EXISTS + ERROR_INSUFFICIENT_BUFFER;
