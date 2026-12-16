//! Initialize the engine from a private registry. The unrestricted registry
//! builder cannot see the stock V4L2 plugin; only the explicit load sees it.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::{
    fs::{symlink, MetadataExt, PermissionsExt},
    process::{CommandExt, ExitStatusExt},
};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use gst::prelude::*;
use gstreamer as gst;
use tempfile::TempDir;

mod seccomp;

const V4L2_FILE: &str = "libgstvideo4linux2.so";
const V4L2_NAME: &str = "video4linux2";
const BUILD_REGISTRY: &str = "--internal-build-gst-registry";

pub(crate) fn is_registry_builder() -> bool {
    env::args_os().nth(1).as_deref() == Some(OsStr::new(BUILD_REGISTRY))
}

/// Disable the only in-process scanner entry point before it can load a
/// module on fallback. The builder's successful exit also requires a cache.
pub(crate) fn build_registry() -> io::Result<()> {
    let guard = refuse_in_process_scan();
    gst::init().map_err(io::Error::other)?;
    gst::log::remove_log_function(guard);
    // A scanner failure may cause GStreamer to load in its caller instead.
    // This helper has no V4L2 plugin and is never restricted, but refuse its
    // output rather than let that fallback become normal engine startup.
    if gst::Registry::get()
        .plugins()
        .iter()
        .any(|p| p.filename().is_some() && p.is_loaded())
    {
        return Err(io::Error::other(
            "GStreamer fell back to in-process registry scanning",
        ));
    }
    Ok(())
}

fn refuse_in_process_scan() -> gst::log::DebugLogFunction {
    gst::log::add_log_function(|_, _, _, function, _, _, _| {
        if function.as_str() == "_priv_gst_plugin_load_file_for_registry" {
            cerastream_core::jlog!(Error, "GStreamer attempted an in-process registry scan");
            std::process::exit(1);
        }
    })
}

// systemd owns the service directory across startup and removes it at stop.
// Always create a new view: never adopt or sweep siblings after a crash.
fn plugin_view() -> io::Result<TempDir> {
    let parent = env::var_os("RUNTIME_DIRECTORY")
        .or_else(|| env::var_os("XDG_RUNTIME_DIR"))
        .or_else(|| env::var_os("HOME"))
        .ok_or_else(|| io::Error::other("no private GStreamer runtime directory"))?;
    let parent = Path::new(&parent).canonicalize()?;
    let uid = rustix::process::geteuid().as_raw();
    // Check from the root down so another account cannot replace a component.
    // A sticky ancestor protects the next owned entry, not the view parent itself.
    for path in parent.ancestors().collect::<Vec<_>>().into_iter().rev() {
        let meta = fs::symlink_metadata(path)?;
        let leaf = path == parent;
        if !meta.is_dir()
            || (meta.uid() != uid && (leaf || meta.uid() != 0))
            || (meta.mode() & 0o022 != 0 && (leaf || meta.mode() & 0o1000 == 0))
        {
            return Err(io::Error::other("unsafe GStreamer runtime directory"));
        }
    }
    tempfile::Builder::new()
        .prefix("cerastream-gst-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)
}

/// `run` calls this before starting engine workers or touching GStreamer. Keep the
/// private plugin view alive for lazy element loads and the encoder child.
pub(crate) fn initialize(platform: cerastream_hal::HardwareKind) -> io::Result<TempDir> {
    let view = plugin_view()?;
    let mut stock = None;
    let paths: Vec<_> = search_paths()
        .into_iter()
        .enumerate()
        .map(|(i, source)| {
            let dest = view.path().join(i.to_string());
            fs::create_dir(&dest)?;
            mirror_plugins(&source, &dest, &mut stock, 10)?;
            Ok(dest)
        })
        .collect::<io::Result<_>>()?;
    let paths = env::join_paths(paths).map_err(io::Error::other)?;
    let registry = view.path().join("registry.bin");
    let child = Command::new(env::current_exe()?)
        .arg(BUILD_REGISTRY)
        .env("GST_PLUGIN_PATH_1_0", "")
        .env("GST_PLUGIN_SYSTEM_PATH_1_0", paths)
        .env("GST_REGISTRY_1_0", &registry)
        .env("GST_REGISTRY_FORK", "yes")
        .env("GST_REGISTRY_UPDATE", "yes")
        .env_remove("GST_REGISTRY_DISABLE")
        .env("GST_DEBUG", "GST_PLUGIN_LOADING:5")
        // Keep the fallback detection hook, not a scanner trace on every boot.
        .env("GST_DEBUG_FILE", "/dev/null")
        .env_remove("GST_TRACERS")
        .stdin(Stdio::null())
        .process_group(0)
        .spawn()?;
    let status = wait_for_group(
        child,
        Duration::from_secs(10),
        "private GStreamer registry build",
    )?;
    if !status.success() || !registry.is_file() {
        let detail = status
            .signal()
            .map_or_else(|| status.to_string(), |sig| format!("signal {sig}"));
        return Err(io::Error::other(format!(
            "private GStreamer registry build failed: {detail}"
        )));
    }

    // An invalid cache makes even GST_REGISTRY_UPDATE=no fall back to a scan.
    // Empty both search lists so that fallback has no plugins to scan.
    // SAFETY: the builder has exited. The only other thread is run's shutdown
    // watcher, which waits for signals, sleeps and calls _exit without reading
    // the environment. Keep all environment readers (including native workers)
    // after these writes. The encoder probe inherits this registry unchanged.
    env::set_var("GST_PLUGIN_PATH_1_0", "");
    env::set_var("GST_PLUGIN_SYSTEM_PATH_1_0", "");
    env::set_var("GST_REGISTRY_1_0", registry);
    env::set_var("GST_REGISTRY_UPDATE", "no");
    gst::init().map_err(io::Error::other)?;
    verify_registry()?;
    if let Some(stock) = stock {
        load_stock(stock)?;
    }
    if platform == cerastream_hal::HardwareKind::Rk3588 {
        load_bounded(
            "Rockchip factory validation",
            Duration::from_secs(5),
            rockchip_factories,
        )?;
    }
    Ok(view)
}

/// Only for children started in their own process group.
pub(crate) fn wait_for_group(
    mut child: Child,
    bound: Duration,
    operation: &'static str,
) -> io::Result<ExitStatus> {
    let deadline = Instant::now() + bound;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let pid = i32::try_from(child.id()).map_err(io::Error::other)?;
            // SAFETY: this unreaped child owns the process group being signalled.
            if unsafe { libc::kill(-pid, libc::SIGKILL) } != 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error);
                }
            }
            // SIGKILL does not make a task parked in a kernel call reapable.
            let reap_deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if child.try_wait()?.is_some() || Instant::now() >= reap_deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            return Err(io::Error::new(ErrorKind::TimedOut, operation));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn rockchip_factories() -> io::Result<()> {
    let missing: Vec<_> = [
        ("mpph264enc", "rockchipmpp"),
        ("mpph265enc", "rockchipmpp"),
        ("mppvideodec", "rockchipmpp"),
        ("mppjpegdec", "rockchipmpp"),
        ("rgaconvert", "rockchiprga"),
        ("rgacompositor", "rockchiprga"),
        ("v4l2src", V4L2_NAME),
    ]
    .into_iter()
    .filter_map(|(factory, provider)| {
        let usable = gst::ElementFactory::find(factory)
            .and_then(|entry| entry.plugin())
            .is_some_and(|plugin| plugin.plugin_name() == provider)
            && gst::ElementFactory::make(factory).build().is_ok();
        (!usable).then_some(factory)
    })
    .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "Rockchip profile missing or unusable GStreamer factories: {}",
            missing.join(", ")
        )))
    }
}

fn load_bounded<T: Send + 'static>(
    name: &'static str,
    bound: Duration,
    load: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (done, result) = mpsc::sync_channel(1);
    let loader = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = done.send(load());
        })?;
    let value = result.recv_timeout(bound).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(ErrorKind::TimedOut, name),
        mpsc::RecvTimeoutError::Disconnected => io::Error::other(format!("{name} panicked")),
    })?;
    // Ownership of `load` ended before it sent the receipt. A timed out loader
    // is not joined: the daemon exits on this startup error, without READY.
    loader
        .join()
        .map_err(|_| io::Error::other(format!("{name} panicked")))?;
    value
}

fn verify_registry() -> io::Result<()> {
    if gst::ElementFactory::find("fakesink").is_none()
        || gst::Registry::get().find_plugin(V4L2_NAME).is_some()
    {
        return Err(io::Error::other(
            "private GStreamer registry failed validation",
        ));
    }
    Ok(())
}

fn search_paths() -> Vec<PathBuf> {
    let paths = |key: &str, legacy: &str| env::var_os(key).or_else(|| env::var_os(legacy));
    let mut result = paths("GST_PLUGIN_PATH_1_0", "GST_PLUGIN_PATH")
        .iter()
        .flat_map(env::split_paths)
        .filter(|p| !p.as_os_str().is_empty())
        .collect::<Vec<_>>();
    if let Some(system) = paths("GST_PLUGIN_SYSTEM_PATH_1_0", "GST_PLUGIN_SYSTEM_PATH") {
        result.extend(env::split_paths(&system).filter(|p| !p.as_os_str().is_empty()));
    } else {
        let home = env::var_os("XDG_DATA_HOME").or_else(|| {
            env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share").into())
        });
        if let Some(home) = home {
            result.push(PathBuf::from(home).join("gstreamer-1.0/plugins"));
        }
        result.push(PathBuf::from(env!("CERASTREAM_GST_PLUGINS_DIR")));
    }
    result
}

fn mirror_plugins(
    source: &Path,
    dest: &Path,
    stock: &mut Option<PathBuf>,
    depth: u8,
) -> io::Result<()> {
    let entries = match fs::read_dir(source) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let meta = match path.metadata() {
            Ok(meta) => meta,
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let target = dest.join(&name);
        if meta.is_dir() && depth > 0 {
            fs::create_dir(&target)?;
            mirror_plugins(&path, &target, stock, depth - 1)?;
        } else if meta.is_file() && path.extension() == Some(OsStr::new("so")) {
            let real = path.canonicalize()?;
            if name == V4L2_FILE || real.file_name() == Some(OsStr::new(V4L2_FILE)) {
                if stock.is_none() {
                    *stock = Some(real);
                }
            } else {
                symlink(real, target)?;
            }
        }
    }
    Ok(())
}

fn load_stock(path: PathBuf) -> io::Result<()> {
    let baseline = restrictions(Path::new("/proc/thread-self/status"))?;
    let (task, outcome) = load_bounded(
        "stock video4linux2 load",
        Duration::from_secs(5),
        move || {
            let task = Path::new("/proc").join(fs::read_link("/proc/thread-self")?);
            seccomp::install()?;
            Ok::<_, io::Error>((task, gst::Plugin::load_file(path).map_err(io::Error::other)))
        },
    )?;
    wait_for_loader_exit(&task)?;
    verify_threads(baseline)?;
    let plugin = outcome?;
    if plugin.plugin_name() != V4L2_NAME || gst::ElementFactory::find("v4l2src").is_none() {
        return Err(io::Error::other(
            "stock video4linux2 did not register v4l2src",
        ));
    }
    let provider = gst::DeviceProviderFactory::find("v4l2deviceprovider")
        .ok_or_else(|| io::Error::other("stock video4linux2 did not register its provider"))?;
    provider.set_rank(gst::Rank::NONE);
    Ok(())
}

fn wait_for_loader_exit(task: &Path) -> io::Result<()> {
    // pthread_join can return after clear_child_tid but before procfs
    // removes the exiting task. Wait only for the joined loader's exact TID.
    let deadline = Instant::now() + Duration::from_millis(250);
    while task.try_exists()? {
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "video4linux2 loader remained visible after join",
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

fn restrictions(task_status: &Path) -> io::Result<(u32, u32)> {
    let contents = fs::read_to_string(task_status)?;
    let read = |key: &str| {
        contents
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .and_then(|value| value.trim().parse().ok())
            .ok_or_else(|| io::Error::other(format!("missing {key} in {}", task_status.display())))
    };
    Ok((read("NoNewPrivs:")?, read("Seccomp_filters:")?))
}

fn verify_threads(baseline: (u32, u32)) -> io::Result<()> {
    for entry in fs::read_dir("/proc/self/task")? {
        let path = entry?.path().join("status");
        match restrictions(&path) {
            Ok(flags) if flags == baseline => (),
            Ok(_) => {
                return Err(io::Error::other(format!(
                    "GStreamer startup left a restricted engine thread: {}",
                    path.display()
                )));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => (),
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
