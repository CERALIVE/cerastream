//! cerastream — engine entry point.
//!
//! Runs as the long-lived `cerastream.service` systemd unit. At maturity it
//! parses config, wires `cerastream-{core,hal,transport,bitrate,ipc}`, and serves
//! the JSON-RPC control plane. See `docs/ARCHITECTURE.md`.
//!
//! Today it ships the `migrate-config` subcommand (legacy ceracoder INI → native
//! TOML); with no subcommand it prints a build banner. Engine wiring lands in
//! later waves (Task 22+).

use std::path::PathBuf;
use std::process::ExitCode;

use cerastream_core::config::{self, ConfigFormat};
use clap::{Parser, Subcommand};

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
}

fn migrate_config(input: &PathBuf, output: &PathBuf) -> ExitCode {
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
