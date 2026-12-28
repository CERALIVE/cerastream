use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustix::fs::{accessat, Access, AtFlags, CWD};
use rustix::process::Signal;

use super::child::OwnedChild;
use super::graph::Graph;

pub const BUDGET: Duration = Duration::from_secs(8);
const READER_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const PRIVATE_TEST_TIMEOUT: Duration = Duration::from_secs(100);
pub const WIREPLUMBER_CONFIG: &str = "/usr/share/wireplumber/wireplumber.conf";
pub const RESTART_SOURCE: &str = "cs-silent";
const COMPLETED: &str = "completed";

#[derive(Clone, Copy)]
pub enum Fixture {
    Clock { source_group: bool },
    Restart,
}

impl Fixture {
    fn source(self) -> &'static str {
        match self {
            Self::Clock { .. } => "cerastream-test-source",
            Self::Restart => RESTART_SOURCE,
        }
    }

    pub fn remote(self) -> &'static str {
        match self {
            Self::Clock { .. } => "pipewire-0",
            Self::Restart => "sidecar-test",
        }
    }

    fn missing_tool(self, path: &OsStr) -> Option<&'static str> {
        let tools: &[&str] = match self {
            Self::Clock { .. } => &[
                "pipewire",
                "wireplumber",
                "pw-dump",
                "pw-top",
                "pw-cli",
                "inotifywait",
                "timeout",
            ],
            Self::Restart => &[
                "pipewire",
                "wireplumber",
                "pw-dump",
                "pw-cli",
                "inotifywait",
                "timeout",
            ],
        };
        tools.iter().copied().find(|tool| {
            !std::env::split_paths(path).any(|directory| {
                let candidate = directory.join(tool);
                candidate.is_file()
                    && accessat(CWD, &candidate, Access::EXEC_OK, AtFlags::EACCESS).is_ok()
            })
        })
    }

    pub fn restart_available(path: &OsStr, wireplumber_config: &Path) -> bool {
        Self::Restart.missing_tool(path).is_none() && wireplumber_config.is_file()
    }
}

struct Process {
    child: OwnedChild,
    label: &'static str,
    readers: Vec<(&'static str, Receiver<()>)>,
}

impl Process {
    fn new(label: &'static str, command: &mut Command) -> Self {
        Self {
            child: OwnedChild::spawn(label, command),
            label,
            readers: Vec::new(),
        }
    }

    fn stop(self) {
        self.child.stop(Signal::KILL);
        let deadline = Instant::now() + READER_EXIT_TIMEOUT;
        for (stream, done) in self.readers {
            done.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|e| panic!(
                    "{} {stream} reader did not complete after child was killed and reaped (deadline {READER_EXIT_TIMEOUT:?}): {e}",
                    self.label
                ));
        }
    }
}

pub struct Session {
    pub graph: Graph,
    processes: Vec<Process>,
}

pub(super) fn reader_task(read: impl FnOnce() + Send + 'static) -> Receiver<()> {
    let (done, completed) = mpsc::sync_channel(1);
    thread::spawn(move || {
        read();
        let _ = done.send(());
    });
    completed
}

fn lines(input: impl Read + Send + 'static) -> (Receiver<String>, Receiver<()>) {
    let (send, receive) = mpsc::channel();
    let reader = reader_task(move || {
        for line in BufReader::new(input).lines() {
            if send.send(line.expect("event line")).is_err() {
                break;
            }
        }
    });
    (receive, reader)
}

fn await_line(events: &Receiver<String>, label: &str, matches: impl Fn(&str) -> bool) {
    let deadline = Instant::now() + BUDGET;
    loop {
        let remaining = deadline
            .checked_duration_since(Instant::now())
            .unwrap_or_else(|| panic!("{label} deadline {BUDGET:?} expired"));
        let event = events
            .recv_timeout(remaining)
            .unwrap_or_else(|e| panic!("{label} deadline {BUDGET:?}: {e}"));
        if matches(&event) {
            return;
        }
    }
}

impl Session {
    fn start(fixture: Fixture) -> Self {
        Self::start_with_source(fixture, fixture.source())
    }

    pub fn replace_clock_daemon(&mut self, source: Option<&str>) {
        self.finish();
        let config = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
        if let Some(name) = source {
            configure_clock(config.parent().unwrap(), false, name);
        } else {
            fs::write(
                config.join("pipewire/pipewire.conf.d/90-test-source.conf"),
                "",
            )
            .unwrap();
        }
        *self = Self::start_with_source(
            Fixture::Clock {
                source_group: false,
            },
            source.unwrap_or("Dummy-Driver"),
        );
    }

    fn start_with_source(fixture: Fixture, source: &str) -> Self {
        let runtime = std::env::var("PIPEWIRE_RUNTIME_DIR").unwrap();
        let mut watch = Process::new(
            "socket watcher",
            Command::new("inotifywait")
                .args(["-m", "-e", "create", "--format", "%f", &runtime])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let (ready, reader) = lines(watch.child.child_mut().stderr.take().unwrap());
        watch.readers.push(("stderr", reader));
        await_line(&ready, "inotify subscription", |line| {
            line.contains("Watches established")
        });
        let (created, reader) = lines(watch.child.child_mut().stdout.take().unwrap());
        watch.readers.push(("stdout", reader));
        let mut processes = vec![watch];
        let config_dir = PathBuf::from(std::env::var_os("XDG_CONFIG_HOME").unwrap());
        let mut daemon = Self::command("pipewire", &[]);
        if matches!(fixture, Fixture::Restart) {
            // The standalone fixture needs no vendor or machine drop-ins.
            daemon
                .env("PIPEWIRE_CONFIG_DIR", config_dir.join("pipewire"))
                .env("PIPEWIRE_CORE", fixture.remote());
        }
        processes.push(Process::new("pipewire", &mut daemon));
        await_line(&created, "private PipeWire socket creation", |line| {
            line == fixture.remote()
        });
        let mut observer = Self::spawn("pw-dump", &["-m", "-N"]);
        let (graph, reader) = Graph::observe(observer.child.child_mut().stdout.take().unwrap());
        observer.readers.push(("JSON", reader));
        processes.push(observer);
        // The engine's idle meter needs policy to link its stream to the source.
        processes.push(Self::spawn(
            "wireplumber",
            &["--profile", "cerastream-test"],
        ));
        let mut session = Self { graph, processes };
        session.graph.wait_ready(source);
        session
    }

    fn spawn(label: &'static str, args: &[&str]) -> Process {
        Process::new(label, &mut Self::command(label, args))
    }

    fn command(label: &str, args: &[&str]) -> Command {
        let log =
            PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap()).join(format!("{label}.log"));
        let mut command = Command::new(label);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(File::create(log).unwrap());
        command
    }

    pub fn finish(&mut self) {
        while let Some(process) = self.processes.pop() {
            process.stop();
        }
    }
}

struct TestDir(PathBuf);

impl Drop for TestDir {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).expect("remove private runtime and configuration");
        assert!(!self.0.exists());
        println!("CLEANUP removed {}", self.0.display());
    }
}

pub fn run(name: &str, fixture: Fixture, body: impl FnOnce(&mut Session)) {
    if std::env::var("CERASTREAM_RUN_REAL_PIPEWIRE").as_deref() != Ok("required") {
        eprintln!("SKIP {name}: set CERASTREAM_RUN_REAL_PIPEWIRE=required");
        return;
    }
    if std::env::var("CERASTREAM_PIPEWIRE_CHILD").as_deref() == Ok(name) {
        let mut session = Session::start(fixture);
        body(&mut session);
        session.finish();
        let state = PathBuf::from(std::env::var_os("XDG_STATE_HOME").unwrap());
        File::create(state.join(COMPLETED)).expect("record the completed private test");
        return;
    }
    if let Some(tool) = fixture.missing_tool(&std::env::var_os("PATH").unwrap_or_default()) {
        panic!("required tool {tool} missing or not executable on PATH");
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = TestDir(std::env::temp_dir().join(format!("pw-{}-{unique:x}", std::process::id())));
    fs::DirBuilder::new().mode(0o700).create(&root.0).unwrap();
    for path in [
        "runtime",
        "config/pipewire/pipewire.conf.d",
        "config/wireplumber/wireplumber.conf.d",
        "state",
        "cache",
    ] {
        fs::create_dir_all(root.0.join(path)).unwrap();
    }
    match fixture {
        Fixture::Clock { source_group } => configure_clock(&root.0, source_group, fixture.source()),
        Fixture::Restart => fs::write(
            root.0.join("config/pipewire/pipewire.conf"),
            include_str!("../../../../tests/fixtures/pipewire-sidecar.conf"),
        )
        .expect("write private cs-silent graph"),
    }
    configure_policy(&root.0);
    let mut command = Command::new("timeout");
    command
        .args(["--signal=KILL", "--verbose"])
        .arg(PRIVATE_TEST_TIMEOUT.as_secs().to_string())
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("CERASTREAM_PIPEWIRE_CHILD", name)
        .env("PIPEWIRE_RUNTIME_DIR", root.0.join("runtime"))
        .env("XDG_RUNTIME_DIR", root.0.join("runtime"))
        .env("PIPEWIRE_REMOTE", fixture.remote())
        .env("XDG_CONFIG_HOME", root.0.join("config"))
        .env("XDG_CONFIG_DIRS", root.0.join("config"))
        .env("XDG_STATE_HOME", root.0.join("state"))
        .env("XDG_CACHE_HOME", root.0.join("cache"))
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}/absent", root.0.display()),
        )
        .env(
            "DBUS_SYSTEM_BUS_ADDRESS",
            format!("unix:path={}/absent", root.0.display()),
        );
    for key in [
        "PIPEWIRE_CONFIG_DIR",
        "PIPEWIRE_CONFIG_PREFIX",
        "PIPEWIRE_CONFIG_NAME",
        "PIPEWIRE_NO_CONFIG",
        "WIREPLUMBER_CONFIG_DIR",
    ] {
        command.env_remove(key);
    }
    let status = command.status().expect("launch supervised private test");
    println!("PRIVATE_TEST_EXIT {name}: {status}");
    assert!(
        status.success(),
        "private test {name} failed (process-group deadline {PRIVATE_TEST_TIMEOUT:?}): {status}"
    );
    // The child also exits 0 when `--exact` matches no test.
    assert!(
        root.0.join("state").join(COMPLETED).is_file(),
        "private test {name} never ran: no test has that name"
    );
}

fn configure_clock(root: &Path, source_group: bool, source: &str) {
    fs::copy(
        "/usr/share/pipewire/pipewire.conf",
        root.join("config/pipewire/pipewire.conf"),
    )
    .unwrap();
    let rule = if source_group {
        "node.group = pipewire.dummy\npriority.driver = 0"
    } else {
        ""
    };
    fs::write(
        root.join("config/pipewire/pipewire.conf.d/90-test-source.conf"),
        format!(
            r#"
context.objects = [
  {{ factory = adapter
     args = {{
       factory.name = support.null-audio-sink
       node.name = {source}
       media.class = Audio/Source/Virtual
       audio.position = [ FL FR ]
       node.driver = true
       priority.driver = 2000
       {rule}
     }}
  }}
]
"#
        ),
    )
    .unwrap();
}

fn configure_policy(root: &Path) {
    fs::copy(
        WIREPLUMBER_CONFIG,
        root.join("config/wireplumber/wireplumber.conf"),
    )
    .expect("copy WirePlumber configuration for the private graph");
    fs::write(
        root.join("config/wireplumber/wireplumber.conf.d/90-test-policy.conf"),
        r#"
wireplumber.profiles = {
  cerastream-test = {
    inherits = [ policy ]
    support.dbus = disabled
    support.system-dbus = disabled
    hardware.audio = disabled
    hardware.bluetooth = disabled
    hardware.video-capture = disabled
  }
}
"#,
    )
    .unwrap();
}
