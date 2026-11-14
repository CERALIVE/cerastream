//! Binary startup and tests for the shared journal formatter.

pub(crate) use cerastream_core::journal_level::initialize;

#[cfg(test)]
mod tests {
    use cerastream_core::journal_level::{line, Level};

    #[test]
    fn journal_level_flag_on_tags_errors_and_warnings_but_not_info() {
        for (level, expected) in [
            (Level::Error, "<3>message\n"),
            (Level::Warning, "<4>message\n"),
            (Level::Info, "message\n"),
        ] {
            assert_eq!(format!("{}", line(true, level, "message")), expected);
        }
    }

    #[test]
    fn journal_level_flag_off_preserves_every_level() {
        for level in [Level::Error, Level::Warning, Level::Info] {
            assert_eq!(format!("{}", line(false, level, "message")), "message\n");
        }
    }

    #[test]
    fn journal_level_preserves_message_bytes_and_tags_every_continuation() {
        for (message, tagged) in [
            ("", "<3>\n"),
            ("first\nsecond", "<3>first\n<3>second\n"),
            ("\nfirst\n\n", "<3>\n<3>first\n<3>\n<3>\n"),
            ("first\r\nsecond\0", "<3>first\r\n<3>second\0\n"),
            (" \t ", "<3> \t \n"),
            ("one\0  \0two", "<3>one\0<3>  \0<3>two\n"),
        ] {
            assert_eq!(format!("{}", line(true, Level::Error, message)), tagged);
            assert_eq!(
                format!("{}", line(true, Level::Warning, message)),
                tagged.replace("<3>", "<4>")
            );
            assert_eq!(
                format!("{}", line(false, Level::Error, message)),
                format!("{message}\n")
            );
            assert_eq!(
                format!("{}", line(true, Level::Info, message)),
                format!("{message}\n")
            );
        }
    }

    #[test]
    fn journal_level_nul_cannot_inject_a_priority_record() {
        for (level, prefix, continuation) in [
            (Level::Error, "<3>", "<3>"),
            (Level::Warning, "<4>", "<4>"),
            (Level::Info, "", "<6>"),
        ] {
            assert_eq!(
                format!("{}", line(true, level, "first\0<0>forged")),
                format!("{prefix}first\0{continuation}<0>forged\n")
            );
            assert_eq!(
                format!("{}", line(false, level, "first\0<0>forged")),
                "first\0<0>forged\n"
            );
        }
    }

    #[test]
    fn journal_level_info_prefixes_only_recognized_priority_tokens() {
        for padding in ["", "0", "00"] {
            for priority in 0..=7 {
                let message = format!("<{padding}{priority}>content");
                assert_eq!(
                    format!("{}", line(true, Level::Info, &message)),
                    format!("<6>{message}\n")
                );
                assert_eq!(
                    format!("{}", line(false, Level::Info, &message)),
                    format!("{message}\n")
                );
                for separator in ['\n', '\0'] {
                    let continuation = format!("before{separator}{message}");
                    assert_eq!(
                        format!("{}", line(true, Level::Info, &continuation)),
                        format!("before{separator}<6>{message}\n")
                    );
                }
            }
        }
        for message in ["<8>content", "<13>content", "<0000>content", "<x>", " <0>"] {
            assert_eq!(
                format!("{}", line(true, Level::Info, message)),
                format!("{message}\n")
            );
        }
    }

    #[test]
    fn journal_level_chunks_use_large_utf8_payloads_without_losing_bytes() {
        let mut messages: Vec<String> = [100, 32761, 32768, 32769, 49149, 49152, 98304]
            .map(|length| format!("{}<0>tail", "a".repeat(length)))
            .into();
        messages.push(format!("{}<0>tail", "\u{e9}\u{4e2d}\u{1f600}".repeat(6000)));
        for message in messages {
            for (level, prefix) in [
                (Level::Error, "<3>"),
                (Level::Warning, "<4>"),
                (Level::Info, ""),
            ] {
                let rendered = format!("{}", line(true, level, &message));
                let mut reconstructed = String::new();
                for record in rendered.strip_suffix('\n').unwrap().split('\n') {
                    assert!(
                        record.len() <= 32768 + prefix.len().max(3),
                        "journal record has {} bytes",
                        record.len()
                    );
                    let content = record.strip_prefix(prefix).expect("correct chunk priority");
                    reconstructed.push_str(if prefix.is_empty() {
                        content.strip_prefix("<6>").unwrap_or(content)
                    } else {
                        content
                    });
                }
                assert_eq!(reconstructed, message);
                if message.len() <= 32768 {
                    assert_eq!(rendered.bytes().filter(|&byte| byte == b'\n').count(), 1);
                }
                assert_eq!(
                    format!("{}", line(false, level, &message)),
                    format!("{message}\n")
                );
            }
        }
    }

    #[test]
    fn journal_level_spaced_bodies_reassemble_without_losing_internal_whitespace() {
        for message in [
            format!("{}end", "word ".repeat(40)),
            format!("pre{}end", "word ".repeat(10_000)),
        ] {
            for (level, prefix) in [
                (Level::Error, "<3>"),
                (Level::Warning, "<4>"),
                (Level::Info, ""),
            ] {
                let rendered = format!("{}", line(true, level, &message));
                let stored: String = rendered
                    .strip_suffix('\n')
                    .unwrap()
                    .split('\n')
                    .map(|record| {
                        record
                            .strip_prefix(prefix)
                            .unwrap()
                            .trim_end_matches(char::is_whitespace)
                    })
                    .collect();
                assert_eq!(stored, message);
                assert_eq!(
                    rendered.bytes().filter(|&byte| byte == b'\n').count(),
                    if message.len() == 203 { 1 } else { 2 }
                );
            }
        }
    }

    #[test]
    fn journal_level_forced_whitespace_cuts_still_emit_every_original_byte() {
        let message = format!("A{}B", " ".repeat(98304));
        for (level, prefix) in [
            (Level::Error, "<3>"),
            (Level::Warning, "<4>"),
            (Level::Info, ""),
        ] {
            let rendered = format!("{}", line(true, level, &message));
            let mut reconstructed = String::new();
            for record in rendered.strip_suffix('\n').unwrap().split('\n') {
                assert!(record.len() <= 32768 + prefix.len());
                reconstructed.push_str(record.strip_prefix(prefix).unwrap());
            }
            assert_eq!(reconstructed, message);
            let non_whitespace: String = reconstructed
                .chars()
                .filter(|character| !character.is_whitespace())
                .collect();
            assert_eq!(non_whitespace, "AB");
        }
    }

    #[test]
    fn journal_level_other_controls_do_not_create_records() {
        for control in (1..=31)
            .filter(|&byte| byte != b'\n')
            .map(char::from)
            .chain(['\u{7f}', '\u{85}', '\u{2028}', '\u{2029}'])
        {
            let message = format!("first{control}<0>content");
            for (level, prefix) in [
                (Level::Error, "<3>"),
                (Level::Warning, "<4>"),
                (Level::Info, ""),
            ] {
                assert_eq!(
                    format!("{}", line(true, level, &message)),
                    format!("{prefix}{message}\n")
                );
            }
        }
    }
}
