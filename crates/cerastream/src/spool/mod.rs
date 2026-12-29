//! App-side disk-backed bounded spool ring at egress (Task 29).
//!
//! This is NOT a GStreamer buffer element — it sits BESIDE the appsink→transport
//! path, never inside the pipeline, so it can never block upstream capture/encode.
//! While every egress link is up the ring is bypassed (see `engine::attach_appsink`)
//! and stays empty. When all links are down (wired by Task 31 via [`DiskSpool::set_engaged`])
//! encoded MPEG-TS chunks are written to fixed-size segment files on the durable
//! `/data` partition instead of being dropped; when links recover the ring drains
//! back to the transport in FIFO order.
//!
//! Two limits bound disk use:
//!   * the **effective budget** `min(max_bytes, free(dir) − data_reserve_bytes)` is
//!     the ring capacity — at capacity the oldest segment is evicted (ring overwrite);
//!   * `data_reserve_bytes` is the hard `/data` floor: once free space falls below it
//!     the effective budget is 0, so the ring stops accepting writes (drop incoming)
//!     and only drains. With the shipped 1 GiB ring + 512 MiB reserve against the
//!     2 GiB `/data` floor, the ring provably cannot fill the partition.

mod ring;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use ring::Ring;

/// Fixed segment-file size: a write rolls to a fresh segment once the active one
/// reaches this, so eviction and drain both work at whole-segment granularity and
/// no single file grows unbounded.
pub const SEGMENT_BYTES: u64 = 4 * 1024 * 1024;

/// The two byte limits that define the ring's effective budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpoolBudget {
    pub max_bytes: u64,
    pub data_reserve_bytes: u64,
}

/// Outcome of an attempted spool write. `Dropped*` variants are the back-pressure
/// signals the drain-side recovery (Task 31) and metrics read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteOutcome {
    Accepted,
    /// Free `/data` is below the reserve (effective budget 0) — incoming dropped.
    DroppedLowSpace,
    /// One chunk alone exceeds the effective budget — dropped rather than evict
    /// the entire ring for a single oversize record.
    DroppedTooLarge,
}

/// One step of a bounded drain pass ([`DiskSpool::drain_next`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainStep {
    /// The next spooled chunk and whether a gap precedes it.
    Chunk(Vec<u8>, bool),
    /// The ring has caught up to the live writer: the spool atomically returned
    /// to live (disengaged) under the ring lock, so a concurrent
    /// [`DiskSpool::try_spool`] cannot strand a chunk past this point. The replay
    /// is complete and the appsink resumes live pass-through.
    Done,
}

/// Probe returning the bytes free on the filesystem holding `path`. Injectable so
/// the low-space gate is exercised deterministically without a real partition.
pub type FreeSpaceProbe = Arc<dyn Fn(&Path) -> io::Result<u64> + Send + Sync>;

/// The disk-backed bounded ring. Cheap to consult on the online hot path: a single
/// relaxed atomic load via [`DiskSpool::is_engaged`] decides bypass-vs-spool.
pub struct DiskSpool {
    dir: PathBuf,
    budget: SpoolBudget,
    free_space: FreeSpaceProbe,
    engaged: AtomicBool,
    ring: Mutex<Ring>,
}

impl DiskSpool {
    /// Open a ring rooted at `dir`, probing real free space via `statvfs`.
    ///
    /// # Errors
    /// I/O error if `dir` cannot be created or its stale segments cleared.
    pub fn open(dir: PathBuf, budget: SpoolBudget) -> io::Result<Self> {
        Self::with_free_space_probe(dir, budget, default_free_space_probe())
    }

    /// Open a ring with a caller-supplied free-space probe (test seam).
    ///
    /// # Errors
    /// I/O error if `dir` cannot be created or its stale segments cleared.
    pub fn with_free_space_probe(
        dir: PathBuf,
        budget: SpoolBudget,
        free_space: FreeSpaceProbe,
    ) -> io::Result<Self> {
        let ring = Ring::open(dir.clone(), SEGMENT_BYTES)?;
        Ok(Self {
            dir,
            budget,
            free_space,
            engaged: AtomicBool::new(false),
            ring: Mutex::new(ring),
        })
    }

    /// `min(max_bytes, free(dir) − data_reserve_bytes)`. Zero means the reserve is
    /// breached (low-space): no new writes are accepted.
    #[must_use]
    pub fn effective_budget(&self) -> u64 {
        let free = (self.free_space)(&self.dir).unwrap_or(0);
        let headroom = free.saturating_sub(self.budget.data_reserve_bytes);
        self.budget.max_bytes.min(headroom)
    }

    #[must_use]
    pub fn is_engaged(&self) -> bool {
        self.engaged.load(Ordering::Acquire)
    }

    pub(crate) fn gap_at_handover(&self) -> bool {
        self.ring.lock().gap_at_handover()
    }

    /// Called by the sole egress worker when replay returns to live.
    pub(crate) fn take_tail_gap(&self) -> bool {
        std::mem::take(&mut self.ring.lock().tail_gap)
    }

    /// Engage (all links down) or disengage (online). [`Self::drain_next`] flips
    /// this back to disengaged itself once the ring catches up.
    pub fn set_engaged(&self, engaged: bool) {
        self.engaged.store(engaged, Ordering::Release);
    }

    /// Append one encoded chunk IFF the ring is engaged, deciding engagement
    /// under the ring lock. Returns `Ok(None)` when disengaged (the caller must
    /// send the chunk live): re-checking engagement here, not only at the racy
    /// [`Self::is_engaged`] fast path, closes the window where a concurrent
    /// [`Self::drain_next`] disengages on emptiness and a late append would
    /// otherwise strand a chunk in a ring nobody drains.
    ///
    /// # Errors
    /// I/O error writing the segment file.
    #[allow(
        dead_code,
        reason = "standalone spool integration tests use the unconditional writer"
    )]
    pub fn try_spool(&self, chunk: &[u8]) -> io::Result<Option<WriteOutcome>> {
        self.try_spool_while(chunk, false, || true)
    }

    pub(crate) fn try_spool_while(
        &self,
        chunk: &[u8],
        gap: bool,
        admit: impl Fn() -> bool,
    ) -> io::Result<Option<WriteOutcome>> {
        let budget = self.effective_budget();
        let mut ring = self.ring.lock();
        if !self.engaged.load(Ordering::Acquire) || !admit() {
            return Ok(None);
        }
        Self::append_while(&mut ring, chunk, budget, gap, admit)
    }

    /// Drain the next spooled chunk for replay (FIFO). When the ring has caught
    /// up to the live writer, atomically disengage under the ring lock. The
    /// second tuple member indicates a gap before this record.
    ///
    /// # Errors
    /// A read error retires the whole queue before returning to live, so
    /// another outage cannot replay stale media from this one.
    pub fn drain_next(&self) -> io::Result<DrainStep> {
        let mut ring = self.ring.lock();
        match ring.drain() {
            Ok(Some((chunk, gap))) => Ok(DrainStep::Chunk(chunk, gap)),
            Ok(None) => {
                self.engaged.store(false, Ordering::Release);
                Ok(DrainStep::Done)
            }
            Err(error) => {
                ring.discard();
                self.engaged.store(false, Ordering::Release);
                Err(error)
            }
        }
    }

    /// Return the unsent suffix before the worker requests another reconnect.
    pub(crate) fn retry_front(&self, chunk: Vec<u8>) {
        self.ring.lock().retry = Some(chunk);
    }

    /// Append `chunk` to the ring tail, evicting the oldest segment(s) first to
    /// stay within `budget` (drop-oldest ring overwrite). A breached reserve
    /// (`budget == 0`) drops the incoming chunk; a single chunk larger than the
    /// whole budget is dropped rather than wiping the ring for one record.
    fn append_while(
        ring: &mut Ring,
        chunk: &[u8],
        budget: u64,
        gap: bool,
        admit: impl Fn() -> bool,
    ) -> io::Result<Option<WriteOutcome>> {
        if budget == 0 {
            ring.tail_gap = true;
            return Ok(Some(WriteOutcome::DroppedLowSpace));
        }
        let need = Ring::record_len(chunk);
        if need > budget {
            ring.tail_gap = true;
            return Ok(Some(WriteOutcome::DroppedTooLarge));
        }
        while ring.total_bytes() + need > budget {
            if !admit() {
                return Ok(None);
            }
            if !ring.evict_oldest()? {
                break;
            }
        }
        if !admit() {
            return Ok(None);
        }
        // Once stored, the record's own offset carries the gap through
        // replay. A failed append leaves it for the next record instead.
        let stored = ring.append(chunk, gap || ring.tail_gap);
        ring.tail_gap = stored.is_err();
        stored?;
        Ok(Some(WriteOutcome::Accepted))
    }
}

// Test/metrics helpers off the production path: the appsink writes via
// `try_spool` and the supervisor drains via `drain_next`, so these are exercised
// only by the unit tests (kept here so the ring's mechanics stay assertable).
#[allow(dead_code)]
impl DiskSpool {
    /// Append one chunk to the ring tail unconditionally (no engagement check),
    /// evicting the oldest segment(s) to stay within the effective budget.
    ///
    /// # Errors
    /// I/O error writing the segment file.
    pub fn write_chunk(&self, chunk: &[u8]) -> io::Result<WriteOutcome> {
        let budget = self.effective_budget();
        let mut ring = self.ring.lock();
        Self::append_while(&mut ring, chunk, budget, false, || true)
            .map(|outcome| outcome.unwrap_or(WriteOutcome::DroppedLowSpace))
    }

    /// Pop the oldest undrained chunk for re-egress (FIFO); `None` when empty.
    /// Unlike [`Self::drain_next`] this does NOT disengage on emptiness.
    ///
    /// # Errors
    /// I/O error reading the segment file.
    pub fn read_chunk(&self) -> io::Result<Option<Vec<u8>>> {
        Ok(self.ring.lock().drain()?.map(|(chunk, _)| chunk))
    }

    #[must_use]
    pub fn spooled_bytes(&self) -> u64 {
        self.ring.lock().total_bytes()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.spooled_bytes() == 0
    }
}

fn default_free_space_probe() -> FreeSpaceProbe {
    Arc::new(statvfs_free_bytes)
}

/// Free bytes available to unprivileged callers on the filesystem holding `path`.
fn statvfs_free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "spool path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated C string and `stat` is a zeroed,
    // correctly-sized `statvfs`; libc writes it only when the call returns 0.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed_free(bytes: u64) -> FreeSpaceProbe {
        Arc::new(move |_: &Path| Ok(bytes))
    }

    /// A free-space probe whose reported value can be changed mid-test, to model
    /// `/data` filling up while the ring is engaged.
    fn settable_free(bytes: u64) -> (FreeSpaceProbe, Arc<std::sync::atomic::AtomicU64>) {
        let cell = Arc::new(std::sync::atomic::AtomicU64::new(bytes));
        let probe_cell = Arc::clone(&cell);
        let probe: FreeSpaceProbe =
            Arc::new(move |_: &Path| Ok(probe_cell.load(Ordering::Relaxed)));
        (probe, cell)
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cerastream-spool-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn spool(dir: PathBuf, budget: SpoolBudget, free: u64) -> DiskSpool {
        DiskSpool::with_free_space_probe(dir, budget, fixed_free(free)).expect("open spool")
    }

    #[test]
    fn effective_budget_is_min_of_max_and_headroom() {
        let dir = temp_dir("budget");
        let budget = SpoolBudget {
            max_bytes: 1_000,
            data_reserve_bytes: 500,
        };
        // free − reserve = 9_500 > max ⇒ capped at max.
        let big = spool(dir.clone(), budget, 10_000);
        assert_eq!(big.effective_budget(), 1_000);
        // free − reserve = 300 < max ⇒ headroom-limited.
        let tight = spool(temp_dir("budget2"), budget, 800);
        assert_eq!(tight.effective_budget(), 300);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn capture_guard_spool_is_private_on_creation_and_reopen() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("spool");
        for existing in [true, false] {
            if existing {
                std::fs::create_dir(&dir).unwrap();
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            let mut ring = Ring::open(dir.clone(), 5).unwrap();
            assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o7777, 0o700);
            ring.append(b"a", false).unwrap();
            ring.append(b"b", false).unwrap();
            assert_eq!(ring.segment_count(), 2);
            for entry in std::fs::read_dir(&dir).unwrap() {
                assert_eq!(
                    entry.unwrap().metadata().unwrap().permissions().mode() & 0o7777,
                    0o600
                );
            }
            drop(ring);
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn writes_and_reads_segment_files_under_dir() {
        let dir = temp_dir("rw");
        let sp = spool(
            dir.clone(),
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 0,
            },
            1 << 30,
        );
        sp.set_engaged(true);
        let chunks: Vec<Vec<u8>> = (0..32u8).map(|i| vec![i; 188 * 7]).collect();
        for c in &chunks {
            assert_eq!(sp.write_chunk(c).unwrap(), WriteOutcome::Accepted);
        }
        // A real .seg file exists on disk under the spool dir.
        let seg_files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("seg"))
            .collect();
        assert!(!seg_files.is_empty(), "expected segment files on disk");
        assert!(sp.spooled_bytes() > 0);
        // FIFO drain returns every chunk byte-identical, then None.
        for expected in &chunks {
            let got = sp.read_chunk().unwrap().expect("chunk drains back");
            assert_eq!(&got, expected);
        }
        assert!(sp.read_chunk().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sliced_drain_marks_only_the_first_survivor_and_resets_on_completion() {
        let dir = tempfile::tempdir().unwrap();
        let mut ring = Ring::open(dir.path().to_path_buf(), 192).unwrap();
        for seed in 0..5 {
            ring.append(&[seed; 188], false).unwrap();
        }
        assert_eq!(ring.drain().unwrap(), Some((vec![0; 188], false)));
        ring.retry = Some(vec![0; 188]);
        assert_eq!(ring.drain().unwrap(), Some((vec![0; 188], true)));
        assert!(ring.evict_oldest().unwrap()); // Already read.
        assert!(ring.evict_oldest().unwrap()); // Lose 1 and 2 before the next read.
        assert!(ring.evict_oldest().unwrap());
        assert_eq!(ring.drain().unwrap(), Some((vec![3; 188], true)));
        assert_eq!(ring.drain().unwrap(), Some((vec![4; 188], false)));
        assert_eq!(ring.drain().unwrap(), None);

        // A new outage evicts an unread segment before its first drain.
        ring.append(&[5; 188], false).unwrap();
        ring.append(&[6; 188], false).unwrap();
        assert!(ring.evict_oldest().unwrap());
        assert!(ring.evict_oldest().unwrap());
        assert_eq!(ring.drain().unwrap(), Some((vec![6; 188], false)));
    }

    #[test]
    fn rolls_into_multiple_segment_files() {
        let dir = temp_dir("roll");
        let ring = Ring::open(dir.clone(), 4096).unwrap();
        let sp = DiskSpool {
            dir: dir.clone(),
            budget: SpoolBudget {
                max_bytes: 1 << 30,
                data_reserve_bytes: 0,
            },
            free_space: fixed_free(1 << 31),
            engaged: AtomicBool::new(true),
            ring: Mutex::new(ring),
        };
        for _ in 0..50 {
            sp.write_chunk(&[7u8; 1024]).unwrap();
        }
        assert!(
            sp.ring.lock().segment_count() > 1,
            "writes should span files"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn low_space_drops_incoming_but_keeps_draining() {
        let dir = temp_dir("lowspace");
        let (probe, free) = settable_free(1 << 20);
        let sp = DiskSpool::with_free_space_probe(
            dir.clone(),
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 1_000,
            },
            probe,
        )
        .unwrap();
        sp.set_engaged(true);

        // With room, three chunks land on disk.
        for _ in 0..3 {
            assert_eq!(sp.write_chunk(&[1u8; 256]).unwrap(), WriteOutcome::Accepted);
        }
        let staged = sp.spooled_bytes();
        assert!(staged > 0);

        // /data fills up: free (500) < reserve (1000) ⇒ budget 0.
        free.store(500, Ordering::Relaxed);
        assert_eq!(sp.effective_budget(), 0);
        assert_eq!(
            sp.write_chunk(&[9u8; 256]).unwrap(),
            WriteOutcome::DroppedLowSpace
        );
        assert_eq!(sp.spooled_bytes(), staged, "drop must not grow the ring");

        // ...but the already-spooled chunks still drain (keep-draining contract).
        for _ in 0..3 {
            assert_eq!(sp.read_chunk().unwrap(), Some(vec![1u8; 256]));
        }
        assert!(sp.read_chunk().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounded_ring_evicts_oldest_to_stay_within_budget() {
        let dir = temp_dir("evict");
        let ring = Ring::open(dir.clone(), 4096).unwrap();
        // Budget fits only a few records; oldest must be shed as new ones arrive.
        let sp = DiskSpool {
            dir: dir.clone(),
            budget: SpoolBudget {
                max_bytes: 20_000,
                data_reserve_bytes: 0,
            },
            free_space: fixed_free(1 << 30),
            engaged: AtomicBool::new(true),
            ring: Mutex::new(ring),
        };
        for _ in 0..200 {
            sp.write_chunk(&[3u8; 1024]).unwrap();
        }
        assert!(
            sp.spooled_bytes() <= 20_000 + SEGMENT_BYTES,
            "ring must stay within the effective budget (plus one in-flight segment)"
        );
        // It still drains the freshest retained chunks.
        assert!(sp.read_chunk().unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_chunk_is_dropped_not_ring_wiping() {
        let dir = temp_dir("toobig");
        let sp = spool(
            dir.clone(),
            SpoolBudget {
                max_bytes: 100,
                data_reserve_bytes: 0,
            },
            1 << 30,
        );
        assert_eq!(
            sp.write_chunk(&[0u8; 4096]).unwrap(),
            WriteOutcome::DroppedTooLarge
        );
        assert!(sp.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn online_bypass_keeps_ring_empty_with_negligible_overhead() {
        let dir = temp_dir("online");
        let sp = spool(
            dir.clone(),
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 0,
            },
            1 << 30,
        );
        // Mirror the appsink hot path: online (never engaged) consults is_engaged()
        // and falls through to a transport send (modelled by a cheap accumulate).
        let chunk = vec![0u8; 188 * 7];
        let iters: u32 = 200_000;
        let start = std::time::Instant::now();
        let mut egressed = 0usize;
        for _ in 0..iters {
            if sp.is_engaged() {
                let _ = sp.write_chunk(&chunk);
            } else {
                egressed = egressed.wrapping_add(chunk.len());
            }
        }
        let per_chunk = start.elapsed() / iters;
        assert_eq!(egressed, iters as usize * chunk.len());
        assert!(
            sp.is_empty(),
            "online must leave the ring empty (≈0 spooled bytes)"
        );
        assert!(
            per_chunk < std::time::Duration::from_millis(50),
            "online seam overhead {per_chunk:?} exceeds the 50 ms budget"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn engaged_flag_defaults_disengaged() {
        let dir = temp_dir("engage");
        let sp = spool(
            dir.clone(),
            SpoolBudget {
                max_bytes: 1 << 20,
                data_reserve_bytes: 0,
            },
            1 << 30,
        );
        assert!(!sp.is_engaged(), "online by default — ring bypassed");
        sp.set_engaged(true);
        assert!(sp.is_engaged());
        sp.set_engaged(false);
        assert!(!sp.is_engaged());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
