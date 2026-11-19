//! Journal severity and terminal-output contracts at the real process boundary.

use std::{
    fs::{self, File},
    io::Read,
    os::{
        fd::OwnedFd,
        unix::{fs::MetadataExt, net::UnixStream},
    },
    process::{Command, Output, Stdio},
};

fn dump_pipeline(platform: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cerastream"));
    command
        .args([
            "dump-pipeline",
            "--platform",
            platform,
            "--source",
            "test_pattern",
            "--codec",
            "x264",
        ])
        .env("CERASTREAM_ALLOCATOR_POLICY", "system");
    command
}

fn with_journal_stream(mut command: Command) -> Output {
    let (mut reader, writer) = UnixStream::pair().expect("create stderr socket pair");
    let writer = File::from(OwnedFd::from(writer));
    let metadata = writer.metadata().expect("stat stderr socket");
    let mut output = command
        .env(
            "JOURNAL_STREAM",
            format!("{}:{}", metadata.dev(), metadata.ino()),
        )
        .stderr(Stdio::from(writer))
        .output()
        .expect("run with matching journal stream");
    drop(command);
    reader
        .read_to_end(&mut output.stderr)
        .expect("read stderr socket");
    output
}

#[test]
fn journal_level_prefixes_each_error_line_on_stderr_when_set() {
    let output = with_journal_stream(dump_pipeline("invalid\ncontinuation"));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "errors must stay off stdout");
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "<3>error: unknown platform 'invalid\n<3>continuation'\n"
    );
}

#[test]
fn journal_level_piped_stderr_preserves_bytes_with_foreign_or_malformed_stream() {
    let metadata = fs::metadata("/dev/null").expect("stat a file other than child stderr");
    let foreign = format!("{}:{}", metadata.dev(), metadata.ino());
    for value in [foreign.as_str(), "", "malformed"] {
        let output = dump_pipeline("invalid\ncontinuation")
            .env("JOURNAL_STREAM", value)
            .stderr(Stdio::piped())
            .output()
            .expect("run with piped stderr");
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty(), "errors must stay off stdout");
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            "error: unknown platform 'invalid\ncontinuation'\n",
            "JOURNAL_STREAM={value:?}"
        );
    }
}

#[test]
fn journal_level_normal_cli_error_stays_one_record() {
    let platform = "a".repeat(100);
    let output = with_journal_stream(dump_pipeline(&platform));
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        format!("<3>error: unknown platform '{platform}'\n")
    );
}

#[test]
fn journal_level_keeps_terminal_error_bytes_without_the_variable() {
    let output = dump_pipeline("invalid\ncontinuation")
        .env_remove("JOURNAL_STREAM")
        .output()
        .expect("run without journal stream");
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap(),
        "error: unknown platform 'invalid\ncontinuation'\n"
    );
}

#[test]
fn journal_level_preserves_success_stdout() {
    let output = with_journal_stream(dump_pipeline("generic"));
    let spec = cerastream_core::graph::build(
        cerastream_core::graph::PlatformProfile::Generic,
        cerastream_core::graph::SourceKind::TestPattern,
        cerastream_core::graph::EncodeSpec::new(
            cerastream_core::graph::VideoCodec::X264,
            cerastream_core::graph::AudioCodec::Aac,
        ),
        &cerastream_core::graph::Overrides::default(),
    )
    .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        cerastream_core::graph::render_launch_string(&spec)
    );
}
