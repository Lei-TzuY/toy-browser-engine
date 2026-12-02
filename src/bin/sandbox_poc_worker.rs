//! Out-of-process confined renderer worker binary for M2-R6 Mission D PoC.

fn main() {
    if let Err(err) = browser_engine::sandbox_poc::run_worker_stdio() {
        eprintln!("sandbox_poc_worker failed: {err}");
        std::process::exit(1);
    }
}
