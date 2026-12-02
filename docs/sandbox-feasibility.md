# M2-R6 Renderer Sandbox Feasibility & Threat-Model Architecture (Experimental Design + PoC)

> **Scope & Safety Notice:** This document analyzes OS-level renderer process sandboxing for `toy-browser-engine` and accompanies an independent, non-merged experimental PoC (`src/sandbox_poc.rs`, `tests/sandbox_isolation_poc.rs` on branch `exp/m2-r6-renderer-sandbox-poc`). Process separation alone is **not** a sandbox, and the Restricted Token + Low Integrity + Job Object PoC implemented here is **not** sufficient for arbitrary untrusted web browsing or production release.

---

## 1. Current Single-Process Architecture vs Target Multi-Process Split

Today (`main.rs` + `browser_cookie_session_final.rs`), `browser_engine.exe` parses untrusted HTML/CSS/SVG/images, executes JavaScript (`script/`), lays out/paints bitmaps, and holds privileged host capabilities (`net/`, `cookie`, `hsts`, `local_root` file reads, `clipboard.rs`, OS `HWND` input) inside **one OS process and one security token**. A memory-safety bug, parser panic, infinite/expensive JS/layout loop, or confused-deputy flaw in rendering directly shares address space and OS privileges with the user's session.

### Proposed Broker / Renderer Module Boundary

| Domain | Trusted **Broker** Process (Normal User IL) | Untrusted **Renderer** Process(es) (Confined OS Sandbox) |
|---|---|---|
| **UI & OS Integration** | `src/main.rs`, `src/tab_strip.rs`, `src/tabs.rs`, `src/toolbar.rs`, `src/platform.rs`, `vendor/minifb` windowing & HWND | None (no HWND ownership, no raw keyboard/pointer hook) |
| **System Clipboard & Creds** | `src/clipboard.rs` (`SystemClipboard`), `cookie.rs`, `cookie_network.rs`, `cookie_same_site.rs`, `hsts.rs`, `session_network.rs` | None (no direct OS clipboard handle, cookie jar, or HSTS cache write access) |
| **Network & File I/O** | `src/net/` (`DefaultLoader`, TLS via `rustls`/`webpki-roots`, `scope.rs` / `read_within`, redirect/CORS/CORP/COEP/SRI policy) | None (zero outbound sockets, zero direct filesystem opens outside broker-passed readonly/shared handles) |
| **Parsing, Layout, Script, Paint** | Coordinator orchestration & compositor blitting only | `html/`, `css/`, `style/`, `layout/`, `paint/`, `script/`, `dom/`, `editing/`, `validation/`, `forms/`, `select_state.rs`, `text.rs`, `image/`, `svg/`, `canvas/`, `animation/`, `transition/` |

---

## 2. IPC Framing, Capability Mediation & Trust Boundaries

1. **Transport & Framing:**
   - Dedicated per-renderer bidirectional IPC channel (`stdin`/`stdout` length-prefixed frames in PoC; Win32 Named Pipe / Anonymous Section / UNIX `socketpair` + `SCM_RIGHTS` or shared-memory ring buffer in M3).
   - Hard upper bound per frame (`<= 4 MiB` control message in PoC; bounded fixed-size shared-memory framebuffer slots for rendered RGBA/BGRA frames in M3) to prevent Broker OOM from malicious length prefixes.
2. **Untrusted-Input Assumption:**
   - Every message coming **from** the Renderer to the Broker is untrusted. The Broker MUST re-validate enums, paths/URLs (`Origin`, `Cors`, `SubresourceIntegrity`, `is_mixed_content`), pixel dimensions (`checked_mul`), and text lengths.
   - The Renderer holds **zero ambient authority**: if a page calls `fetch()` or `<img src>`, the Renderer sends a capability request `(request_id, destination, url, referrer_policy)` to the Broker; the Broker evaluates CORS/CORP/HSTS/cookies/local-root scope and returns only immutable response bytes.
   - Clipboard access occurs strictly in the Broker on explicit trusted user gesture (`Ctrl+C`/`Ctrl+X`/`Ctrl+V`), never unconditionally from Renderer JS or IPC.

---

## 3. Windows Confinement Design (M2-R6 PoC vs M3 Target)

| Mechanism | M2-R6 Executable PoC (`src/sandbox_poc.rs`) | Full M3 Production-Grade Target |
|---|---|---|
| **Identity / Token** | `CreateRestrictedToken(DISABLE_MAX_PRIVILEGE)` with restricting SIDs (`TokenUser`, `Everyone`, `NT AUTHORITY\RESTRICTED`, `BUILTIN\Users`) + `TokenIntegrityLevel = S-1-16-4096` (Low IL) | **AppContainer** (`CreateAppContainerProfile` per-origin/site capabilityless SID + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES`) + `TokenIntegrityLevel` Low or `AppContainer` (`S-1-16-4096` / Package SID) |
| **Job Object Limits** | `ACTIVE_PROCESS=1` (blocks `CreateProcess` child spawning), `KILL_ON_JOB_CLOSE`, `PROCESS_MEMORY=256 MiB` | Same + `PER_JOB_USER_TIME_LIMIT` / CPU rate control + per-tab memory quotas |
| **UIPI / Desktop** | `JOB_OBJECT_UILIMIT_ALL` (`HANDLES \| READCLIPBOARD \| WRITECLIPBOARD \| SYSTEMPARAMETERS \| DISPLAYSETTINGS \| GLOBALATOMS \| DESKTOP \| EXITWINDOWS`) — empirical finding: headless renderer workers MUST NOT statically link `user32.dll` (otherwise `user32!UserClientDllInitialize` fails with `0xC0000142` connecting to the Medium-IL desktop before `main()`) | Dedicated restricted Desktop (`CreateDesktopW`) / headless offscreen Renderer with zero USER/GDI desktop import or handle |
| **Mitigation Policies** | Not yet wired in PoC | `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY`: `WIN32K_SYSTEM_CALL_DISABLE`, `DYNAMIC_CODE_DISABLE`, `EXTENSION_POINT_DISABLE`, `FONT_DISABLE` (custom font stream via Broker), `CHILD_PROCESS_CREATION_RESTRICTED` |
| **Network Isolation** | Not enforced inside Low IL token alone (`OutboundTcp` still possible if not WinINet/FW-blocked!) | AppContainer with **zero** `internetClient` / `privateNetworkClientServer` capabilities (OS kernel drops all socket/loopback operations in the Renderer!) |

---

## 4. Linux Confinement Plan (M3 Roadmap)

1. **Namespaces (`clone` / `unshare`):** `CLONE_NEWUSER` (unprivileged UID/GID mapping), `CLONE_NEWNET` (empty network namespace: zero NICs, zero loopback bypass, zero DNS), `CLONE_NEWNS` + `pivot_root` into empty read-only rootfs, `CLONE_NEWPID`, `CLONE_NEWIPC`.
2. **Privilege & Capability Drop:** `prctl(PR_SET_NO_NEW_PRIVS, 1)`, drop all bounding/inheritable Linux capabilities (`CAP_*`), `PR_SET_DUMPABLE = 0`.
3. **Filesystem Lockdown:** **Landlock LSM** (`LANDLOCK_ACCESS_FS_*` read-only solely to system font dirs or zero paths if fonts passed over IPC fd) + `chroot`/minimal bind mount.
4. **Syscall Filter:** **`seccomp-bpf`** tight allowlist (`read`, `write`, `brk`, `mmap`, `munmap`, `mprotect`, `futex`, `clock_gettime`, `exit_group`, `sigreturn`) — blocking `socket`, `connect`, `openat` (post-startup), `execve`, `fork`/`clone`, `ptrace`, `io_uring`.
5. **Resource Caps:** `RLIMIT_AS`, `RLIMIT_NOFILE`, `RLIMIT_NPROC=0`, `RLIMIT_FSIZE=0`. Note: M2-R6 `sandbox_poc.rs` includes a `#[cfg(target_os = "linux")]` `PR_SET_NO_NEW_PRIVS` + `RLIMIT_*` `pre_exec` stub; full namespace + `seccomp-bpf` + Landlock implementation is scoped for M3.

---

## 5. Network, Filesystem, and Credential Isolation

- **Network:** Only the Broker owns TLS (`rustls`), DNS, proxy settings, and TCP connections. In full M3, Windows AppContainer (no network capability) and Linux `CLONE_NEWNET` + `seccomp` guarantee a compromised Renderer **cannot** probe LAN/loopback metadata services (`127.0.0.1`, `169.254.169.254`) or exfiltrate memory directly.
- **Filesystem:** `scope.rs` today is cooperative in-process application logic ("a check the engine makes after the open, not confinement the kernel enforces"). With OS confinement, Renderer cannot `CreateFileW` / `openat` user files (`Medium` IL -> denied by Low IL `NO_WRITE_UP` and ACLs/AppContainer/Landlock); Broker opens vetted `file://` assets and streams immutable bytes.
- **Credentials & Cookies:** `CookieJarRef`, `HstsCacheRef`, `SessionNetwork`, and OS password/credential managers stay strictly inside the Broker. Cross-origin isolation (site-per-process / Origin-keyed Renderer instances) prevents a compromised Renderer for `evil.example` from reading memory of `bank.example`.

---

## 6. Renderer Crash Recovery & Denial-of-Service Resilience

- Each tab binds to a Broker-side `ConfinedRendererHandle`.
- **Failure Detection:** Unexpected EOF / broken IPC pipe, non-zero exit code, `STATUS_ACCESS_VIOLATION` / `SIGABRT`, Job memory/process limit termination, or IPC watchdog timeout marks that tab `Crashed` without panicking or tearing down the Broker event loop or sibling tabs.
- **Recovery Path (proven in PoC Test 6):** Broker closes the dead Job object (ensuring zero orphan processes via `KILL_ON_JOB_CLOSE`), resets tab DOM/script state to a synthetic crash interstitial (or clean reload target), spawns a fresh confined Renderer worker, and continues serving HTML render requests seamlessly.

---

## 7. Malicious Renderer Attack Surface & Explicit Non-Claims

Even after confining the Renderer OS process, several attack surfaces remain unless explicitly engineered in M3+:
1. **Unrestricted Medium-IL Read Access in PoC:** Restricted Token + Low IL enforces `NO_WRITE_UP` on Medium-IL objects, NOT universal read confidentiality (`Low` IL still reads ACLs permitting `Everyone`/`Users`). AppContainer + Capability SID removal is required to block arbitrary reads of user files.
2. **Win32k & Direct Kernel Surface:** Low IL processes can still reach `win32k.sys` / font-parsing kernel surfaces unless `PROCESS_CREATION_MITIGATION_POLICY_WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON` is applied.
3. **Outbound Network & Loopback in PoC:** Without AppContainer or `CLONE_NEWNET`+`seccomp`, Low IL alone does **not** block raw `Winsock` TCP connections; firewall/AppContainer enforcement is required in M3.
4. **Broker IPC Deserialization & Pixel Bombing:** Malicious Renderer can send oversized width/height/frame claims over IPC; Broker must treat IPC parsers as security boundaries (`u32::checked_mul`, hard caps, strict state machines).
5. **Explicit Non-Claims:** Neither this feasibility analysis nor the `exp/m2-r6-renderer-sandbox-poc` prototype authorizes browsing arbitrary untrusted public websites today.
