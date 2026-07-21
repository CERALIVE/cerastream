// Fixture under a `tests/` directory: an integration-test binary is entirely
// test code. It MUST be excluded from the pure-LOC gate (pure = 0) purely by
// its PATH, regardless of the fact that it declares production-looking items.
pub fn looks_like_production() -> u32 {
    999
}

#[test]
fn checks_it() {
    assert_eq!(looks_like_production(), 999);
}
