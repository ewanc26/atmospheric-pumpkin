//! Loopback HTTP bridge for the atmospheric worker (Pumpkin port stage 1A).
//!
//! Runs the unchanged worker in-process and serves its Command/Event JSON on
//! a localhost-only HTTP listener (see the crate docs for the routes). The
//! stdio `atmospheric-worker` binary is untouched and remains the Horizon
//! attach path.
//!
//! Usage: `atmospheric-bridge --data-dir <path> [--listen <ip:port>] [--no-browser]`
//!
//! - `--data-dir <path>` — the worker's storage folder (or
//!   `ATMOSPHERIC_DATA_DIR`);
//! - `--listen <ip:port>` — a loopback address (or `ATMOSPHERIC_BRIDGE_ADDR`;
//!   default `127.0.0.1:8788`; port 0 picks a free port);
//! - `--no-browser` — never open the system browser for OAuth logins;
//! - `ATMOSPHERIC_PLC_DIRECTORY`, `ATMOSPHERIC_HANDLE_SERVICE` — optional
//!   `https://` overrides for the PLC directory and handle service (local test
//!   deployments only; see `WorkerOptions::with_env`);
//! - `ATMOSPHERIC_EXTRA_CA_FILE` — optional PEM bundle of extra trust roots;
//! - `ATMOSPHERIC_BRIDGE_TOKEN` — **required**. Every `/command`, `/events` and
//!   `/state` request must carry `Authorization: Bearer <token>`. It is read
//!   from the environment only, never from the command line (which `ps` shows),
//!   and is never printed. The bridge exits before binding if it is unset or
//!   empty; there is no open mode.
//!
//! Once bound, one JSON line `{"listen":"<ip:port>"}` goes to stdout so a
//! supervisor can find a port-0 listener; all other diagnostics go to
//! stderr. `Shutdown` over HTTP, SIGINT or SIGTERM stops the worker and then
//! the listener.

use std::path::PathBuf;
use std::sync::Arc;

use atmospheric::worker::WorkerOptions;
use atmospheric_bridge::journal::buffer::DEFAULT_CAPACITY;
use atmospheric_bridge::listen::address::DEFAULT_LISTEN;
use atmospheric_bridge::{Bridge, Settings, allowed_hosts, loopback, router};

const USAGE: &str =
    "usage: atmospheric-bridge --data-dir <path> [--listen <ip:port>] [--no-browser]";

struct Args {
    data_dir: PathBuf,
    listen: String,
    no_browser: bool,
}

fn parse_args() -> Args {
    let mut data_dir: Option<PathBuf> = None;
    let mut listen: Option<String> = None;
    let mut no_browser = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--data-dir" => match args.next() {
                Some(value) => data_dir = Some(PathBuf::from(value)),
                None => exit_usage("--data-dir needs a path"),
            },
            "--listen" => match args.next() {
                Some(value) => listen = Some(value),
                None => exit_usage("--listen needs an ip:port"),
            },
            "--no-browser" => no_browser = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0);
            }
            other => exit_usage(&format!("unknown argument: {other}")),
        }
    }
    let data_dir = data_dir
        .or_else(|| std::env::var_os("ATMOSPHERIC_DATA_DIR").map(PathBuf::from))
        .unwrap_or_else(|| exit_usage("no data dir: pass --data-dir or set ATMOSPHERIC_DATA_DIR"));
    let listen = listen
        .or_else(|| std::env::var("ATMOSPHERIC_BRIDGE_ADDR").ok())
        .unwrap_or_else(|| DEFAULT_LISTEN.to_owned());
    Args {
        data_dir,
        listen,
        no_browser,
    }
}

fn exit_usage(message: &str) -> ! {
    eprintln!("atmospheric-bridge: {message}\n{USAGE}");
    std::process::exit(2);
}

/// The bearer secret is mandatory: loopback alone is not an access control.
fn required_token() -> Result<String, &'static str> {
    let token = std::env::var("ATMOSPHERIC_BRIDGE_TOKEN").map_err(|_| {
        "ATMOSPHERIC_BRIDGE_TOKEN is required; export a random secret before starting the bridge"
    })?;
    let token = token.trim().to_owned();
    if token.is_empty() {
        return Err(
            "ATMOSPHERIC_BRIDGE_TOKEN is empty; export a random secret before starting the bridge",
        );
    }
    Ok(token)
}

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("atmospheric-bridge: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let args = parse_args();
    let address = loopback(&args.listen)?;
    // Fail closed before binding: an unauthenticated loopback listener would
    // let any local process drive the operator's account.
    let token = required_token()?;

    // Read the environment overrides first, so a malformed one refuses to start
    // before the port is taken.
    let mut options = WorkerOptions::new(args.data_dir).with_env()?;
    if args.no_browser {
        options = options.no_browser();
    }

    // Bind before starting the worker, so a taken port fails fast.
    let listener = tokio::net::TcpListener::bind(address).await?;
    let bound = listener.local_addr()?;

    let bridge = Bridge::start(options, DEFAULT_CAPACITY)?;

    let app = router(
        Arc::clone(&bridge),
        Settings {
            allowed_hosts: allowed_hosts(bound.port()),
            token: token.clone(),
        },
    );

    println!("{}", serde_json::json!({ "listen": bound.to_string() }));
    eprintln!("atmospheric-bridge: listening on http://{bound} (bearer auth required)");

    // Signals ask the worker to stop; the listener then stops once the worker
    // has ended, whatever ended it.
    let signal_bridge = Arc::clone(&bridge);
    tokio::spawn(async move {
        shutdown_signal().await;
        signal_bridge.shutdown();
    });
    let stopped_bridge = Arc::clone(&bridge);
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            stopped_bridge.journal().wait_stopped().await;
        })
        .await?;

    bridge.join();
    eprintln!("atmospheric-bridge: worker stopped");
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
