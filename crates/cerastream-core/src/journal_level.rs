//! Line-oriented stderr severities for systemd's journal stream.

use std::{fmt, os::unix::fs::MetadataExt, sync::OnceLock};

static JOURNAL_STREAM: OnceLock<bool> = OnceLock::new();
const JOURNAL_PAYLOAD_BYTES: usize = 32 * 1024;

#[derive(PartialEq, Eq)]
struct StreamIdentity {
    device: u64,
    inode: u64,
}

#[derive(Clone, Copy)]
pub enum Level {
    Error,
    Warning,
    Info,
}

/// Snapshot whether stderr matches systemd's journal stream before workers start.
pub fn initialize() -> bool {
    *JOURNAL_STREAM.get_or_init(|| {
        let stream = std::env::var("JOURNAL_STREAM");
        journal_stream_matches(stream.as_deref().ok(), || {
            std::fs::metadata("/proc/self/fd/2")
                .ok()
                .map(|metadata| StreamIdentity {
                    device: metadata.dev(),
                    inode: metadata.ino(),
                })
        })
    })
}

fn journal_stream_matches(
    stream: Option<&str>,
    stderr: impl FnOnce() -> Option<StreamIdentity>,
) -> bool {
    let Some((device, inode)) = stream.and_then(|value| value.split_once(':')) else {
        return false;
    };
    // Rust accepts a leading '+' for unsigned integers, but systemd emits decimal digits.
    if !device
        .bytes()
        .chain(inode.bytes())
        .all(|byte| byte.is_ascii_digit())
    {
        return false;
    }
    let (Ok(device), Ok(inode)) = (device.parse(), inode.parse()) else {
        return false;
    };
    stderr() == Some(StreamIdentity { device, inode })
}

/// Write one message, preserving stderr's standard write-failure behavior.
pub fn log_line(level: Level, message: &str) {
    eprint!("{}", line(initialize(), level, message));
}

/// Render with an explicit stream flag, without reading the process environment.
pub fn line(journal_stream: bool, level: Level, message: &str) -> impl fmt::Display + '_ {
    Line {
        journal_stream,
        level,
        message,
    }
}

struct Line<'a> {
    journal_stream: bool,
    level: Level,
    message: &'a str,
}

impl fmt::Display for Line<'_> {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.journal_stream {
            return writeln!(output, "{}", self.message);
        }
        let prefix = match self.level {
            Level::Error => "<3>",
            Level::Warning => "<4>",
            Level::Info => "",
        };
        for line in self.message.split('\n') {
            if line.is_empty() {
                write!(output, "{prefix}")?;
            }
            for segment in line.split_inclusive('\0') {
                let mut remaining = segment.strip_suffix('\0').unwrap_or(segment);
                loop {
                    let record_prefix = if prefix.is_empty()
                        && remaining
                            .strip_prefix('<')
                            .and_then(|text| text.split_once('>'))
                            .is_some_and(|(digits, _)| {
                                !digits.is_empty()
                                    && digits.len() <= 3
                                    && digits.bytes().all(|byte| byte.is_ascii_digit())
                                    && digits.parse::<u8>().is_ok_and(|priority| priority <= 7)
                            }) {
                        "<6>"
                    } else {
                        prefix
                    };
                    let mut end = remaining.len().min(JOURNAL_PAYLOAD_BYTES);
                    while !remaining.is_char_boundary(end) {
                        end -= 1;
                    }
                    if remaining.len() > end {
                        let before_whitespace =
                            remaining[..end].trim_end_matches(char::is_whitespace).len();
                        // A wholly whitespace budget must still be emitted.
                        if before_whitespace > 0 {
                            end = before_whitespace;
                        }
                    }
                    let (chunk, rest) = remaining.split_at(end);
                    write!(output, "{record_prefix}{chunk}")?;
                    if rest.is_empty() {
                        break;
                    }
                    writeln!(output)?;
                    remaining = rest;
                }
                if segment.ends_with('\0') {
                    write!(output, "\0")?;
                }
            }
            writeln!(output)?;
        }
        Ok(())
    }
}

/// Format a diagnostic once and write every line with its explicit severity.
#[macro_export]
macro_rules! jlog {
    ($level:ident, $($arg:tt)*) => {
        $crate::journal_level::log_line(
            $crate::journal_level::Level::$level,
            &format!($($arg)*),
        )
    };
}

#[cfg(test)]
mod tests {
    use super::{journal_stream_matches, StreamIdentity};

    const STDERR: StreamIdentity = StreamIdentity {
        device: 123,
        inode: 4_294_967_296,
    };

    #[test]
    fn journal_level_accepts_matching_stderr_identity() {
        assert!(journal_stream_matches(Some("123:4294967296"), || Some(
            STDERR
        )));
    }

    #[test]
    fn journal_level_rejects_nonmatching_stderr_identity() {
        for stream in ["124:4294967296", "123:4294967297"] {
            assert!(
                !journal_stream_matches(Some(stream), || Some(STDERR)),
                "{stream}"
            );
        }
        assert!(!journal_stream_matches(Some("123:4294967296"), || None));
    }

    #[test]
    fn journal_level_rejects_malformed_stream_identity() {
        for stream in [
            "",
            "malformed",
            "123",
            ":4294967296",
            "123:",
            "123:4294967296:0",
            "+123:4294967296",
            "123: 4294967296",
            "123:18446744073709551616",
        ] {
            assert!(
                !journal_stream_matches(Some(stream), || Some(STDERR)),
                "{stream:?}"
            );
        }
    }

    #[test]
    fn journal_level_rejects_unset_stream_identity() {
        assert!(!journal_stream_matches(None, || Some(STDERR)));
    }
}
