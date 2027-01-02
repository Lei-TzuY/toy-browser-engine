//! Linux OS-confinement for Renderer workers:
//! - `pre_exec` async-signal-safe confinement: close fds >= 3,
//!   `PR_SET_DUMPABLE=0`, best-effort unprivileged namespaces
//!   (`CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC | CLONE_NEWNS` with honest
//!   fallback reporting when restricted by kernel AppArmor/sysctl), mandatory
//!   `PR_SET_NO_NEW_PRIVS=1`, and `RLIMIT_{AS,CPU,CORE,NOFILE}` caps.
//! - Worker startup strict `seccomp-bpf` allowlist (`PR_SET_SECCOMP`
//!   `SECCOMP_MODE_FILTER`) returning `EPERM` (`0x0005_0001`) on forbidden
//!   syscalls (`open`, `openat`, `openat2`, `socket`, `connect`, `execve`,
//!   `fork`, `vfork`, `clone`, `ptrace`, `process_vm_readv`, `io_uring_setup`)
//!   and on `tgkill` / `prlimit64` aimed at any other process.

use std::fs;
use std::io;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use crate::ipc::{IpcError, TimedFrameReader, TimedFrameWriter};
use crate::sandbox::{ConfinementConfig, ConfinementReport};

// prctl / clone / rlimit constants verified against Linux UAPI headers
const PR_SET_DUMPABLE: i32 = 4;
const PR_GET_SECCOMP: i32 = 21;
const PR_SET_SECCOMP: i32 = 22;
const PR_SET_NO_NEW_PRIVS: i32 = 38;
const PR_GET_NO_NEW_PRIVS: i32 = 39;
const SECCOMP_MODE_FILTER: usize = 2;

const CLONE_NEWNS: i32 = 0x0002_0000;
const CLONE_NEWIPC: i32 = 0x0800_0000;
const CLONE_NEWUSER: i32 = 0x1000_0000;
const CLONE_NEWNET: i32 = 0x4000_0000;

const RLIMIT_CPU: i32 = 0;
const RLIMIT_FSIZE: i32 = 1;
const RLIMIT_CORE: i32 = 4;
const RLIMIT_NOFILE: i32 = 7;
const RLIMIT_AS: i32 = 9;

const O_WRONLY: i32 = 1;

// BPF instruction constants (`<linux/filter.h>` & `<linux/seccomp.h>`)
const BPF_LD: u16 = 0x00;
const BPF_W: u16 = 0x00;
const BPF_ABS: u16 = 0x20;
const BPF_JMP: u16 = 0x05;
const BPF_JEQ: u16 = 0x10;
const BPF_K: u16 = 0x00;
const BPF_RET: u16 = 0x06;

const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const SECCOMP_RET_ERRNO_EPERM: u32 = 0x0005_0001; // SECCOMP_RET_ERRNO | EPERM(1)
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;

#[cfg(target_arch = "x86_64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xC000_003E;
#[cfg(target_arch = "aarch64")]
const EXPECTED_AUDIT_ARCH: u32 = 0xC000_00B7;

#[repr(C)]
struct RLimit {
    rlim_cur: u64,
    rlim_max: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SockFilter {
    code: u16,
    jt: u8,
    jf: u8,
    k: u32,
}

#[repr(C)]
struct SockFprog {
    len: u16,
    filter: *const SockFilter,
}

extern "C" {
    fn prctl(option: i32, ...) -> i32;
    fn unshare(flags: i32) -> i32;
    fn setrlimit(resource: i32, rlim: *const RLimit) -> i32;
    fn open(pathname: *const i8, flags: i32, ...) -> i32;
    fn write(fd: i32, buf: *const u8, count: usize) -> isize;
    fn close(fd: i32) -> i32;
    fn getuid() -> u32;
    fn getgid() -> u32;
}

/// Async-signal-safe decimal writer for `/proc/self/{uid_map,gid_map}` inside `pre_exec`.
fn write_proc_bytes(path_cstr: &'static [u8], data: &[u8]) {
    let fd = unsafe { open(path_cstr.as_ptr() as *const i8, O_WRONLY) };
    if fd >= 0 {
        let _ = unsafe { write(fd, data.as_ptr(), data.len()) };
        let _ = unsafe { close(fd) };
    }
}

fn format_id_map(id: u32, buf: &mut [u8; 64]) -> usize {
    fn push_u32(mut n: u32, out: &mut [u8; 64], pos: &mut usize) {
        let mut tmp = [0u8; 12];
        let mut tlen = 0;
        if n == 0 {
            tmp[0] = b'0';
            tlen = 1;
        } else {
            while n > 0 {
                tmp[tlen] = b'0' + (n % 10) as u8;
                n /= 10;
                tlen += 1;
            }
        }
        while tlen > 0 {
            tlen -= 1;
            out[*pos] = tmp[tlen];
            *pos += 1;
        }
    }
    let mut pos = 0usize;
    push_u32(id, buf, &mut pos);
    buf[pos] = b' ';
    pos += 1;
    push_u32(id, buf, &mut pos);
    buf[pos] = b' ';
    pos += 1;
    buf[pos] = b'1';
    pos += 1;
    buf[pos] = b'\n';
    pos += 1;
    pos
}

/// Syscall allowlist for pure compute + stdio pipe IPC after startup font preload.
/// Notice: `open`, `openat`, `openat2`, `newfstatat`, `statx`, `socket`,
/// `connect`, `bind`, `sendto`, `execve`, `execveat`, `fork`, `vfork`,
/// `clone`, `clone3`, `ptrace`, `process_vm_readv`, and `io_uring_setup` are
/// ALL excluded and return `-EPERM`. `prctl` is allowed ONLY for read-only
/// `PR_GET_SECCOMP` / `PR_GET_NO_NEW_PRIVS` queries (validated below in BPF).
/// `tgkill` and `prlimit64` are argument-checked by [`self_only_rules`].
#[cfg(target_arch = "x86_64")]
const NR_PRCTL: u32 = 157;
#[cfg(target_arch = "aarch64")]
const NR_PRCTL: u32 = 167;
#[cfg(target_arch = "x86_64")]
const NR_TGKILL: u32 = 234;
#[cfg(target_arch = "aarch64")]
const NR_TGKILL: u32 = 131;
#[cfg(target_arch = "x86_64")]
const NR_PRLIMIT64: u32 = 302;
#[cfg(target_arch = "aarch64")]
const NR_PRLIMIT64: u32 = 261;

#[cfg(target_arch = "x86_64")]
const ALLOWED_SYSCALLS: &[u32] = &[
    0,   // read
    1,   // write
    3,   // close
    5,   // fstat
    8,   // lseek
    9,   // mmap
    10,  // mprotect
    11,  // munmap
    12,  // brk
    13,  // rt_sigaction
    14,  // rt_sigprocmask
    15,  // rt_sigreturn
    20,  // writev
    24,  // sched_yield
    25,  // mremap
    28,  // madvise
    35,  // nanosleep
    39,  // getpid
    60,  // exit
    96,  // gettimeofday
    102, // getuid
    104, // getgid
    107, // geteuid
    108, // getegid
    131, // sigaltstack
    186, // gettid
    202, // futex
    204, // sched_getaffinity
    228, // clock_gettime
    230, // clock_nanosleep
    231, // exit_group
    273, // set_robust_list
    318, // getrandom
    334, // rseq
];

#[cfg(target_arch = "aarch64")]
const ALLOWED_SYSCALLS: &[u32] = &[
    63,  // read
    64,  // write
    66,  // writev
    57,  // close
    80,  // fstat
    62,  // lseek
    222, // mmap
    226, // mprotect
    215, // munmap
    214, // brk
    134, // rt_sigaction
    135, // rt_sigprocmask
    139, // rt_sigreturn
    124, // sched_yield
    216, // mremap
    233, // madvise
    101, // nanosleep
    172, // getpid
    93,  // exit
    169, // gettimeofday
    174, // getuid
    176, // getgid
    175, // geteuid
    177, // getegid
    132, // sigaltstack
    178, // gettid
    98,  // futex
    123, // sched_getaffinity
    113, // clock_gettime
    115, // clock_nanosleep
    94,  // exit_group
    99,  // set_robust_list
    278, // getrandom
    293, // rseq
];

/// `tgkill` and `prlimit64` select their target by PID. The worker shares the
/// Broker's UID and PID namespace, so unrestricted they would let a compromised
/// Renderer kill, or rewrite the limits of, the Broker, sibling Renderers and
/// any other process of the same user. Permit only:
/// - `tgkill(own_pid, ..)`, which `abort()` needs;
/// - `prlimit64(0, _, NULL, _)`, i.e. reading the worker's own limits.
///
/// Expects the syscall number in the accumulator, and leaves it there when
/// neither rule matches. PIDs are compared as 32 bits because the kernel takes
/// them as `pid_t` and ignores the upper half of the register.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn self_only_rules(own_pid: u32) -> [SockFilter; 14] {
    const LOAD: u16 = BPF_LD | BPF_W | BPF_ABS;
    const JEQ: u16 = BPF_JMP | BPF_JEQ | BPF_K;
    const RET: u16 = BPF_RET | BPF_K;
    let op = |code, jt, jf, k| SockFilter { code, jt, jf, k };
    [
        op(JEQ, 0, 4, NR_TGKILL),
        op(LOAD, 0, 0, 16), // args[0]: tgid
        op(JEQ, 0, 1, own_pid),
        op(RET, 0, 0, SECCOMP_RET_ALLOW),
        op(RET, 0, 0, SECCOMP_RET_ERRNO_EPERM),
        op(JEQ, 0, 8, NR_PRLIMIT64),
        op(LOAD, 0, 0, 16), // args[0]: pid, 0 = self
        op(JEQ, 0, 5, 0),
        op(LOAD, 0, 0, 32), // args[2]: new_limit, low half
        op(JEQ, 0, 3, 0),
        op(LOAD, 0, 0, 36), // args[2]: new_limit, high half
        op(JEQ, 0, 1, 0),
        op(RET, 0, 0, SECCOMP_RET_ALLOW),
        op(RET, 0, 0, SECCOMP_RET_ERRNO_EPERM),
    ]
}

#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
fn install_seccomp_bpf() -> Result<(), String> {
    let n = ALLOWED_SYSCALLS.len();
    let self_only = self_only_rules(std::process::id());
    let mut filter = Vec::with_capacity(n + self_only.len() + 12);
    // 1. Validate seccomp_data.arch (offset 4) == EXPECTED_AUDIT_ARCH
    filter.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 4,
    });
    filter.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: EXPECTED_AUDIT_ARCH,
    });
    filter.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_KILL_PROCESS,
    });

    // 2. Load seccomp_data.nr (offset 0)
    filter.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 0,
    });

    // 3. Match unconditional allowed syscalls -> jump directly to RET_ALLOW
    // (at +7 after the self-only rules that follow this loop)
    for (idx, &nr) in ALLOWED_SYSCALLS.iter().enumerate() {
        let jump_to_allow = (n - idx + self_only.len() + 6) as u8;
        filter.push(SockFilter {
            code: BPF_JMP | BPF_JEQ | BPF_K,
            jt: jump_to_allow,
            jf: 0,
            k: nr,
        });
    }

    // 4. Specialize `tgkill` and `prlimit64`: this process only.
    filter.extend_from_slice(&self_only);

    // 5. Specialize `prctl`: permit ONLY `PR_GET_SECCOMP` (21) and `PR_GET_NO_NEW_PRIVS` (39).
    // +0: JEQ NR_PRCTL
    filter.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 5,
        k: NR_PRCTL,
    });
    // +1: LD args[0] high 32 bits (offset 20 on little-endian 64-bit)
    filter.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 20,
    });
    // +2: high 32 bits must be 0
    filter.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 0,
        jf: 3,
        k: 0,
    });
    // +3: LD args[0] low 32 bits (offset 16)
    filter.push(SockFilter {
        code: BPF_LD | BPF_W | BPF_ABS,
        jt: 0,
        jf: 0,
        k: 16,
    });
    // +4: JEQ PR_GET_SECCOMP (21) -> RET_ALLOW (+7)
    filter.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 2,
        jf: 0,
        k: PR_GET_SECCOMP as u32,
    });
    // +5: JEQ PR_GET_NO_NEW_PRIVS (39) -> RET_ALLOW (+7)
    filter.push(SockFilter {
        code: BPF_JMP | BPF_JEQ | BPF_K,
        jt: 1,
        jf: 0,
        k: PR_GET_NO_NEW_PRIVS as u32,
    });

    // +6: Default deny with EPERM
    filter.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ERRNO_EPERM,
    });
    // +7: Allow target
    filter.push(SockFilter {
        code: BPF_RET | BPF_K,
        jt: 0,
        jf: 0,
        k: SECCOMP_RET_ALLOW,
    });

    let prog = SockFprog {
        len: filter.len() as u16,
        filter: filter.as_ptr(),
    };
    let rc = unsafe {
        prctl(
            PR_SET_SECCOMP,
            SECCOMP_MODE_FILTER,
            &prog as *const SockFprog as usize,
            0usize,
            0usize,
        )
    };
    if rc != 0 {
        return Err(format!(
            "prctl(PR_SET_SECCOMP) failed: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
fn install_seccomp_bpf() -> Result<(), String> {
    Err("seccomp-bpf filter only encoded for x86_64 and aarch64".to_string())
}

/// Apply worker-side Linux seccomp-bpf + file-size cap BEFORE handling IPC
/// commands, and query live `/proc/self/status` + namespace IDs.
pub fn apply_worker_seccomp_and_probe(enable_seccomp: bool) -> ConfinementReport {
    let mut rep = ConfinementReport {
        platform: "linux".to_string(),
        pid: std::process::id(),
        ..ConfinementReport::default()
    };

    // Query namespace isolation BEFORE seccomp locks out readlink!
    if let (Ok(broker_net), Ok(self_net)) = (
        std::env::var("TBE_BROKER_NET_NS"),
        fs::read_link("/proc/self/ns/net"),
    ) {
        rep.linux_net_namespace_isolated = self_net.to_string_lossy() != broker_net;
    }
    if let (Ok(broker_user), Ok(self_user)) = (
        std::env::var("TBE_BROKER_USER_NS"),
        fs::read_link("/proc/self/ns/user"),
    ) {
        rep.linux_user_namespace_isolated = self_user.to_string_lossy() != broker_user;
    }
    if !rep.linux_net_namespace_isolated {
        rep.limitations.push(
            "Linux network namespace unshare restricted by host kernel; relying on seccomp-bpf socket/connect block".into(),
        );
    }

    if enable_seccomp {
        // Read current NoNewPrivs before installing seccomp; enforce NNP + zero dumpable + zero fsize ONLY when locking down.
        rep.linux_no_new_privs =
            unsafe { prctl(PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) } == 1;
        if !rep.linux_no_new_privs
            && unsafe { prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) } == 0
        {
            rep.linux_no_new_privs =
                unsafe { prctl(PR_GET_NO_NEW_PRIVS, 0usize, 0usize, 0usize, 0usize) } == 1;
        }

        unsafe {
            let _ = prctl(PR_SET_DUMPABLE, 0usize, 0usize, 0usize, 0usize);
            let zero_fsize = RLimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            let _ = setrlimit(RLIMIT_FSIZE, &zero_fsize);
        }

        match install_seccomp_bpf() {
            Ok(()) => {
                rep.linux_seccomp_active =
                    unsafe { prctl(PR_GET_SECCOMP, 0usize, 0usize, 0usize, 0usize) } == 2;
            }
            Err(err) => {
                rep.limitations.push(err);
            }
        }
    } else {
        rep.limitations
            .push("seccomp-bpf explicitly disabled by config".into());
    }

    rep.confined = rep.linux_no_new_privs && rep.linux_seccomp_active;
    rep
}

pub struct LinuxConfinedProcess {
    child: Child,
    writer: TimedFrameWriter,
    reader: TimedFrameReader,
}

impl LinuxConfinedProcess {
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

        let broker_net_ns = fs::read_link("/proc/self/ns/net")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let broker_user_ns = fs::read_link("/proc/self/ns/user")
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let mem_limit = config.memory_limit_bytes as u64;
        let cpu_secs = if config.cpu_time_limit_ms > 0 {
            (config.cpu_time_limit_ms.div_ceil(1000)).max(1)
        } else {
            0
        };
        let try_ns = config.enable_namespaces;

        let mut cmd = Command::new(worker_exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env("TBE_BROKER_NET_NS", broker_net_ns)
            .env("TBE_BROKER_USER_NS", broker_user_ns)
            .env(
                "TBE_SANDBOX_SECCOMP",
                if config.enable_seccomp { "1" } else { "0" },
            );

        // SAFETY: closure invokes only async-signal-safe POSIX/Linux syscalls
        // with zero heap allocations between fork and execve.
        unsafe {
            cmd.pre_exec(move || {
                // Close any leaked file descriptors >= 3.
                for fd in 3..1024 {
                    let _ = close(fd);
                }

                let _ = prctl(PR_SET_DUMPABLE, 0usize, 0usize, 0usize, 0usize);

                if try_ns {
                    let uid = getuid();
                    let gid = getgid();
                    // Try full user+net+ipc+mnt unshare first; fallback to net-only if possible.
                    if unshare(CLONE_NEWUSER | CLONE_NEWNET | CLONE_NEWIPC | CLONE_NEWNS) == 0 {
                        write_proc_bytes(b"/proc/self/setgroups\0", b"deny\n");
                        let mut ubuf = [0u8; 64];
                        let ulen = format_id_map(uid, &mut ubuf);
                        write_proc_bytes(b"/proc/self/uid_map\0", &ubuf[..ulen]);
                        let mut gbuf = [0u8; 64];
                        let glen = format_id_map(gid, &mut gbuf);
                        write_proc_bytes(b"/proc/self/gid_map\0", &gbuf[..glen]);
                    } else {
                        let _ = unshare(CLONE_NEWUSER | CLONE_NEWNET);
                    }
                }

                if prctl(PR_SET_NO_NEW_PRIVS, 1usize, 0usize, 0usize, 0usize) != 0 {
                    return Err(io::Error::last_os_error());
                }

                let zero_core = RLimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                let _ = setrlimit(RLIMIT_CORE, &zero_core);

                let nofile = RLimit {
                    rlim_cur: 32,
                    rlim_max: 32,
                };
                let _ = setrlimit(RLIMIT_NOFILE, &nofile);

                if mem_limit > 0 {
                    let as_limit = RLimit {
                        rlim_cur: mem_limit,
                        rlim_max: mem_limit,
                    };
                    if setrlimit(RLIMIT_AS, &as_limit) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                }

                if cpu_secs > 0 {
                    let cpu_limit = RLimit {
                        rlim_cur: cpu_secs,
                        rlim_max: cpu_secs,
                    };
                    let _ = setrlimit(RLIMIT_CPU, &cpu_limit);
                }

                Ok(())
            });
        }

        let mut child = cmd.spawn()?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing worker stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing worker stdout"))?;

        let rep = ConfinementReport {
            platform: "linux".to_string(),
            pid,
            linux_no_new_privs: true,
            ..ConfinementReport::default()
        };

        Ok((
            Self {
                child,
                writer: TimedFrameWriter::spawn(stdin),
                reader: TimedFrameReader::spawn(stdout),
            },
            pid,
            rep,
        ))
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
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    pub fn try_exit_code(&mut self) -> Option<i32> {
        match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        }
    }
}

impl Drop for LinuxConfinedProcess {
    fn drop(&mut self) {
        self.terminate_now();
    }
}
