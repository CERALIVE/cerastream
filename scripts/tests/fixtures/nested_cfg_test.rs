// Fixture: nested #[cfg(test)] modules.
// The two #[cfg(test)] tokens ON THIS COMMENT LINE are lookalikes and MUST be
// treated as pure production text, not as test-region starts.
pub struct Config {
    pub bitrate: u32,
}

pub fn admit(cfg: &Config) -> bool {
    cfg.bitrate > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(test)]
    mod inner {
        // a nested test module — still fully test code
        fn helper() -> u32 {
            42
        }
    }

    #[test]
    fn admits_positive() {
        assert!(admit(&Config { bitrate: 1 }));
    }
}
