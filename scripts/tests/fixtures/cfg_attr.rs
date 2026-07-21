// Fixture: #[cfg_attr(test, ...)] and #[cfg(not(test))] are PRODUCTION code.
// Nothing in this file may be excluded — pure LOC MUST equal physical LOC.

#[cfg_attr(test, derive(Debug))]
pub struct Metrics {
    pub frames: u64,
}

#[cfg_attr(test, allow(dead_code))]
pub fn tick(m: &mut Metrics) {
    m.frames += 1;
}

// Compiled only when NOT under test — still production, never excluded.
#[cfg(not(test))]
pub fn real_only() -> u32 {
    7
}

#[cfg_attr(not(test), allow(dead_code))]
pub const LIMIT: u32 = 400;
