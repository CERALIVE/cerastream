//! Raw librist FFI — the bindgen output, included verbatim (feature `rist`).
//!
//! Generated in `build.rs` from the system `librist/librist.h` (SONAME
//! `librist.so.4`), the same hand-rolled discipline as the libsrt `ffi` module.
//! Nothing in here is hand-written; the safe surface lives in [`crate::rist`].
//! Every binding is `unsafe` to call and must be wrapped before use.

#![allow(unknown_lints)]
#![allow(non_upper_case_globals)]
#![allow(non_camel_case_types)]
#![allow(non_snake_case)]
#![allow(dead_code)]
#![allow(unnecessary_transmutes)]
#![allow(clippy::all)]
#![allow(clippy::pedantic)]
#![allow(rustdoc::all)]

include!(concat!(env!("OUT_DIR"), "/rist_bindings.rs"));
