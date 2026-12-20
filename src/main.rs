//! drey: one language server per workspace, shared by every client.

// Dead code is a bug report about the design, not something to silence. If a
// field or function has no caller, either wire it up or delete it.
#![deny(dead_code, unused_imports, unused_mut, unused_variables)]

mod config;
mod daemon;
mod framing;
mod install;
mod msg;
mod shim;
mod text;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "drey", version, about, long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Act as a language server on stdio, backed by the shared daemon.
    /// This is what you put in your editor or agent config.
    Serve {
        /// Logical server name from the config, e.g. `rust-analyzer`.
        server: String,
        /// Arguments forwarded to the real server. Clients invoking it with
        /// different flags get different processes.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run the daemon in the foreground. Normally autostarted by `serve`.
    Daemon,
    /// Show live backends, their clients and memory-relevant counts.
    Status {
        /// Emit JSON instead of a table.
        #[arg(long)]
        json: bool,
    },
    /// Release idle backends now instead of waiting for the sweep.
    Gc,
    /// Shut down every backend and the daemon.
    Stop,
    /// Put drey in front of every language server on this machine, for every
    /// LSP client at once: writes the user config file, a wrapper per
    /// server into `~/.drey/bin`, and prepends that directory to `PATH`.
    Install {
        /// Print what would change and touch nothing.
        #[arg(long)]
        dry_run: bool,
        /// Replace files in `~/.drey/bin` that drey did not write.
        #[arg(long)]
        force: bool,
    },
    /// Undo `install`: remove the wrappers and the `PATH` block. The config
    /// file is left in place.
    Uninstall {
        /// Print what would change and touch nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let is_shim = matches!(cli.command, Command::Serve { .. });
    let runtime = tokio::runtime::Runtime::new().context("starting the Tokio runtime")?;
    let result = runtime.block_on(run(cli));
    if is_shim {
        // Tokio can't cancel a blocking stdin read. Some clients keep the
        // pipe open until we exit, so waiting for that read would deadlock.
        runtime.shutdown_background();
    }
    result
}

async fn run(cli: Cli) -> Result<()> {
    // The shim owns stdio for the protocol, so logs must never go to stdout.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_env("DREY_LOG")
                .unwrap_or_else(|_| "drey=info".into()),
        )
        .init();

    match cli.command {
        Command::Serve { server, args } => shim::serve(server, args).await,
        Command::Daemon => daemon::run(true).await,
        Command::Install { dry_run, force } => install::install(dry_run, force),
        Command::Uninstall { dry_run } => install::uninstall(dry_run),
        Command::Gc => {
            let r = shim::control(daemon::Control::Gc).await?;
            println!("released {} backend(s)", r["released"]);
            Ok(())
        }
        Command::Stop => {
            shim::control(daemon::Control::Stop).await?;
            println!("drey stopped");
            Ok(())
        }
        Command::Status { json } => {
            let r = shim::control(daemon::Control::Status).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
                return Ok(());
            }
            let rows = r.as_array().cloned().unwrap_or_default();
            if rows.is_empty() {
                println!("no backends running");
                return Ok(());
            }
            println!(
                "{:<16} {:>7} {:>8} {:>6} {:>6} {:>6} {:>8}  ROOTS",
                "SERVER", "PID", "CLIENTS", "DOCS", "DIRTY", "SWAPS", "UPTIME"
            );
            for b in rows {
                let s = |k: &str| b[k].as_str().unwrap_or("").to_string();
                let n = |k: &str| b[k].as_u64().unwrap_or(0);
                let roots: Vec<String> = b["roots"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .map(|v| v.as_str().unwrap_or("").to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                println!(
                    "{:<16} {:>7} {:>8} {:>6} {:>6} {:>6} {:>7}s  {}{}",
                    s("server"),
                    n("pid"),
                    n("clients"),
                    n("open_docs"),
                    n("dirty_docs"),
                    n("swaps"),
                    n("uptime_secs"),
                    roots.join(", "),
                    if b["private"].as_bool().unwrap_or(false) {
                        "  (forked)"
                    } else {
                        ""
                    },
                );
            }
            Ok(())
        }
    }
}
