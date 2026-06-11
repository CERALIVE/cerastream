//! Raw libsrt FFI — the bindgen output, included verbatim.
//!
//! Generated in `build.rs` from the system `srt/srt.h` + `srt/access_control.h`
//! (ADR-0001 §a). Nothing in here is hand-written; the safe surface lives in
//! [`crate::srt`]. Keep this module thin: every binding is `unsafe` to call and
//! must be wrapped before any other module touches it.

#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
#![allow(clippy::all)]
#![allow(clippy::pedantic)]
#![allow(rustdoc::all)]

include!(concat!(env!("OUT_DIR"), "/srt_bindings.rs"));
