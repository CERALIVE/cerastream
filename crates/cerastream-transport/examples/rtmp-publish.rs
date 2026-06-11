//! Publish an MPEG-TS file to an RTMP(S) URL through the `Rtmp` transport — the driver
//! for the Task 26 end-to-end evidence (TS in → playable FLV out).
//!
//! Usage: `cargo run -p cerastream-transport --example rtmp-publish -- <ts-file> <rtmp-url>`
//!
//! It feeds the file to [`cerastream_transport::Rtmp`] in 1316-byte chunks (one full SRT
//! payload, mirroring the appsink callback's buffering) so the same `send` path the engine
//! uses is exercised, then drains and tears down via `stop`.

use std::process::ExitCode;

use cerastream_transport::{Rtmp, RtmpConfig, Transport, TransportConfig};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(ts_path), Some(url)) = (args.next(), args.next()) else {
        eprintln!("usage: rtmp-publish <ts-file> <rtmp-url>");
        return ExitCode::FAILURE;
    };

    let ts = match std::fs::read(&ts_path) {
        Ok(bytes) => bytes,
        Err(e) => {
            eprintln!("cannot read {ts_path}: {e}");
            return ExitCode::FAILURE;
        }
    };

    let tx = Rtmp::new(RtmpConfig::new(url));
    if let Err(e) = tx.start(&TransportConfig::default()) {
        eprintln!("rtmp start failed: {e}");
        return ExitCode::FAILURE;
    }

    let mut sent = 0usize;
    for chunk in ts.chunks(1316) {
        match tx.send(chunk) {
            Ok(n) => sent += n,
            Err(e) => {
                eprintln!("send failed after {sent} bytes: {e}");
                tx.stop();
                return ExitCode::FAILURE;
            }
        }
    }

    let stats = tx.stats();
    tx.stop();

    println!("published {sent} bytes from {ts_path}");
    if let Ok(s) = stats {
        println!("egress estimate: {:.3} Mbps", s.send_rate_mbps);
    }
    ExitCode::SUCCESS
}
