use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::graph::Graph;

pub const BUDGET: Duration = Duration::from_secs(8);

pub struct Process {
    child: Child,
    label: String,
    readers: Vec<JoinHandle<()>>,
    reaped: bool,
}

impl Process {
    fn new(label: &str, command: &mut Command) -> Self {
        Self {
            child: command
                .spawn()
                .unwrap_or_else(|e| panic!("start {label}: {e}")),
            label: label.into(),
            readers: Vec::new(),
            reaped: false,
        }
    }

    fn stop(&mut self) -> std::io::Result<()> {
        if self.reaped {
            return Ok(());
        }
        if self.child.try_wait()?.is_none() {
            self.child.kill()?;
        }
        let status = self.child.wait()?;
        self.reaped = true;
        for reader in self.readers.drain(..) {
            reader.join().expect("observer reader");
        }
        println!(
            "CLEANUP {} pid={} reaped status={status}",
            self.label,
            self.child.id()
        );
        Ok(())
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if let Err(error) = self.stop() {
            eprintln!("CLEANUP FAILED {}: {error}", self.label);
        }
    }
}

pub struct Session {
    pub graph: Graph,
    processes: Vec<Process>,
}

fn lines(input: impl Read + Send + 'static) -> (Receiver<String>, JoinHandle<()>) {
    let (send, receive) = mpsc::channel();
    let reader = thread::spawn(move || {
        for line in BufReader::new(input).lines() {
            if send.send(line.expect("event line")).is_err() {
                break;
            }
        }
    });
    (receive, reader)
}

impl Session {
    fn start() -> Self {
        let runtime = std::env::var("PIPEWIRE_RUNTIME_DIR").unwrap();
        let mut watch = Process::new(
            "socket watcher",
            Command::new("inotifywait")
                .args(["-m", "-e", "create", "--format", "%f", &runtime])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped()),
        );
        let (ready, reader) = lines(watch.child.stderr.take().unwrap());
        watch.readers.push(reader);
        loop {
            if ready
                .recv_timeout(BUDGET)
                .expect("inotify subscription")
                .contains("Watches established")
            {
                break;
            }
        }
        let (created, reader) = lines(watch.child.stdout.take().unwrap());
        watch.readers.push(reader);
        let mut processes = vec![watch];
        processes.push(Self::spawn("pipewire", &[]));
        loop {
            if created
                .recv_timeout(BUDGET)
                .expect("private socket appeared")
                == "pipewire-0"
            {
                break;
            }
        }
        let mut observer = Self::spawn("pw-dump", &["-m", "-N"]);
        let (graph, reader) = Graph::observe(observer.child.stdout.take().unwrap());
        observer.readers.push(reader);
        processes.push(observer);
        processes.push(Self::spawn(
            "wireplumber",
            &["--profile", "cerastream-test"],
        ));
        let mut session = Self { graph, processes };
        session.graph.wait_ready();
        session
    }

    fn spawn(label: &str, args: &[&str]) -> Process {
        let log =
            PathBuf::from(std::env::var("XDG_STATE_HOME").unwrap()).join(format!("{label}.log"));
        Process::new(
            label,
            Command::new(label)
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(File::create(log).unwrap()),
        )
    }

    fn finish(&mut self) {
        for process in self.processes.iter_mut().rev() {
            process.stop().expect("reap isolated process");
        }
        self.processes.clear();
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

pub fn run(name: &str, source_group: bool, body: impl FnOnce(&mut Session)) {
    if std::env::var("CERASTREAM_RUN_REAL_PIPEWIRE").as_deref() != Ok("required") {
        eprintln!("SKIP {name}: set CERASTREAM_RUN_REAL_PIPEWIRE=required");
        return;
    }
    if std::env::var("CERASTREAM_PIPEWIRE_CHILD").as_deref() == Ok(name) {
        let mut session = Session::start();
        body(&mut session);
        session.finish();
        return;
    }
    for tool in [
        "pipewire",
        "wireplumber",
        "pw-dump",
        "pw-top",
        "inotifywait",
        "timeout",
    ] {
        let present =
            std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).any(|directory| {
                fs::metadata(directory.join(tool)).is_ok_and(|metadata| {
                    metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
                })
            });
        assert!(
            present,
            "required tool {tool} missing or not executable on PATH"
        );
    }
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = TestDir(
        std::env::temp_dir().join(format!("cerastream-pw-{}-{unique}", std::process::id())),
    );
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
    fs::copy(
        "/usr/share/pipewire/pipewire.conf",
        root.0.join("config/pipewire/pipewire.conf"),
    )
    .unwrap();
    fs::copy(
        "/usr/share/wireplumber/wireplumber.conf",
        root.0.join("config/wireplumber/wireplumber.conf"),
    )
    .unwrap();
    let rule = if source_group {
        "node.group = pipewire.dummy\npriority.driver = 0"
    } else {
        ""
    };
    fs::write(
        root.0
            .join("config/pipewire/pipewire.conf.d/90-test-source.conf"),
        format!(
            r#"
context.objects = [
  {{ factory = adapter
     args = {{
       factory.name = support.null-audio-sink
       node.name = cerastream-test-source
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
    fs::write(
        root.0
            .join("config/wireplumber/wireplumber.conf.d/90-test-policy.conf"),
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
    let mut command = Command::new("timeout");
    command
        .args(["--signal=KILL", "40"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env("CERASTREAM_PIPEWIRE_CHILD", name)
        .env("PIPEWIRE_RUNTIME_DIR", root.0.join("runtime"))
        .env("XDG_RUNTIME_DIR", root.0.join("runtime"))
        .env("PIPEWIRE_REMOTE", "pipewire-0")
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
    let output = command.output().expect("bounded private test process");
    print!("{}", String::from_utf8_lossy(&output.stdout));
    eprint!("{}", String::from_utf8_lossy(&output.stderr));
    println!("PRIVATE_TEST_EXIT {name}: {}", output.status);
    assert!(
        output.status.success(),
        "private characterization {name} failed: {}",
        output.status
    );
}
