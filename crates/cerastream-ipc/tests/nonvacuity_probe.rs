//! Deliberately failing test. Proves the CI summary job reports RED when a
//! `cargo nextest` unit test fails. Never merged.

#[test]
fn the_summary_job_must_go_red_on_a_failing_unit_test() {
    assert_eq!(1, 2, "deliberate non-vacuity probe");
}
