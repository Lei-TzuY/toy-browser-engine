# M3 Secure Multi-Process Renderer Architecture & Threat Model

> **Governance & Safety Scope:** This document describes the M3 multi-process Browser (Broker) / confined Renderer architecture implemented on branch `m3/secure-renderer` (tracked in [Issue #293](https://github.com/Lei-TzuY/toy-browser-engine/issues/293)).
>
> - **M2 `main` Positioning:** Trusted-Content Research Preview (`v0.1.0` untouched at `a065c9d3`).
> - **Explicit Active HOLDs:** Even with the M3 OS confinement implemented here, **Untrusted-Web HOLD** and **Production HOLD** remain in force until full JavaScript DOM/script execution inside every tab (`Browser::open` / `--window`) is moved out of the Broker process cleanly and end-to-end site isolation + fuzzing + UI/IME (`U24` [#292](https://github.com/Lei-TzuY/toy-browser-engine/issues/292)) pass release gates.

---

## 1. Multi-Process Architecture Overview

Process separation alone is **not** a sandbox. M3 establishes both a **process/privilege boundary** between the trusted **Browser (Broker)** and untrusted **Renderer Worker(s)**, and **kernel-enforced OS confinement** around every Renderer process.

```mermaid
flowchart TB
    subgraph Broker["Trusted Browser (Broker) Process — Normal User Privilege"]
        UI["Window & Event Loop (src/main.rs, src/tabs.rs, src/platform.rs, minifb)"]
        Clip["OS Clipboard Gateway (src/clipboard.rs CF_UNICODETEXT)"]
        AsyncNav["Non-Blocking Top-Level Navigation (src/async_nav.rs + NavigationNetwork)"]
        NetCreds["TLS/HTTP Loader, CookieJar, HSTS, local_root (src/net/, cookie*, hsts*)"]
        Pool["TabRendererPool & Lifecycle Recovery (src/broker.rs)"]
        Med["BrokerResourceMediator: CORS/CORP/SRI/Header Sanitizer (src/broker.rs)"]
        UI --> AsyncNav
        AsyncNav --> NetCreds
        UI --> Clip
        UI --> Pool
        NetCreds --> Med
    end

    subgraph Tab1["Tab 1 Renderer Worker (src/bin/renderer_worker)"]
        W1["renderer_worker (parse_html -> style -> layout -> paint)"]
        C1["OS Sandbox: Windows AppContainer+Win32k+Job | Linux NNP+seccomp-bpf+RLIMIT"]
        W1 --- C1
    end

    subgraph Tab2["Tab 2 Renderer Worker (src/bin/renderer_worker)"]
        W2["renderer_worker (Isolated Heap & Address Space)"]
        C2["OS Sandbox: Distinct AppContainer SID / Isolated Child Process"]
        W2 --- C2
    end

    Pool <-->|"TBIP v1 Framed Pipe + TimedFrameReader (<= 4 MiB ctrl / 16 MiB px)"| W1
    Pool <-->|"TBIP v1 Framed Pipe + TimedFrameReader (<= 4 MiB ctrl / 16 MiB px)"| W2
    Med <-->|"Mediated RequestSubresource / SubresourceResponse"| W1
    Med <-->|"Mediated RequestSubresource / SubresourceResponse"| W2
```

---

## 2. Subresource Mediation & Crash Recovery Sequence

```mermaid
sequenceDiagram
    participant UI as "Broker UI Thread"
    participant Pool as "TabRendererPool + BrokerResourceMediator"
    participant R1 as "Tab 1 Confined Renderer"
    participant R2 as "Tab 2 Confined Renderer"

    UI->>Pool: "render_tab(tab_id=1, TabSecurityContext, html, css, 800x600)"
    Pool->>R1: "RenderDocument (TBIP v1 frame)"
    R1-->>Pool: "RequestSubresource(tab_id=1, forged Cookie/Origin)"
    Pool->>Pool: "Verify tab_id==1, strip forbidden headers, check local_root/CORS/CORP/SRI"
    alt "Policy Denied / Cross-Tab Spoof / Traversal"
        Pool-->>R1: "SubresourceDenied(reason)"
    else "Authorized by Broker"
        Pool-->>R1: "SubresourceResponse(status, mime, bytes; Set-Cookie stripped)"
    end
    alt "Normal Render"
        R1-->>Pool: "RenderResult(width, height, sha256, rgba_pixels)"
        Pool->>UI: "Composited Pixel Framebuffer"
    else "Worker Crash or CPU Timeout"
        R1--xPool: "BrokenPipe / TimedOut"
        Pool->>R1: "TerminateJobObject / SIGKILL (Tab 1 marked Crashed)"
        Note over R2: "Sibling Tab 2 keeps original PID and renders undisturbed"
        Pool->>R1: "recover_tab(1): Respawn fresh confined worker + Ping/Pong"
    end
```

---

## 3. Trust Boundaries & Component Separation

| Trust Domain | Trusted **Broker** (`browser_engine`) | Confined **Renderer** (`renderer_worker`) |
|---|---|---|
| **Windowing, Input, Clipboard** | Owns OS HWND, keyboard/pointer events, `SystemClipboard` (`CF_UNICODETEXT`), and user gestures | Zero window handles; **zero** static `user32.dll`, `gdi32.dll`, `imm32.dll`, or `win32u.dll` PE imports |
| **Credentials & Origin Policy** | Owns `CookieJarRef`, `HstsCacheRef`, `DocumentPolicyContainer`, `IntegrityPolicyContainer`, `TabSecurityContext` | Never reads or writes cookies/HSTS directly; `Set-Cookie` is stripped before responses reach IPC |
| **Network & Filesystem I/O** | Executes TCP/TLS (`rustls`), HTTP/1.1 redirects, and `local_root` scoped `FileLoader::load_within` | Zero ambient socket creation, zero arbitrary disk R/W outside read-only font preload (`preload_primary_font`) |
| **Parsing, Style, Layout, Paint** | Composites validated RGBA pixels and draws toolbar/tab strip chrome | Executes `html::parse_html`, `css::parse_css`, `style_tree`, `layout_tree`, `paint` over bounded IPC |

---

## 4. Strict Framed IPC Schema & Hardening (`src/ipc.rs`)

Every pipe frame uses the binary `TBIP` v1 envelope:

`[MAGIC = "TBIP" (4B)] [VERSION = 1 (u16 LE)] [MSG_TYPE (u16 LE)] [PAYLOAD_LEN (u32 LE)] [PAYLOAD]`

Security invariants enforced prior to and during decoding:
1. **Pre-Allocation Caps:** Control frames are capped at `MAX_IPC_CONTROL_FRAME_BYTES = 4 MiB`; `MSG_RENDER_RESULT` pixel payloads are capped at `MAX_IPC_FRAMEBUFFER_BYTES = 16 MiB` (`2048 x 2048 x 4` checked via `checked_rgba_len` with `u32::checked_mul`). Oversized length headers (e.g., `0xFFFF_FFFF`) are rejected **before** allocation.
2. **Strict Direction & Opcode Allowlist:** Broker rejects unknown opcodes, reserved privileged opcodes (`>= 0xFF00`), and Broker-to-Renderer opcodes (`0x0001..=0x0005`) sent in reverse with `IpcError::UnauthorizedMessage`.
3. **Fail-Closed Stream & Timeout:** `TimedFrameReader` runs a dedicated pipe reader thread backing `recv_timeout(timeout)`, preventing a stalled or CPU-looping worker from deadlocking the Broker, and terminates the reader stream fail-closed on the first corrupted frame.
4. **Canonical Field Bounds:** String fields enforce `MAX_IPC_URL_BYTES` (4 KiB), `MAX_IPC_HTML_BYTES` (2 MiB), `MAX_IPC_SUBRESOURCE_BYTES` (2 MiB), `MAX_IPC_HEADER_COUNT` (32), strict UTF-8 decoding, and zero trailing unread bytes (`ensure_exhausted`).

---

## 5. OS-Level Confinement Mechanisms

### Windows (`src/sandbox/windows.rs`)

| Layer | Win32 Mechanism | Security Effect |
|---|---|---|
| **Capabilityless AppContainer** | `CreateAppContainerProfile("tbe.m3.<pid>.<tab>.<seq>")` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` (`CapabilityCount = 0`) | Unique per-tab AppContainer package SID (`S-1-15-2-...`), Low integrity RID (`0x1000`), zero internet/private-network/document capabilities; blocks arbitrary filesystem R/W, cross-renderer ACLs, `OpenProcess`, and outbound/loopback TCP |
| **Win32k & Exploit Mitigations** | `PROC_THREAD_ATTRIBUTE_MITIGATION_POLICY` (`DEP`, `SEHOP`, `WIN32K_SYSTEM_CALL_DISABLE_ALWAYS_ON`, `EXTENSION_POINT_DISABLE`, `PROHIBIT_DYNAMIC_CODE`, `IMAGE_LOAD_PREFER_SYSTEM32`) | Disables kernel `win32k.sys` syscall surface (blocking `user32.dll` init with `ERROR_DLL_INIT_FAILED = 1114`), blocks JIT/dynamic code pages, blocks DLL injection extension points |
| **Child Process Prevention** | `PROC_THREAD_ATTRIBUTE_CHILD_PROCESS_POLICY` (`PROCESS_CREATION_CHILD_PROCESS_RESTRICTED = 1`) + `DETACHED_PROCESS` | Blocks child process creation at `CreateProcess` kernel boundary (`ERROR_CHILD_PROCESS_BLOCKED = 367`). Uses `DETACHED_PROCESS` (`0x8`) rather than `CREATE_NO_WINDOW` (`0x0800_0000`) because `CREATE_NO_WINDOW` invokes console host spawning during DLL initialization and is blocked (`0xC0000142`) by `CHILD_PROCESS_RESTRICTED` |
| **Handle Hygiene** | `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (`[stdin_read, stdout_write]`) | Prevents leaking any ambient Broker handles into the Renderer |
| **Job Object Containment** | `KILL_ON_JOB_CLOSE`, `ACTIVE_PROCESS = 1`, `PROCESS_MEMORY` cap, `JOB_TIME` CPU cap, `JOB_OBJECT_UILIMIT_ALL` | Reaps orphan workers on Broker crash/exit, enforces RAM & CPU caps, blocks USER handles & clipboard access (`ReadClipboard`/`WriteClipboard`) |
| **Token Privilege Hygiene** | AppContainer token checked via `GetTokenInformation(TokenPrivileges)` | Holds at most `SeChangeNotifyPrivilege` (LUID 23, required for traverse checking into `%TEMP%\agent_disposable\`); any unexpected privilege marks `confined = false`. Restricted-Token (`0` privs) + Low IL (`0x1000`) fallback is retained strictly as an explicit `limitations`-logged fallback |

### Linux (`src/sandbox/linux.rs`)

| Layer | Kernel Mechanism | Security Effect |
|---|---|---|
| **Process & FD Hygiene (`pre_exec`)** | Close fds `>= 3`, `prctl(PR_SET_DUMPABLE, 0)`, `prctl(PR_SET_NO_NEW_PRIVS, 1)` | Closes leaked descriptors, prevents `ptrace` / `/proc/pid/mem` attachment, bars privilege escalation across `execve` |
| **Namespaces (`pre_exec`)** | `unshare(CLONE_NEWUSER \| CLONE_NEWNET \| CLONE_NEWIPC \| CLONE_NEWNS)` with uid/gid mapping | Isolates network/IPC/mount namespaces where permitted by host kernel; honestly records fallback in `ConfinementReport.limitations` when blocked by Ubuntu/AppArmor unprivileged userns restrictions |
| **Resource Limits (`pre_exec` + startup)** | `RLIMIT_CORE = 0`, `RLIMIT_NOFILE = 32`, `RLIMIT_AS`, `RLIMIT_CPU`, `RLIMIT_FSIZE = 0` | Prevents coredumps, fd exhaustion, unbounded RAM/VM allocation, CPU spin, and file writes |
| **Strict `seccomp-bpf` Allowlist** | `prctl(PR_SET_SECCOMP, SECCOMP_MODE_FILTER)` (`x86_64` / `aarch64`) after font preload | Permits only minimal compute, heap (`mmap`/`brk`), futex, and stdio pipe syscalls plus read-only `prctl(PR_GET_SECCOMP \| PR_GET_NO_NEW_PRIVS)` validated via `seccomp_data.args[0]`. Blocks (`-EPERM`) `open`/`openat`/`openat2`/`newfstatat`/`statx`/`socket`/`connect`/`execve`/`fork`/`vfork`/`clone`/`ptrace`/`process_vm_readv`/`io_uring_setup` |

---

## 6. Confused-Deputy Prevention & Non-Blocking Async Navigation

- **Broker Resource Mediation (`src/broker.rs`):** `BrokerResourceMediator` binds every IPC stream to its Broker-owned `expected_tab_id` and `TabSecurityContext` (`committed_url`, `committed_origin`, `local_root`). Forged headers (`Cookie`, `Authorization`, `Origin`, `Referer`, `Sec-*`, `Proxy-*`) sent by a compromised Renderer are stripped, cross-tab `tab_id` mismatches are rejected, `file://` access from `http:`/`https:` origins or outside `local_root` is denied via `Requester` + `load_within`, and CORS (`validate_subresource_cors_response`), CORP/COEP (`check_no_cors_response`), and SRI (`enforce_subresource_integrity`) are validated in the Broker.
- **Non-Blocking Top-Level Navigation (`src/async_nav.rs`):** `Browser::begin_async_navigate`, `Browser::begin_async_reload`, and `Browser::poll_async_navigate` move blocking `ResourceLoader::fetch_once` hops off the 60 Hz `--window` loop in `src/tabs.rs` & `src/main.rs`. Redirect planning (`RedirectPlanner`), HSTS upgrades, `Set-Cookie` absorption, and SameSite classification stay on the Broker thread between hops, while `drop` cleanly cancels superseded slow navigations without touching active history or U22/U23 error recovery.

---

## 7. Residual Risks & Explicit Non-Claims

1. **Trusted Content Boundary Remains Until Full DOM/JS Migration:** While `renderer_worker` (`--sandboxed-renderer`) runs confined out-of-process HTML/CSS/layout/paint rendering and `TabRendererPool` + `BrokerResourceMediator` enforce full OS and Broker boundaries in tests and CLI/window sandboxed mode, default `--window` session scripts/DOM mutations (`Tab::browser`) still run in-process for interactive event compatibility (forms/JS event listeners/selection). Full out-of-process DOM + JS execution inside the confined Renderer is M3+ continuation work.
2. **Site-Per-Process vs Tab-Per-Process:** M3 spawns one isolated AppContainer/sandboxed process per `tab_id` (`TabRendererPool`). Full same-tab cross-origin iframe process splitting is out of scope for M3.
3. **Host Kernel Namespace Policies:** Unprivileged Linux user/net namespaces may be disabled by host AppArmor (`apparmor_restrict_unprivileged_userns=1`), in which case `seccomp-bpf` + `NO_NEW_PRIVS` + `RLIMIT_*` still block sockets/files while telemetry honestly logs the limitation.
4. **No Untrusted Web / Production Release Authorization:** Neither M2 (`main`) nor M3 (`m3/secure-renderer`) lifts **Untrusted-Web HOLD** or **Production HOLD**.
