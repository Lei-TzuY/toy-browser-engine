//! Confined Renderer worker executable (`renderer_worker`).
//!
//! Deliberately excludes `minifb` and all static Win32 GUI DLL imports
//! (`user32.dll`, `gdi32.dll`, `imm32.dll`) so OS AppContainer + `win32k`
//! syscall lockdown + `JOB_OBJECT_UILIMIT_ALL` can initialize cleanly.

fn main() {
    if let Err(err) = browser_engine::renderer_worker::run_production_renderer_worker() {
        eprintln!("renderer_worker exited with error: {err}");
        std::process::exit(1);
    }
}
