//! Opt-in glibc policy; system defaults remain the production default.

use std::sync::OnceLock;

static POLICY: OnceLock<Policy> = OnceLock::new();
#[cfg(test)]
pub(crate) static TRIM_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PolicyError {
    Unknown(String),
    Environment,
    Unsupported,
    Reinitialized,
    Rejected { parameter: i32, value: i32 },
}

impl std::fmt::Display for PolicyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "allocator policy: {self:?}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Policy {
    System,
    Arena,
    Thresholds,
    Trim,
    Combined,
}

impl Policy {
    fn parse(value: &str) -> Result<Self, PolicyError> {
        match value {
            "system" => Ok(Self::System),
            "arena" => Ok(Self::Arena),
            "thresholds" => Ok(Self::Thresholds),
            "trim" => Ok(Self::Trim),
            "combined" => Ok(Self::Combined),
            other => Err(PolicyError::Unknown(other.to_owned())),
        }
    }

    const fn settings(self) -> (bool, bool, bool) {
        match self {
            Self::System => (false, false, false),
            Self::Arena => (true, false, false),
            Self::Thresholds => (false, true, false),
            Self::Trim => (false, false, true),
            Self::Combined => (true, true, true),
        }
    }
}

pub(crate) fn initialize() -> Result<Policy, PolicyError> {
    let policy = match std::env::var("CERASTREAM_ALLOCATOR_POLICY") {
        Ok(value) => Policy::parse(&value)?,
        Err(std::env::VarError::NotPresent) => Policy::System,
        Err(std::env::VarError::NotUnicode(_)) => return Err(PolicyError::Environment),
    };
    if POLICY.get().is_some() {
        return Err(PolicyError::Reinitialized);
    }
    apply(policy)?;
    POLICY.set(policy).map_err(|_| PolicyError::Reinitialized)?;
    Ok(policy)
}

fn apply(policy: Policy) -> Result<(), PolicyError> {
    if policy == Policy::System {
        return Ok(());
    }
    if !cfg!(all(target_os = "linux", target_env = "gnu")) {
        return Err(PolicyError::Unsupported);
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        let (arena, thresholds, _) = policy.settings();
        for (enabled, parameter, value) in [
            (arena, libc::M_ARENA_MAX, 4),
            (thresholds, libc::M_TRIM_THRESHOLD, 128 * 1024),
            (thresholds, libc::M_MMAP_THRESHOLD, 128 * 1024),
        ] {
            if enabled {
                // SAFETY: glibc's integer-only API accepts these documented constants;
                // production initialization runs before any engine/runtime worker exists.
                if unsafe { libc::mallopt(parameter, value) } != 1 {
                    return Err(PolicyError::Rejected { parameter, value });
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn after_session_drop() {
    let trim = POLICY.get().is_some_and(|policy| policy.settings().2);
    if !trim {
        return;
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        // SAFETY: malloc_trim is MT-Safe and takes only a padding size, not pointers.
        // Zero returned means no pages were releasable, not a failed stream stop.
        let _released = unsafe { libc::malloc_trim(0) };
        #[cfg(test)]
        TRIM_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_profiles_have_independent_effects() {
        // Given the declared matrix; when parsed; then every effect is explicit.
        for (name, policy, settings) in [
            ("system", Policy::System, (false, false, false)),
            ("arena", Policy::Arena, (true, false, false)),
            ("thresholds", Policy::Thresholds, (false, true, false)),
            ("trim", Policy::Trim, (false, false, true)),
            ("combined", Policy::Combined, (true, true, true)),
        ] {
            assert_eq!(Policy::parse(name), Ok(policy));
            assert_eq!(policy.settings(), settings);
        }
    }

    #[test]
    fn typo_cannot_silently_select_a_different_policy() {
        // Given malformed configuration; when parsed; then startup must refuse.
        assert!(Policy::parse("combind").is_err());
    }
}
