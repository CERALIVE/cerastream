//! In-memory index over fixed-size on-disk segment files — the spool ring's
//! mechanics (append / drain / roll / evict). Budget and free-space policy live
//! one layer up in [`super::DiskSpool`]; this layer is pure file plumbing.
//!
//! Each record is a `u32`-LE length prefix followed by an encoded MPEG-TS chunk
//! or the unaccepted suffix of a partially sent live chunk.
//! Segments roll at a fixed size cap; the oldest is evicted first
//! (ring overwrite) when the budget layer asks for room.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

const LEN_PREFIX: u64 = 4;

struct Segment {
    seq: u64,
    path: PathBuf,
    bytes: u64,
    /// Record offsets following a RAM gap. Synthetic TS markers are wire
    /// overhead, not disk records, and must never evict a media record.
    gaps: VecDeque<u64>,
}

/// The first record is marked by the worker. After that, an unread
/// eviction needs its own marker, even across a slice or a failed send.
#[derive(PartialEq, Eq)]
enum DrainBoundary {
    BeforeFirst,
    Continuous,
    Gap,
}

/// FIFO ring of segment files: front is the drain head, back is the write tail.
/// `total_bytes` tracks bytes physically on disk (a drained record is freed only
/// when its whole sealed segment is deleted), so the budget layer bounds real
/// `/data` usage, not a logical undrained count.
pub(super) struct Ring {
    dir: PathBuf,
    segment_bytes: u64,
    segments: VecDeque<Segment>,
    total_bytes: u64,
    next_seq: u64,
    writer: Option<File>,
    read_offset: u64,
    reader: Option<(u64, File)>,
    boundary: DrainBoundary,
    /// Loss after all readable records, including any pending retry.
    pub(super) tail_gap: bool,
    /// The exclusive worker can have at most one partially sent record.
    /// Keep it independent of segment eviction while the link is down.
    pub(super) retry: Option<Vec<u8>>,
}

impl Ring {
    /// Open (and create) a ring rooted at `dir`, clearing any `.seg` files a
    /// previous session crashed and left behind — the spool is a live
    /// store-and-forward buffer, never a cross-restart archive.
    pub(super) fn open(dir: PathBuf, segment_bytes: u64) -> io::Result<Self> {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        // Tighten older installations before cleaning or writing any media.
        let directory = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(&dir)?;
        if directory.metadata()?.uid() != rustix::process::geteuid().as_raw() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "spool directory must belong to the engine user",
            ));
        }
        directory.set_permissions(fs::Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.extension().and_then(|e| e.to_str()) == Some("seg") {
                let _ = fs::remove_file(&path);
            }
        }
        Ok(Self {
            dir,
            segment_bytes: segment_bytes.max(LEN_PREFIX + 1),
            segments: VecDeque::new(),
            total_bytes: 0,
            next_seq: 0,
            writer: None,
            read_offset: 0,
            reader: None,
            boundary: DrainBoundary::BeforeFirst,
            tail_gap: false,
            retry: None,
        })
    }

    pub(super) fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub(super) fn gap_at_handover(&self) -> bool {
        // Only the front segment has a consumed prefix. The active file
        // still counts against the disk budget even after its last read.
        self.tail_gap || self.retry.is_some() || self.total_bytes > self.read_offset
    }

    pub(super) fn record_len(payload: &[u8]) -> u64 {
        LEN_PREFIX + payload.len() as u64
    }

    /// Append one chunk to the tail, rolling to a new segment file first when the
    /// active one reaches the size cap. The caller (budget layer) guarantees room.
    pub(super) fn append(&mut self, payload: &[u8], gap: bool) -> io::Result<()> {
        self.ensure_writer()?;
        let writer = self.writer.as_mut().ok_or_else(|| {
            io::Error::other("spool writer missing after successful initialization")
        })?;
        let len = u32::try_from(payload.len())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "spool chunk too large"))?;
        let segment = self.segments.back_mut().ok_or_else(|| {
            io::Error::other("active spool segment missing after writer initialization")
        })?;
        // A partial write advances the file cursor without committing the
        // record. Always restart at the indexed end, even if truncation fails.
        let offset = segment.bytes;
        let result = writer
            .write_all_at(&len.to_le_bytes(), offset)
            .and_then(|()| writer.write_all_at(payload, offset + LEN_PREFIX))
            .and_then(|()| writer.flush());
        if let Err(error) = result {
            writer.set_len(offset)?;
            return Err(error);
        }
        let added = Self::record_len(payload);
        if gap {
            segment.gaps.push_back(segment.bytes);
        }
        segment.bytes += added;
        self.total_bytes += added;
        Ok(())
    }

    fn ensure_writer(&mut self) -> io::Result<()> {
        let roll = match self.segments.back() {
            Some(seg) => self.writer.is_none() || seg.bytes >= self.segment_bytes,
            None => true,
        };
        if roll {
            self.writer = None;
            let seq = self.next_seq;
            self.next_seq += 1;
            let path = self.dir.join(format!("{seq:020}.seg"));
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            self.segments.push_back(Segment {
                seq,
                path,
                bytes: 0,
                gaps: VecDeque::new(),
            });
            self.writer = Some(file);
        }
        Ok(())
    }

    /// Pop the oldest still-undrained chunk (FIFO). `None` when the ring has
    /// caught up to the live writer or is empty.
    pub(super) fn drain(&mut self) -> io::Result<Option<(Vec<u8>, bool)>> {
        // A retry belongs to the preceding read. It must neither consume
        // a gap ahead of the next disk record nor end the current drain.
        if let Some(chunk) = self.retry.take() {
            return Ok(Some((chunk, true)));
        }
        while let Some(front) = self.segments.front() {
            let active = self.segments.len() == 1 && self.writer.is_some();
            if self.read_offset >= front.bytes {
                if active {
                    break;
                }
                self.delete_front();
                continue;
            }
            let offset = self.read_offset;
            let chunk = self.read_record(front.seq, &front.path.clone())?;
            let gaps = &mut self.segments[0].gaps;
            let gap = gaps.front() == Some(&offset);
            if gap {
                gaps.pop_front();
            }
            let after_eviction = self.boundary == DrainBoundary::Gap;
            self.boundary = DrainBoundary::Continuous;
            return Ok(Some((chunk, gap || after_eviction)));
        }
        self.boundary = DrainBoundary::BeforeFirst;
        Ok(None)
    }

    pub(super) fn discard(&mut self) {
        // A failed read abandons unread media. Preserve the boundary even
        // after the last segment is gone, until the worker hands it to RAM.
        self.tail_gap = true;
        self.retry = None;
        self.boundary = DrainBoundary::BeforeFirst;
        self.writer = None;
        self.reader = None;
        while !self.segments.is_empty() {
            self.delete_front();
        }
    }

    fn read_record(&mut self, seq: u64, path: &Path) -> io::Result<Vec<u8>> {
        if self.reader.as_ref().map(|(s, _)| *s) != Some(seq) {
            self.reader = Some((seq, File::open(path)?));
        }
        let (_, file) = self
            .reader
            .as_mut()
            .ok_or_else(|| io::Error::other("spool reader missing after successful file open"))?;
        file.seek(SeekFrom::Start(self.read_offset))?;
        let mut len_buf = [0u8; 4];
        file.read_exact(&mut len_buf)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        let mut payload = vec![0u8; len];
        file.read_exact(&mut payload)?;
        self.read_offset += LEN_PREFIX + len as u64;
        Ok(payload)
    }

    /// Drop the oldest segment to free room (ring overwrite). Returns `false`
    /// when the ring is already empty. Discards any undrained records in that
    /// segment — the oldest video is what a bounded ring sheds under pressure.
    pub(super) fn evict_oldest(&mut self) -> io::Result<bool> {
        let Some(front) = self.segments.front() else {
            return Ok(false);
        };
        if self.boundary != DrainBoundary::BeforeFirst && self.read_offset < front.bytes {
            self.boundary = DrainBoundary::Gap;
        }
        if self.segments.len() == 1 && self.writer.is_some() {
            self.writer = None;
        }
        self.delete_front();
        Ok(true)
    }

    fn delete_front(&mut self) {
        if let Some(seg) = self.segments.pop_front() {
            self.total_bytes = self.total_bytes.saturating_sub(seg.bytes);
            let _ = fs::remove_file(&seg.path);
            if self.reader.as_ref().map(|(s, _)| *s) == Some(seg.seq) {
                self.reader = None;
            }
            self.read_offset = 0;
        }
    }

    #[cfg(test)]
    pub(super) fn segment_count(&self) -> usize {
        self.segments.len()
    }
}

#[cfg(test)]
#[test]
fn interrupted_append_cannot_splice_the_next_record() {
    let dir = tempfile::tempdir().unwrap();
    let mut ring = Ring::open(dir.path().into(), 4096).unwrap();
    ring.append(b"older", false).unwrap();
    // State after a short write of a length and only part of its payload.
    let writer = ring.writer.as_mut().unwrap();
    writer.seek(SeekFrom::End(0)).unwrap();
    writer.write_all(&5u32.to_le_bytes()).unwrap();
    writer.write_all(b"bad").unwrap();
    ring.append(b"later", true).unwrap();
    assert_eq!(ring.drain().unwrap(), Some((b"older".to_vec(), false)));
    assert_eq!(ring.drain().unwrap(), Some((b"later".to_vec(), true)));
    assert_eq!(ring.drain().unwrap(), None);
}
