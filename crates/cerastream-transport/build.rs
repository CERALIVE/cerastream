//! Generate the libsrt FFI from the SYSTEM `srt.h` (ADR-0001 §a, PoC B).
//!
//! We bind the exact header the device ships (`pkg-config srt`, SONAME
//! `libsrt.so.1.5`) instead of a published SRT crate. Binding the system header
//! guarantees the `SRT_TRACEBSTATS` (`CBytePerfMon`) struct layout matches the
//! runtime ABI — the reason `libsrt-sys` (1.4 ABI) was rejected. The link line
//! mirrors ceracoder's Makefile: `pkg-config srt --libs`.

use std::env;
use std::path::PathBuf;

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
        // -control rejects (the latter are `#define`s in access_control.h).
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

    println!("cargo:rerun-if-changed=build.rs");
}
