//! The zero-survivor contract; no RSS input or resident-byte allowance.

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub created: u64,
    pub freed: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Unexercised,
    InvalidCounts,
    Retained(u64),
}

pub fn check(before: Counts, after: Counts) -> Result<(), Failure> {
    if after.created < before.created || after.freed < before.freed || after.freed > after.created {
        return Err(Failure::InvalidCounts);
    }
    if after.created == before.created {
        return Err(Failure::Unexercised);
    }
    let survivors = after.created - after.freed;
    if survivors != 0 {
        return Err(Failure::Retained(survivors));
    }
    Ok(())
}

#[test]
fn rejects_an_unexercised_instrument() {
    // Given no observed creations; when checked; then zero is not evidence.
    assert_eq!(
        check(Counts::default(), Counts::default()),
        Err(Failure::Unexercised)
    );
}

#[test]
fn accepts_balanced_real_activity() {
    // Given an earlier balanced cycle; when another completes; then it passes.
    assert_eq!(
        check(
            Counts {
                created: 4,
                freed: 4
            },
            Counts {
                created: 8,
                freed: 8
            }
        ),
        Ok(())
    );
}

#[test]
fn rejects_one_through_twenty_survivors_regardless_of_rss() {
    // Given one retained allocation per cycle; when checked; then every stop fails.
    for cycle in 1..=20 {
        assert_eq!(
            check(
                Counts::default(),
                Counts {
                    created: cycle,
                    freed: 0
                }
            ),
            Err(Failure::Retained(cycle))
        );
    }
}

#[test]
fn rejects_inconsistent_or_decreasing_counters() {
    // Given corrupted accounting; when checked; then it cannot pass as balanced.
    for after in [
        Counts {
            created: 2,
            freed: 3,
        },
        Counts {
            created: 1,
            freed: 1,
        },
    ] {
        assert_eq!(
            check(
                Counts {
                    created: 2,
                    freed: 2
                },
                after
            ),
            Err(Failure::InvalidCounts)
        );
    }
}
