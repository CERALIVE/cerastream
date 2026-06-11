//! cerastream — engine entry point.
//!
//! Runs as the long-lived `cerastream.service` systemd unit. At maturity it
//! parses config, wires `cerastream-{core,hal,transport,bitrate,ipc}`, and serves
//! the JSON-RPC control plane. See `docs/ARCHITECTURE.md`.
//!
//! Today it ships `migrate-config` (legacy ceracoder INI → native TOML) and the
//! supervised `run` loop (systemd `Type=notify`: READY/WATCHDOG/STOPPING gated on
//! frame liveness — ADR-0005). With no subcommand it prints a build banner. The
//! engine pipeline lands in later waves (Task 22+); `run` already exercises the
//! supervision contract against a simulated frame producer.

mod notify;
mod supervise;
mod watchdog;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use cerastream_core::config::{self, ConfigFormat};
use clap::{Parser, Subcommand};

use crate::notify::SystemdNotifier;

fn banner() -> String {
    format!(
        "cerastream {} [core={} hal={} transport={} bitrate={} ipc={}]",
        env!("CARGO_PKG_VERSION"),
        cerastream_core::version(),
        cerastream_hal::version(),
        cerastream_transport::version(),
        cerastream_bitrate::version(),
        cerastream_ipc::version(),
    )
}

#[derive(Parser)]
#[command(name = "cerastream", version, about = "CeraLive streaming engine")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Convert a legacy ceracoder INI config to native cerastream TOML.
    MigrateConfig {
        #[arg(long = "in", value_name = "PATH")]
        input: PathBuf,
        #[arg(long = "out", value_name = "PATH")]
        output: PathBuf,
    },
    /// Run as the supervised cerastream.service (systemd Type=notify).
    Run,
}

fn migrate_config(input: &Path, output: &Path) -> ExitCode {
    if ConfigFormat::detect(input) == ConfigFormat::Ini {
        eprintln!(
            "notice: '{}' is a legacy ceracoder INI config; migrating to TOML. \
             INI support is deprecated and will be removed in a future release.",
            input.display()
        );
    }

    match config::migrate_file(input, output) {
        Ok(cfg) => {
            println!(
                "migrated {} -> {} (general.balancer={:?}, general.min_bitrate={}, \
                 general.max_bitrate={}, srt.latency={})",
                input.display(),
                output.display(),
                cfg.general.balancer,
                cfg.general.min_bitrate,
                cfg.general.max_bitrate,
                cfg.srt.latency,
            );
            ExitCode::SUCCESS
        }
        Err(e) => {
            eprintln!("error: config migration failed: {e}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Some(Command::MigrateConfig { input, output }) => migrate_config(&input, &output),
        Some(Command::Run) => supervise::run(&SystemdNotifier),
        None => {
            println!("{}", banner());
            ExitCode::SUCCESS
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn banner_names_every_crate() {
        let b = banner();
        for crate_tag in ["core=", "hal=", "transport=", "bitrate=", "ipc="] {
            assert!(b.contains(crate_tag), "banner missing {crate_tag}");
        }
    }
}
