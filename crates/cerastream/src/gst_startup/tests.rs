use std::fs::OpenOptions;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use super::{restrictions, seccomp, verify_threads, wait_for_loader_exit, Path};

#[test]
fn stock_load_filter_denies_rw_and_cannot_spawn_a_pool_worker() {
    let scratch = tempfile::NamedTempFile::new().unwrap();
    let path = scratch.path().to_owned();
    thread::spawn(move || {
        seccomp::install().unwrap();
        assert_eq!(
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EACCES),
        );
        assert!(OpenOptions::new().read(true).open(&path).is_ok());
        assert_eq!(
            thread::Builder::new()
                .spawn(|| {})
                .unwrap_err()
                .raw_os_error(),
            Some(libc::EPERM),
        );
    })
    .join()
    .unwrap();
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(scratch.path())
        .unwrap();
}

#[test]
fn audit_refuses_a_live_thread_with_the_added_filter() {
    let baseline = restrictions(Path::new("/proc/thread-self/status")).unwrap();
    let (loaded, live) = mpsc::channel();
    let (stop, done) = mpsc::channel();
    let loader = thread::spawn(move || {
        let task = Path::new("/proc").join(std::fs::read_link("/proc/thread-self").unwrap());
        seccomp::install().unwrap();
        loaded.send(task).unwrap();
        done.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    let task = live.recv_timeout(Duration::from_secs(5)).unwrap();
    let refused = verify_threads(baseline);
    stop.send(()).unwrap();
    loader.join().unwrap();
    assert!(refused.is_err());
    wait_for_loader_exit(&task).unwrap();
    verify_threads(baseline).unwrap();
}
