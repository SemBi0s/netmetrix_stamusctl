//! `netmap`: the Network Map Viewer server. `netmap --healthcheck` probes a
//! running server (for the image's `HEALTHCHECK`, no shell needed).

use std::process::ExitCode;

use netmap_server::config::Config;
use netmap_server::server;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    server::tune_allocator();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => {}
        [a] if a == "--healthcheck" => return ExitCode::from(server::healthcheck_main() as u8),
        _ => {
            eprintln!("usage: netmap [--healthcheck]");
            return ExitCode::from(2);
        }
    }
    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("netmap: configuration error: {e:#}");
            return ExitCode::FAILURE;
        }
    };
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if cfg.log_json {
        tracing_subscriber::fmt()
            .json()
            .with_env_filter(filter)
            .init();
    } else {
        tracing_subscriber::fmt().with_env_filter(filter).init();
    }
    let rt = match tokio::runtime::Runtime::new() {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("netmap: cannot start the runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    let res = rt.block_on(server::run(cfg));
    // Never wait on a stuck blocking task past the shutdown deadline.
    rt.shutdown_timeout(std::time::Duration::from_secs(1));
    match res {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("netmap failed: {e:#}");
            ExitCode::FAILURE
        }
    }
}
