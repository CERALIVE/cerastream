#![cfg(target_os = "linux")]

#[path = "common/child.rs"]
mod child;
mod common;

use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use child::OwnedChild;
use rustix::process::Signal;

fn stock_plugins(dir: &common::TestDir) -> std::path::PathBuf {
    let installed = Path::new(env!("CERASTREAM_GST_PLUGINS_DIR"));
    let plugins = dir.join("plugins");
    fs::create_dir(&plugins).unwrap();
    for name in ["coreelements", "video4linux2"] {
        let file = format!("libgst{name}.so");
        let original = installed.join(&file);
        assert!(
            original.is_file(),
            "missing required test plugin: {original:?}"
        );
        symlink(original, plugins.join(file)).unwrap();
    }
    plugins
}

#[test]
fn engine_refuses_start_when_the_external_scanner_cannot_start() {
    let dir = common::TestDir::new("gst-scanner");
    let plugins = stock_plugins(&dir);
    let config = dir.write_config("[preview]\nenabled = false\n");
    let output = Command::new("timeout")
        .args(["--signal=KILL", "15", common::BIN, "run", "--config"])
        .arg(config)
        .env("GST_PLUGIN_SCANNER_1_0", dir.join("missing"))
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", plugins)
        .env("CERASTREAM_IPC_DIR", &dir.path)
        .output()
        .expect("start engine with a missing scanner");
    assert_eq!(output.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("attempted an in-process registry scan"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!common::control_socket(&dir).exists());
}

#[test]
fn shared_runtime_is_refused_before_scanning() {
    let dir = common::TestDir::new("shared");
    let shared = dir.join("shared");
    fs::create_dir(&shared).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o777)).unwrap();
    let output = Command::new("timeout")
        .args(["5", common::BIN, "run", "--config"])
        .arg(dir.write_config("[preview]\nenabled = false\n"))
        .env("RUNTIME_DIRECTORY", shared)
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", "")
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("CERASTREAM_IPC_DIR", &dir.path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("unsafe GStreamer runtime directory"));
}

#[test]
fn restart_with_a_crashed_view_and_standalone_home_uses_fresh_registries() {
    let dir = common::TestDir::new("registry-restart");
    fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o700)).unwrap();
    let plugins = stock_plugins(&dir);
    let config = dir.write_config("[preview]\nenabled = false\n");
    let notify = common::NotifySocket::bind(&dir);
    let parent = dir.join("runtime");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    let views = || {
        fs::read_dir(&parent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.join("registry.bin").is_file())
            .collect::<Vec<_>>()
    };
    let start = |root| {
        let child = OwnedChild::spawn(
            "registry restart",
            common::engine_command(&dir, &config, Some(&notify))
                .env_remove("RUNTIME_DIRECTORY")
                .env_remove("XDG_RUNTIME_DIR")
                .env(root, &parent)
                .env("GST_PLUGIN_PATH_1_0", "")
                .env("GST_PLUGIN_SYSTEM_PATH_1_0", &plugins),
        );
        assert!(
            notify.wait_for("READY=1", Duration::from_secs(8)),
            "{}",
            common::read_log(&dir)
        );
        child
    };
    let first = start("RUNTIME_DIRECTORY");
    let old = views();
    assert_eq!(old.len(), 1);
    assert!(!first.stop(Signal::KILL).success());
    for root in ["RUNTIME_DIRECTORY", "XDG_RUNTIME_DIR", "HOME"] {
        let next = start(root);
        assert_eq!(views().len(), 2, "{root}");
        assert_eq!(next.stop(Signal::TERM).code(), Some(0));
        assert_eq!(views(), old);
    }
}

#[test]
fn stock_video_plugin_does_not_prevent_other_plugins_from_registering() {
    let dir = common::TestDir::new("gst-registry");
    fs::set_permissions(&dir.path, fs::Permissions::from_mode(0o700)).unwrap();
    let plugins = stock_plugins(&dir);
    let notify_path = dir.join("notify");
    let notify = UnixDatagram::bind(&notify_path).expect("systemd readiness observer");
    build_rw_control(&plugins);
    let tmp = dir.join("tmp");
    fs::create_dir(&tmp).unwrap();
    let runtime = dir.join("run");
    let stale = runtime.join("cerastream-gst-stale");
    fs::create_dir_all(&stale).unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o750)).unwrap();
    fs::write(stale.join("registry.bin"), b"old").unwrap();
    for name in ["videotestsrc", "x264"] {
        let file = format!("libgst{name}.so");
        symlink(
            Path::new(env!("CERASTREAM_GST_PLUGINS_DIR")).join(&file),
            plugins.join(file),
        )
        .unwrap();
    }
    let config = dir.write_config("[preview]\nenabled = false\n");
    let mut child = OwnedChild::spawn(
        "stock V4L2 daemon",
        Command::new(common::BIN)
            .args(["run", "--config"])
            .arg(config)
            .env("GST_PLUGIN_PATH_1_0", "")
            .env("GST_PLUGIN_SYSTEM_PATH_1_0", &plugins)
            .env("CERASTREAM_IPC_DIR", &dir.path)
            .env("NOTIFY_SOCKET", notify_path)
            .env("TMPDIR", &tmp)
            .env("RUNTIME_DIRECTORY", &runtime)
            .env("GST_DEBUG", "GST_ELEMENT_FACTORY:5,GST_PLUGIN_LOADING:5")
            .env("GST_TRACERS", "")
            .stdout(Stdio::null())
            .stderr(Stdio::from(
                fs::File::create(dir.join("engine.log")).unwrap(),
            )),
    );
    let socket = common::control_socket(&dir);
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut bytes = [0; 4096];
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        assert!(!left.is_zero(), "READY=1 was not sent");
        notify.set_read_timeout(Some(left)).unwrap();
        let count = notify.recv(&mut bytes).unwrap_or_else(|error| {
            panic!(
                "READY=1 not received: {error}; {}",
                fs::read_to_string(dir.join("engine.log")).unwrap()
            );
        });
        if bytes[..count]
            .split(|byte| *byte == b'\n')
            .any(|line| line == b"READY=1")
        {
            break;
        }
    }
    let mut ipc = common::IpcClient::connect(&socket, Duration::from_secs(3)).unwrap();
    assert_eq!(ipc.hello()["result"]["protocol"], "cerastream-ipc/1");
    assert!(ipc.call("list-devices", None).get("result").is_some());
    let log = fs::read_to_string(dir.join("engine.log")).unwrap();
    assert!(log
        .lines()
        .any(|line| line.contains("libgstvideo4linux2.so") && line.contains("loaded")));
    let mut registries: Vec<_> = fs::read_dir(&runtime)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|view| view != &stale)
        .map(|view| view.join("registry.bin"))
        .filter(|path| path.is_file())
        .collect();
    assert_eq!(registries.len(), 1);
    let registry = registries.pop().unwrap();
    let view = registry.parent().unwrap();
    assert_eq!(
        view.metadata().unwrap().permissions().mode() & 0o7777,
        0o700
    );
    let probe = Command::new("timeout")
        .args([
            "5",
            common::BIN,
            "probe-encoder",
            "--platform",
            "generic",
            "--codec",
            "x264",
            "--resolution",
            "1280x720",
            "--framerate",
            "30",
        ])
        .env("GST_REGISTRY_1_0", &registry)
        .env("GST_REGISTRY_UPDATE", "no")
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", "")
        .output()
        .unwrap();
    assert!(probe.status.success(), "{probe:?}");
    let factory = Command::new("timeout")
        .args([
            "--signal=KILL",
            "5",
            "gst-inspect-1.0",
            "cerastreamrwcontrol",
        ])
        .env("GST_REGISTRY_1_0", &registry)
        .env("GST_REGISTRY_UPDATE", "no")
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", "")
        .output()
        .unwrap();
    assert!(factory.status.success(), "{factory:?}");
    assert!(child.child_mut().try_wait().unwrap().is_none());
    assert_eq!(child.stop(Signal::TERM).code(), Some(0));
    assert!(!view.exists());
    assert_eq!(fs::read(stale.join("registry.bin")).unwrap(), b"old");
}

fn build_rw_control(dest: &Path) {
    let flags = Command::new("pkg-config")
        .args(["--cflags", "--libs", "gstreamer-1.0"])
        .output()
        .unwrap();
    assert!(flags.status.success(), "{flags:?}");
    let cflags = String::from_utf8(flags.stdout).unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rw_registration.c");
    let output = Command::new("cc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(dest.join("libgstcsrwcontrol.so"))
        .arg(fixture)
        .args(cflags.split_whitespace())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

#[test]
fn rockchip_start_rejects_missing_board_factories_before_ready() {
    let dir = common::TestDir::new("missing-board-gst");
    let plugins = stock_plugins(&dir);
    build_rw_control(&plugins);
    let advertised = Command::new("gst-inspect-1.0")
        .args(["--exists", "mpph264enc"])
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", &plugins)
        .env("GST_REGISTRY_1_0", dir.path.join("wrong-provider.bin"))
        .status()
        .unwrap();
    assert!(
        advertised.success(),
        "the non-Rockchip factory must be visible"
    );
    let config =
        dir.write_config("[platform]\nhardware = \"rk3588\"\n[preview]\nenabled = false\n");
    let output = Command::new("timeout")
        .args(["--signal=KILL", "10", common::BIN, "run", "--config"])
        .arg(config)
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", plugins)
        .env("CERASTREAM_IPC_DIR", &dir.path)
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{log}");
    assert!(
        log.contains("missing or unusable GStreamer factories")
            && log.contains("mpph264enc")
            && log.contains("mppjpegdec")
            && log.contains("rgaconvert"),
        "{log}"
    );
    assert!(!common::control_socket(&dir).exists());
}
