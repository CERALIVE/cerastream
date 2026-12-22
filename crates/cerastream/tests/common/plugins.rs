use std::os::unix::fs::symlink;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::{env, fs};

use cerastream_testkit::skip;

use super::TestDir;

const PKG_CONFIG_TIMEOUT_SECS: u64 = 5;
const GST_INSPECT_TIMEOUT_SECS: u64 = 15;

fn probe(program: &str, timeout_secs: u64) -> Command {
    // Bound the whole command group, including GStreamer's plugin scanner.
    let mut command = Command::new("timeout");
    command.args([
        "--signal=KILL",
        "--verbose",
        &timeout_secs.to_string(),
        program,
    ]);
    command
}

fn probe_output(command: &mut Command, program: &str, timeout_secs: u64) -> Output {
    let output = command
        .output()
        .unwrap_or_else(|e| panic!("run bounded {program}: {e}"));
    assert!(
        output.status.signal() != Some(libc::SIGKILL) && output.status.code() != Some(137),
        "{program} exceeded its {timeout_secs}s deadline and was killed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

/// The synthetic start needs core, video test/encode, mux, and silent audio.
/// Its live encode tail does not instantiate the template's text overlay.
/// Do not copy whole plugin bundles: some register capture device providers.
const START_PLUGINS: &[&str] = &[
    "app",
    "audioconvert",
    "audioparsers",
    "audioresample",
    "audiotestsrc",
    "coreelements",
    "fallbackswitch",
    "level",
    "mpegtsmux",
    "srt",
    "videoconvertscale",
    "videoparsersbad",
    "videorate",
    "videotestsrc",
    "x264",
];

pub struct Plugins {
    path: PathBuf,
    registry: PathBuf,
}

impl Plugins {
    pub fn installed_dir() -> PathBuf {
        let output = probe_output(
            probe("pkg-config", PKG_CONFIG_TIMEOUT_SECS)
                .args(["--variable=pluginsdir", "gstreamer-1.0"]),
            "pkg-config",
            PKG_CONFIG_TIMEOUT_SECS,
        );
        let stdout = std::str::from_utf8(&output.stdout).expect("plugin directory is UTF-8");
        let installed = PathBuf::from(stdout.trim());
        assert!(
            output.status.success() && installed.is_absolute(),
            "pkg-config could not locate GStreamer plugins: {output:?}"
        );
        installed
    }

    pub fn new(dir: &TestDir, installed: &Path) -> Self {
        let path = dir.join(&format!("plugins-{}", super::unique()));
        fs::create_dir(&path).expect("create private GStreamer plugin directory");

        let mut linked = Vec::new();
        for &plugin in START_PLUGINS.iter().chain(["voaacenc", "pipewire"].iter()) {
            let name = format!("libgst{plugin}.so");
            let source = if plugin == "fallbackswitch" {
                // Hosted CI builds this one plugin outside the system directory.
                ["GST_PLUGIN_PATH_1_0", "GST_PLUGIN_PATH"]
                    .iter()
                    .filter_map(env::var_os)
                    .flat_map(|paths| env::split_paths(&paths).collect::<Vec<_>>())
                    .map(|dir| dir.join(&name))
                    .find(|file| file.is_file())
                    .unwrap_or_else(|| installed.join(&name))
            } else {
                installed.join(&name)
            };
            // A missing AAC encoder already degrades to video-only on the
            // synthetic start path. Only CI has to have it.
            if matches!(plugin, "pipewire" | "voaacenc") && !source.is_file() {
                skip!("stream fixture: plugin '{plugin}' is not installed, starting without it");
                continue;
            }
            let target = source
                .canonicalize()
                .unwrap_or_else(|error| panic!("locate {}: {error}", source.display()));
            symlink(target, path.join(&name))
                .unwrap_or_else(|error| panic!("link {}: {error}", source.display()));
            linked.push(name);
        }
        println!("START_PLUGINS {}", linked.join(" "));
        Self {
            path,
            registry: dir.join("registry.bin"),
        }
    }

    pub fn env<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        command
            .env("GST_PLUGIN_SYSTEM_PATH_1_0", &self.path)
            .env("GST_PLUGIN_PATH", "")
            .env("GST_PLUGIN_PATH_1_0", "")
            .env("GST_REGISTRY", &self.registry)
            .env("GST_REGISTRY_1_0", &self.registry)
    }

    pub fn check_providers(&self) {
        // Probe in a child: GStreamer initializes its registry once per
        // process, so setting env here must not affect any other Rust test.
        let output = probe_output(
            self.env(&mut probe("gst-inspect-1.0", GST_INSPECT_TIMEOUT_SECS)),
            "gst-inspect-1.0",
            GST_INSPECT_TIMEOUT_SECS,
        );
        assert!(output.status.success(), "gst-inspect-1.0: {output:?}");
        let features = String::from_utf8(output.stdout).expect("GStreamer features are UTF-8");
        let mut providers: Vec<_> = features
            .lines()
            .filter_map(|line| {
                let (_, features) = line.split_once(':')?;
                features.trim().strip_suffix(" (GstDeviceProviderFactory)")
            })
            .collect();
        providers.sort_unstable();
        let expected: &[_] = if self.path.join("libgstpipewire.so").exists() {
            &["pipewiredeviceprovider"]
        } else {
            &[]
        };
        assert_eq!(providers, expected, "unexpected capture providers");
        println!("RESTART_COMPLETENESS_PROVIDERS {providers:?}");
    }
}
