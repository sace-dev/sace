use sace_server::cli;
use std::process::ExitCode;

fn main() -> ExitCode {
    // Cargo runs this executable as `RUSTC_WRAPPER` for the in-process Rust adapter's flag
    // capture: answer that before any argument parsing.
    if let Some(code) = sace_adapter_rs::rustc_wrapper_entry() {
        std::process::exit(code);
    }
    let args: Vec<_> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|arg| arg == "server") {
        return sace_server::server_cli::run_server_cli();
    }
    cli::entry(&args)
}
