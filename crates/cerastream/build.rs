//! Stamp the build's short git SHA into `CERASTREAM_GIT_SHA` so `--version`
//! prints `CalVer+SHA` (e.g. `2026.6.0+7f29497`) — the ceracoder convention of a
//! git-SHA build id over the CalVer package version. Developer builds fall back to
//! `unknown` outside a git checkout. Release builds set `CERASTREAM_RELEASE_SHA` and
//! fail unless the checkout resolves to that exact commit.

use std::env;
use std::process::Command;

const RELEASE_SHA_ENV: &str = "CERASTREAM_RELEASE_SHA";

fn git_head() -> Option<String> {
    Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|sha| sha.trim().to_string())
        .filter(|sha| !sha.is_empty())
}

fn short_sha(full_sha: &str) -> Option<String> {
    let short = full_sha.chars().take(7).collect::<String>();
    (short.len() == 7).then_some(short)
}

fn main() -> Result<(), String> {
    println!("cargo:rerun-if-env-changed={RELEASE_SHA_ENV}");

    let head = git_head();
    let expected = env::var(RELEASE_SHA_ENV).ok().filter(|sha| !sha.is_empty());
    let sha = match (expected, head) {
        (Some(expected), Some(head)) if expected == head => match short_sha(&head) {
            Some(short) => short,
            None => return Err(format!("release git SHA '{head}' is too short to stamp")),
        },
        (Some(expected), Some(head)) => {
            return Err(format!(
                "release checkout SHA {head} does not match expected SHA {expected}"
            ));
        }
        (Some(expected), None) => {
            return Err(format!(
                "release build cannot resolve git HEAD for expected SHA {expected}"
            ));
        }
        (None, Some(head)) => match short_sha(&head) {
            Some(short) => short,
            None => "unknown".to_string(),
        },
        (None, None) => "unknown".to_string(),
    };

    println!("cargo:rustc-env=CERASTREAM_GIT_SHA={sha}");
    let plugins = Command::new("pkg-config")
        .args(["--variable=pluginsdir", "gstreamer-1.0"])
        .output()
        .map_err(|error| format!("locate GStreamer plugins: {error}"))?;
    let directory = String::from_utf8(plugins.stdout).map_err(|error| error.to_string())?;
    if !plugins.status.success() || !std::path::Path::new(directory.trim()).is_absolute() {
        return Err("pkg-config did not return the target GStreamer plugin directory".into());
    }
    println!(
        "cargo:rustc-env=CERASTREAM_GST_PLUGINS_DIR={}",
        directory.trim()
    );

    for path in ["../../.git/HEAD", "../../.git/index"] {
        if std::path::Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }

    Ok(())
}
