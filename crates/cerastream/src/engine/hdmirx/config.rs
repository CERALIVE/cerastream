//! The persisted HDMI-RX EDID choice: `key = value` lines at
//! `/data/ceralive/hdmirx.conf`, read fail-soft and written atomically.
//!
//! The file format is a cross-repo contract (the image's own tooling reads the
//! same key), so the parser tolerates comments, blank lines, surrounding
//! whitespace and quoted values, and takes the LAST assignment when a key
//! repeats. Every unreadable shape — absent, oversized, truncated, unknown value
//! — degrades to [`EdidProfile::Full`] rather than failing a boot.

use std::io;
use std::path::{Path, PathBuf};

use cerastream_ipc::messages::EdidProfile;

pub(crate) const EDID_CONFIG_PATH: &str = "/data/ceralive/hdmirx.conf";
pub(crate) const EDID_PROFILE_KEY: &str = "hdmirx.edid_profile";

/// Anything larger is not this file. A four-line key/value document cannot
/// approach this, so the cap only ever rejects a wrong or corrupted file — and
/// rejecting is what keeps a multi-gigabyte `/data` artifact from being read
/// into memory during boot.
pub(crate) const EDID_CONFIG_MAX_BYTES: u64 = 64 * 1024;

/// The persisted profile, or [`EdidProfile::Full`] when the file cannot be
/// trusted. Never fails: an unreadable choice is a default, not an outage.
pub(crate) fn read_profile(path: &Path) -> EdidProfile {
    match std::fs::metadata(path) {
        Ok(meta) if meta.len() > EDID_CONFIG_MAX_BYTES => {
            cerastream_core::jlog!(Info,
                "hdmirx: {} is {} bytes (cap {EDID_CONFIG_MAX_BYTES}); treating the EDID profile as unset",
                path.display(),
                meta.len()
            );
            return EdidProfile::default();
        }
        Ok(_) => {}
        Err(_) => return EdidProfile::default(),
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return EdidProfile::default();
    };
    parse_profile(&text).unwrap_or_default()
}

/// The last valid `hdmirx.edid_profile` assignment in `text`, if any.
pub(crate) fn parse_profile(text: &str) -> Option<EdidProfile> {
    let mut found = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if key.trim() != EDID_PROFILE_KEY {
            continue;
        }
        found = match unquote(value.trim()) {
            "full" => Some(EdidProfile::Full),
            "robust-4k60" => Some(EdidProfile::Robust4k60),
            // A key present with an unrecognized value is corruption, and the
            // last assignment wins even when it is the bad one — silently
            // keeping an earlier good line would report a profile the file does
            // not actually name.
            _ => None,
        };
    }
    found
}

fn unquote(value: &str) -> &str {
    let mut chars = value.chars();
    match (chars.next(), chars.next_back()) {
        (Some('"'), Some('"')) | (Some('\''), Some('\'')) if value.len() >= 2 => {
            &value[1..value.len() - 1]
        }
        _ => value,
    }
}

/// Replace the persisted choice atomically: write a sibling temp file, then
/// `rename` over the target, so a power cut leaves either the old document or
/// the new one and never a half-written line.
pub(crate) fn write_profile(path: &Path, profile: EdidProfile) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = temp_path(path);
    let document = format!(
        "# cerastream HDMI-RX state — written by hdmirx.setEdidProfile.\n{EDID_PROFILE_KEY} = {}\n",
        profile.as_str()
    );
    let written = std::fs::write(&tmp, document).and_then(|()| std::fs::rename(&tmp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}
