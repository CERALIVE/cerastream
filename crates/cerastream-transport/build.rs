#![allow(
    clippy::expect_used,
    reason = "Cargo build scripts must fail immediately when required native libraries, generated bindings, or OUT_DIR are unavailable"
)]

//! Generate the libsrt FFI from the SYSTEM `srt.h` (ADR-0001 §a, PoC B).
//!
//! We bind the exact header the device ships (`pkg-config srt`, SONAME
//! `libsrt.so.1.5`) instead of a published SRT crate. Binding the system header
//! guarantees the `SRT_TRACEBSTATS` (`CBytePerfMon`) struct layout matches the
//! runtime ABI — the reason `libsrt-sys` (1.4 ABI) was rejected. The link line
//! mirrors ceracoder's Makefile: `pkg-config srt --libs`.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    // Probe + emit the link directives for the system libsrt (>= 1.5 ABI family,
    // SONAME libsrt.so.1.5). This both validates the version and prints the
    // `cargo:rustc-link-*` lines that link `-lsrt`.
    let lib = pkg_config::Config::new()
        .atleast_version("1.5")
        .probe("srt")
        .expect(
            "pkg-config could not find libsrt >= 1.5 (SONAME libsrt.so.1.5). \
             Install the system/CERALIVE libsrt dev package (ADR-0001).",
        );

    let mut builder = bindgen::Builder::default()
        .header_contents(
            "srt_wrapper.h",
            "#include <srt/srt.h>\n#include <srt/access_control.h>\n",
        )
        // Only the libsrt surface ceracoder uses — keep the binding tiny.
        .allowlist_function("srt_.*")
        .allowlist_type("SRT.*")
        .allowlist_type("CBytePerfMon")
        // SRTO_* socket options, SRT_REJ_* reject reasons, SRT_REJX_* access
        // -control rejects (the latter are `#define`s in access_control.h). The
        // `SRTO_.*` wildcard covers every option `src/srt.rs` sets, including
        // SRTO_PACKETFILTER + SRTO_PAYLOADSIZE (the FEC packet-filter pair, libsrt
        // >= 1.4.0) alongside SRTO_LATENCY/SRTO_MAXBW/SRTO_STREAMID/etc.
        .allowlist_var("SRTO_.*")
        .allowlist_var("SRT_REJ.*")
        .allowlist_var("SRT_INVALID_SOCK")
        .allowlist_var("SRT_ERROR")
        .allowlist_var("SRT_LIVE_DEF_PLSIZE")
        // Plain integer consts + type aliases: the friendliest shape for an FFI
        // (e.g. `SRTO_LATENCY` is a const of the `SRT_SOCKOPT` repr type, passed
        // straight into `srt_setsockflag`).
        .default_enum_style(bindgen::EnumVariation::Consts)
        // The binding is generated against the same header it is compiled with,
        // so the auto layout tests add only noise; the ABI guarantee is the
        // system-header binding itself.
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));

    for path in &lib.include_paths {
        builder = builder.clang_arg(format!("-I{}", path.display()));
    }

    let bindings = builder
        .generate()
        .expect("failed to generate libsrt FFI bindings with bindgen");

    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR not set by cargo"));
    bindings
        .write_to_file(out.join("srt_bindings.rs"))
        .expect("failed to write srt_bindings.rs");

    if env::var_os("CARGO_FEATURE_RIST").is_some() {
        generate_rist_bindings(&out);
    }

    println!("cargo:rerun-if-changed=build.rs");
}

/// Generate the librist FFI from the SYSTEM `librist/librist.h` — same hand-rolled
/// `bindgen` + `pkg-config` discipline as libsrt, only under the opt-in `rist`
/// feature (the device image builds with it; the default gate never links librist).
fn generate_rist_bindings(out: &Path) {
    let lib = pkg_config::Config::new()
        .atleast_version("0.2.7")
        .probe("librist")
        .expect(
            "pkg-config could not find librist >= 0.2.7 (SONAME librist.so.4). \
             Install librist-dev to build with --features rist.",
        );

    let mut builder = bindgen::Builder::default()
        .header_contents("rist_wrapper.h", "#include <librist/librist.h>\n")
        .allowlist_function("rist_sender_create")
        .allowlist_function("rist_sender_data_write")
        .allowlist_function("rist_peer_create")
        .allowlist_function("rist_parse_address2")
        .allowlist_function("rist_peer_config_free2")
        .allowlist_function("rist_start")
        .allowlist_function("rist_destroy")
        .allowlist_function("rist_logging_set")
        .allowlist_function("rist_logging_settings_free2")
        // Receiver surface — used ONLY by the in-process loopback unit test (the
        // `srt.rs` test_listener pattern), never by the sender-only production path.
        .allowlist_function("rist_receiver_create")
        .allowlist_function("rist_receiver_data_read2")
        .allowlist_function("rist_receiver_data_block_free2")
        .allowlist_function("rist_receiver_set_output_fifo_size")
        .allowlist_type("rist_ctx")
        .allowlist_type("rist_peer")
        .allowlist_type("rist_peer_config")
        .allowlist_type("rist_data_block")
        .allowlist_type("rist_logging_settings")
        .allowlist_var("RIST_PROFILE_.*")
        .allowlist_var("RIST_PEER_CONFIG_VERSION")
        .allowlist_var("RIST_LOG_.*")
        .allowlist_var("RIST_ERR_.*")
        .default_enum_style(bindgen::EnumVariation::Consts)
        .layout_tests(false)
        .parse_callbacks(Box::new(bindgen::CargoCallbacks::new()));

    for path in &lib.include_paths {
        builder = builder.clang_arg(format!("-I{}", path.display()));
    }

    builder
        .generate()
        .expect("failed to generate librist FFI bindings with bindgen")
        .write_to_file(out.join("rist_bindings.rs"))
        .expect("failed to write rist_bindings.rs");
}
