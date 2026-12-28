//! Command gqlgate runs the GraphQL gateway defined by a YAML config.
//!
//! ```text
//! gqlgate -config gqlgate.yaml
//! ```
//!
//! For development (until your own signup/token service exists) it can also
//! mint test tokens with the configured HS* secret.
//!
//! With role_claim mode the argument is the role (and claims carry the id):
//!
//! ```text
//! gqlgate -config gqlgate.yaml -print-token author -claims '{"sub": 1}' -ttl 24h
//! ```
//!
//! With jwt.role_lookup configured the argument is the USER ID; the role
//! comes from the identity table at request time:
//!
//! ```text
//! gqlgate -config gqlgate.yaml -print-token 1
//! ```

#![forbid(unsafe_code)]

mod flags;
mod health;
mod token;

use std::process::ExitCode;

use gqlgate::Registry;
use gqlgate::config::Config;

use flags::{Flags, Parsed};

#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> ExitCode {
    let flags = match flags::parse(std::env::args().skip(1)) {
        Parsed::Run(flags) => flags,
        Parsed::Help => {
            eprint!("{}", flags::USAGE);
            return ExitCode::SUCCESS;
        }
        Parsed::Invalid(problem) => {
            eprint!("{problem}\n{}", flags::USAGE);
            return ExitCode::from(2);
        }
    };
    match dispatch(flags).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("gqlgate: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn dispatch(flags: Flags) -> Result<(), String> {
    if flags.healthcheck {
        return health::check(&health::target(Config::load(&flags.config).ok().as_ref())).await;
    }
    if !flags.print_token.is_empty() {
        let cfg = Config::load(&flags.config).map_err(|e| e.to_string())?;
        println!("{}", token::mint(&cfg, &flags.print_token, &flags.claims, flags.ttl)?);
        return Ok(());
    }

    // Compiled-in custom hooks: every file in hooks/src/.
    let mut registry = Registry::default();
    gqlgate_hooks::register(&mut registry);
    // Retries startup while the database/schema come up (see
    // database.startup_wait_seconds / GQLGATE_WAIT_DB).
    let stop = stop_signal().map_err(|e| format!("installing signal handlers: {e}"))?;
    gqlgate::run(&flags.config, registry, stop).await.map_err(|e| e.to_string())
}

/// Completes on ctrl-c or SIGTERM. The handlers are installed right away, so
/// that no signal is missed (process 1 of a container ignores SIGTERM without
/// one).
#[cfg(unix)]
fn stop_signal() -> std::io::Result<impl Future<Output = ()> + Send> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = terminate.recv() => {}
        }
    })
}

#[cfg(windows)]
fn stop_signal() -> std::io::Result<impl Future<Output = ()> + Send> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let mut close = tokio::signal::windows::ctrl_close()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => {}
            _ = close.recv() => {}
        }
    })
}
