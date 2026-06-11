//! Compile-fail proof that the `Rist` seam is UNINHABITED (ADR-0001 §c guardrail).
//!
//! `Rist` is an empty enum: it has no values, so no expression can produce one.
//! A function that claims to return `Rist` without diverging therefore cannot
//! compile — which is exactly the guarantee that no half-wired RIST egress can
//! ship by accident. If this file ever compiles, the seam has been breached.

fn produce() -> cerastream_transport::Rist {}

fn main() {
    let _rist = produce();
}
