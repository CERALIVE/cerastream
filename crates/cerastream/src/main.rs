//! cerastream — engine entry point.
//!
//! Runs as the long-lived `cerastream.service` systemd unit. At maturity it
//! parses config, wires `cerastream-{core,hal,transport,bitrate,ipc}`, and serves
//! the JSON-RPC control plane. See `docs/ARCHITECTURE.md`.
//!
//! Scaffold only — prints a build banner and exits. The wiring lands in later
//! waves (Task 22+).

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

fn main() {
    println!("{}", banner());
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
