//! What a test does when the machine lacks something it needs.

use std::fmt::Arguments;

/// Report a missing plugin, tool or module: fail in CI, print `SKIP` elsewhere.
///
/// A test that returned early used to count as passed, so CI lost coverage
/// without a sign. Outside CI the caller goes on: it returns, or runs without the
/// missing part. Real hardware is the exception, because no CI runner has it.
#[macro_export]
macro_rules! skip {
    ($($reason:tt)*) => {
        $crate::missing(::std::format_args!($($reason)*))
    };
}

/// The function behind [`skip!`].
///
/// # Panics
///
/// When `CI` is set, as GitHub Actions always does.
#[track_caller]
pub fn missing(reason: Arguments<'_>) {
    let ci = std::env::var("CI").is_ok_and(|ci| !matches!(ci.as_str(), "" | "0" | "false"));
    assert!(!ci, "CI must provide what this test needs: {reason}");
    eprintln!("SKIP {reason}");
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    #[test]
    fn something_missing_fails_the_test_only_in_ci() {
        const CHILD: &str = "CERASTREAM_TEST_SKIP";
        let element = "textoverlay";
        if std::env::var_os(CHILD).is_some() {
            crate::skip!("'{element}' unavailable");
            return;
        }
        for (ci, passes) in [
            (Some("true"), false),
            (Some("1"), false),
            (Some("false"), true),
            (None, true),
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args([
                    "--exact",
                    std::thread::current().name().unwrap(),
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env_remove("CI");
            if let Some(ci) = ci {
                child.env("CI", ci);
            }
            let output = child.output().unwrap();
            assert_eq!(output.status.success(), passes, "CI={ci:?}: {output:?}");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("'textoverlay' unavailable"),
                "CI={ci:?}: {output:?}"
            );
        }
    }
}
