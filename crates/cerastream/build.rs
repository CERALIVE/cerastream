//! Stamp the build's short git SHA into `CERASTREAM_GIT_SHA` so `--version`
//! prints `CalVer+SHA` (e.g. `2026.6.0+7f29497`) — the ceracoder convention of a
//! git-SHA build id over the CalVer package version. Falls back to `unknown` when
//! the source tree is not a git checkout (release tarball, vendored build).

use std::process::Command;

fn main() {
    let sha = Command::new("git")
        .args(["rev-parse", "--short=7", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());

    println!("cargo:rustc-env=CERASTREAM_GIT_SHA={sha}");

    for path in ["../../.git/HEAD", "../../.git/index"] {
        if std::path::Path::new(path).exists() {
            println!("cargo:rerun-if-changed={path}");
        }
    }
}
