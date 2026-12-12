# Toy Browser Engine — v0.1.0 Research Preview

An independent Rust browser engine and reproducible research platform. It loads
controlled HTML/CSS/JavaScript, runs an inspectable interpreter and event loop,
lays out a document, paints pixels, and offers an experimental multi-tab window.

**Use trusted demos and controlled fixtures. This is not a production browser or
an endorsement for browsing arbitrary websites.** The default `main` / `--window` path is not protected by a verified renderer/OS
sandbox. A separate M3 draft adds an experimental headless confined-renderer path,
but it is not the default Browser path and does not authorize arbitrary websites.
Passing Rust tests does not certify security or compatibility with Chrome, Edge,
Brave, Firefox, or real-world web apps.

The long-term ambition is a credible independent browser. The current milestone
is a useful open-source engine, technical demonstration and research platform;
commercial-browser claims require future compatibility, security and performance
evidence. See [release readiness](docs/release-readiness.md) and
[release notes](docs/release-notes-0.1.0.md).

## Build and run

Use a clean checkout and the committed lockfile. Linux x86-64 and native Windows
x86-64 are the Research Preview targets. WSL runs the Linux target; it does not
constitute Windows-native testing. macOS and live Wayland GUI behavior are not
release-verified. See [platform dependencies and installation](docs/build-and-run.md).

```sh
cargo build --locked
cargo test --locked
cargo build --release --locked
cargo run --locked --release -- --quiet --screenshot demo.ppm
cargo run --locked --release -- --window --quiet
```

The first screenshot/window uses the built-in demo and needs no public network.
On Windows the release executable is `target/release/browser_engine.exe`;
on Linux it is `target/release/browser_engine`. Run from a writable directory.
The binaries are unsigned; no installer or auto-update service is provided.
Do not disable host security controls to run them.

## Verified surfaces and evidence

These are bounded implementations, not declarations of complete standards support.

| Surface | Evidence / scope |
| --- | --- |
| HTML/CSS/layout/paint | Parser, cascade, block/inline/flex/grid/table and image tests; [fixture site](examples/site/) and PPM output. Modern site compatibility is unmeasured. |
| JavaScript/DOM/event loop | In-process interpreter, live DOM, events, timers, promises and microtask checkpoints; deterministic tests in [tests/](tests/). No full ECMAScript/DOM certification or JIT. |
| Browser session/network | Verified TLS, mixed-content checks, cookies, HSTS, referrer policy and browser-owned redirect/CORS handling have loopback and Browser-level tests. See [HTTPS](tests/https.rs), [session network](tests/session_network.rs), [mixed content](tests/mixed_content.rs). |
| Fetch | Request/response guards, forbidden script headers, simple CORS and preflight, redirect modes, body cloning and integrity checks have targeted tests. [Real sockets](tests/network.rs), [request guards](tests/fetch_request_headers_guard.rs), [method overrides](tests/fetch_method_override_header_guard.rs), [redirect security](tests/http_redirect_security.rs). |
| Forms | GET and URL-encoded POST, collapsed single `<select>` state/events, validation and submitter overrides have Browser tests. [POST](tests/form_post.rs), [validation](tests/form_validation.rs), [submitter](tests/form_submitter_browser.rs). Popup menus and full native form controls remain incomplete. |
| Tabs, keyboard & usability | Per-tab document/history/scroll/address/session state, Win32 `CF_UNICODETEXT` clipboard, password masking, multi-script fallback font chain, and E1–E4 input correctness. [X11 window suite](tests/gui/tabs_window.py), [shortcut routing](tests/gui/shortcut_routing.py), [Windows native usability](tests/gui/usability/windows_usability.py), [Windows clipboard CI](tests/gui/usability/windows_clipboard_ci.py). |
| Experimental policy components | HTTP cache/revalidation, Fetch Metadata, Integrity-Policy/Reporting and COEP/CORP contain tested components. API presence alone does not establish complete default-Browser wiring. Full browser caching and site isolation are not release guarantees. |

### M2 Trusted-Content Research Preview Status (Option A Closure)

- **Merged Integration State (`0f6968c3e572c1de91fd13deac8c8b7f7ab3888c`):** PR #290 (`e6d85ee`) and PR #291 (`0f6968c`) are merged into `main` (immutable `v0.1.0` release tag `a065c9d3f37ac573e937b4606a4ee3007016b0b2` remains untouched). On CI run [`47612301630`](https://github.com/Lei-TzuY/toy-browser-engine/actions/runs/47612301630) (4/4 jobs `success`), clean locked suites passed: **1,933 Rust tests on Ubuntu**, **1,929 Rust tests on native Windows**, **52/52 X11 tabs**, **62/62 X11 shortcut routing comparisons**, **24/24 hosted Windows native GUI scenarios**, and **Windows `CF_UNICODETEXT` Copy/Cut/Paste** (`24 PASS / 1 PARTIAL U11 / 1 BLOCKED U24` on minimal X11).
- **Explicit Active HOLDs & Positioning:**
  - Positioned strictly as a **Trusted-Content Research Preview** (local fixtures / trusted demos only).
  - **Untrusted-Web HOLD (`HOLD`):** Do **NOT** browse arbitrary untrusted public websites. `main` runs single-process without an OS-enforced renderer sandbox (`scope.rs` is cooperative in-process checks only). OS-confined multi-process renderer architecture is tracked in [Issue #293](https://github.com/Lei-TzuY/toy-browser-engine/issues/293).
  - **Production HOLD (`HOLD`):** Not certified for production use, persistence, or real-world web compatibility.
  - **U24 Real Microsoft Bopomofo IME (`BLOCKED / NOT_TESTED`):** Live OS Chinese (`zh-TW`) IME composition has **NOT** passed real acceptance on an interactive Windows 11 desktop or hosted Server 2025 CI (which lacked `zh-TW` FoD and dictionaries) and is tracked independently in [Issue #292](https://github.com/Lei-TzuY/toy-browser-engine/issues/292).

*(Historical v0.1.0 baseline `181f4a10287701e3615c4406f7acd24c0efe5ed4` passed 1,893 tests on Linux and 1,888 on native Windows; counts are tied to exact commit SHAs, not permanent promises.)*

`cargo fmt --check` and Clippy have inherited formatting/warning debt. Do not
interpret an old zero-warning/731-test claim as current evidence. The M1 work
compares diagnostics against exact main rather than reformatting unrelated code.

## Window controls

The tab strip sits above a toolbar with Back, Forward, Reload and an address
editor. Type explicit `http://`, `https://`, or `file://` URLs, or a local path.
A bare hostname is currently treated as a local path.

| Input | Action |
| --- | --- |
| Ctrl+T / + | New tab at the start page; address selected |
| Ctrl+Tab / Ctrl+Shift+Tab | Next / previous tab |
| Ctrl+1…8 / Ctrl+9 | Tab by position / last tab |
| Ctrl+W / tab × / middle click | Close tab; closing the last tab closes the window |
| Ctrl+L / address click | Edit address; Enter navigates, Escape cancels |
| Alt+Left / Alt+Right / Alt+R | Back / Forward / Reload |
| Tab / Shift+Tab | Move document focus |
| Typing, arrows, Home/End, Backspace/Delete | Basic editing, with platform limitations below |
| Escape outside editing | Close the window |

Only the active tab receives input and is painted. Tabs keep independent cookies,
HSTS and localStorage state rather than a shared persistent browser profile.
Tabs cannot be dragged, reopened or created below the strip's minimum width;
Ctrl+W remains available when a close icon cannot fit.

Native callbacks carry physical source codes for shortcut ownership, including
unknown text sources. The pinned minifb patch is documented in
[vendor/minifb/PATCH.md](vendor/minifb/PATCH.md). Layout, IME and clipboard behavior
still require platform-specific validation; the patch is not a general IME fix.

## Architecture

ResourceLoader supplies bytes to HTML/CSS/script/image loading. The default
Browser::open / --window path still builds and executes its Document in the
Broker process. The explicit M3 --sandboxed-renderer path supports both
headless rendering and an experimental interactive --sandboxed-renderer --window
mode: the Broker fetches top-level bytes, while an OS-confined Renderer worker
owns HTML parsing, DOM, inline/external scripts, linked stylesheets, img src
loading, layout, paint and page input. The Broker mediates static subresources,
top-level navigation, form submission and clipboard operations. The interactive
path also routes keyboard/scroll input and primary-mouse pointer events through
versioned Renderer IPC. This remains an experimental opt-in path, not process-wide
site isolation or a safe arbitrary-web boundary.

The default in-process browser turn routes input, settles network completions,
starts queued requests, runs timers and animation frames, and drains microtasks
at checkpoints. The confined Worker does not yet have a complete timer/rAF and
dynamic Fetch/XHR completion event loop. Tests use a manual clock or loopback
synchronization. GUI tests deliberately wait for OS frames/events; the historical
claim that no tests sleep is no longer accurate.
## CLI

```text
browser_engine [options] [<url-or-file> [<out.ppm>]]
  --window        tabs and toolbar
  --size WxH      viewport dimensions (default 800x600)
  --viewport WxH  alias for --size
  --screenshot P  write a PPM image
  --quiet         omit tree dumps
  --stats         performance/node diagnostics
  --json-stats    structured metrics
  --inspect       DOM and computed style details
  --dump-html     serialize DOM
  --dump-css      active stylesheets
  --benchmark     pipeline stress/timing experiment
  --sandboxed-renderer
                  experimental confined Renderer (optionally with --window)
  --help          full command help
```

Built-in demo pages also cover forms, timers, promises and Fetch. Headless driver
examples are available in [examples/](examples/). Benchmarks are experiments,
not comparisons against commercial browsers.

## Known limitations and security assumptions

- The default application path remains in-process (main Trusted-Content
  Research Preview). The explicit M3 --sandboxed-renderer --window path uses
  an OS-confined Renderer and Broker-mediated page input, forms, clipboard and
  primary-mouse events, but remains experimental and opt-in. Dynamic Fetch/XHR,
  cookie/localStorage bridges, Worker timers/rAF, full document selection,
  contenteditable, pointer capture, touch/pen and cross-origin iframe Site
  Isolation remain incomplete. No complete site isolation or safe arbitrary-
  content boundary is provided (Untrusted-Web HOLD and Production HOLD remain
  active; OS sandbox work is tracked in Issue #293). Local navigation can access
  files available to the process; script file-containment tests do not replace
  OS isolation.
- JavaScript, CSS, DOM and URL handling are incomplete. Modules, async/await,
  WebSocket/XMLHttpRequest, service workers and many modern Web APIs are not
  compatibility targets. Existing APIs may implement only a subset of a standard.
- While Windows `CF_UNICODETEXT` Copy/Cut/Paste and address/input selection have
  synthetic fixture tests, real OS IME composition, undo and bidirectional
  editing remain incomplete. U24 Microsoft Bopomofo (`zh-TW`) IME is
  `BLOCKED / NOT_TESTED` (tracked in Issue #292); no working
  Chinese/Japanese/Korean IME workflow is promised.
- Live Wayland GUI, macOS GUI, accessibility, high-DPI/multi-monitor behavior and
  broad keyboard-layout compatibility are not release-verified. X11 GUI and
  Windows synthetic keyboard fixtures are narrower evidence than real-user coverage.
- HTTP/1.1 and verified TLS 1.2/1.3 are implemented; HTTP/2, HTTP/3 and a complete
  production network stack are not. No insecure TLS fallback is offered.
- Mixed-content, cookie, HSTS, CORS, referrer, redirect and integrity tests cover
  specific boundaries. They are not a complete browser threat model or security audit.
- No verified complete browser HTTP cache, persistent profile, password manager,
  extension platform, signing or automatic updates. Storage/session isolation is
  experimental and not a privacy guarantee.
- No streaming/incremental rendering, full Web Streams/body types, or complete
  modern form controls. Synchronous loads and long callbacks can delay a frame.
- Memory/lifecycle management is not a production garbage collector; resource
  budgets and cycle/lifetime behavior remain research topics.

## Development and release evidence

```sh
cargo test --locked
cargo clippy --locked --all-targets
cargo fmt --check
```

The CI labels separate Ubuntu tests, Windows-native tests and actual X11 GUI
smoke. Windows CI compilation/CLI smoke is not Windows GUI evidence. For native
GUI reproduction and package verification, follow [build-and-run](docs/build-and-run.md).

The [PR inventory](docs/pr-inventory.json) records exact historical heads, ancestry,
merge checks, dependencies and confidence. An open PR is not a missing feature.
[STABILIZATION.md](STABILIZATION.md) records completed integrations and M1 policy.

MIT-licensed project code. Downloadable packages include the root license,
locked dependency license texts/notices and Rust toolchain copyright notices.
No fonts from the host operating system are redistributed.
