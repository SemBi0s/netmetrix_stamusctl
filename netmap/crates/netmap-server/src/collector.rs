//! Tails Suricata's `eve.json` into the store (spec §5.1).
//!
//! [`Tailer`] hands out complete lines and the `(inode, offset)` checkpoint
//! that follows them. It survives rename rotation (ClearNDR renames
//! `eve.json` → `eve.json.1` → … `.3`, then runs `suricatasc -c
//! reopen-log-files`): the old descriptor is read until it is at EOF **and**
//! the path names another inode, then the next file is opened at offset 0,
//! and the old descriptor is still drained for a grace period. A file
//! shorter than the read position was truncated and is read again from 0.
//!
//! [`run_collector`] reads batches bounded in lines, bytes and time, parses
//! and aggregates them, and commits rows and checkpoint in one transaction,
//! so every line of the checkpointed files lands exactly once.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};
use chrono::{DateTime, Utc};
use tokio::sync::watch;
use tracing::{error, info, warn};

use netmap_types::BaselineSettings;

use crate::baseline::state::{BACKFILL_PENDING, BaselineDelta, BaselineState};
use crate::eve::{Event, parse_line_ts};
use crate::health::HealthCounters;
use crate::net::Networks;
use crate::rollup::Aggregator;
use crate::store::{Batch, Checkpoint, Store};

/// Rotated generations kept next to `eve.json` (`.1` newest … `.3` oldest).
const ROTATED: u32 = 3;
/// Bytes read from the file per `read` call.
const READ_SIZE: usize = 64 * 1024;
/// A line longer than this is skipped (and counted) instead of buffered.
const MAX_LINE: usize = 16 * 1024 * 1024;
/// Skip example recorded for such a line.
pub const LONG_LINE_EXAMPLE: &str = "ligne de plus de 16 Mio";
/// How long a rotated-away descriptor is still drained after it was last
/// seen growing.
const ROTATION_GRACE: Duration = Duration::from_secs(10);
/// Default byte budget of one batch (sum of line lengths).
pub const DEFAULT_BATCH_MAX_BYTES: usize = 32 * 1024 * 1024;
/// Environment variable overriding [`DEFAULT_BATCH_MAX_BYTES`].
pub const BATCH_MAX_BYTES_ENV: &str = "NETMAP_BATCH_MAX_BYTES";

/// Parses `NETMAP_BATCH_MAX_BYTES` (a byte count); unset or empty gives
/// [`DEFAULT_BATCH_MAX_BYTES`].
pub fn parse_batch_max_bytes(v: Option<&str>) -> anyhow::Result<usize> {
    match v.map(str::trim) {
        None | Some("") => Ok(DEFAULT_BATCH_MAX_BYTES),
        Some(s) => {
            let n: usize = s
                .parse()
                .with_context(|| format!("{BATCH_MAX_BYTES_ENV}={s:?} is not a byte count"))?;
            if n == 0 {
                bail!("{BATCH_MAX_BYTES_ENV} must be greater than 0");
            }
            Ok(n)
        }
    }
}

/// Where a [`Tailer`] starts reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartAt {
    /// After the last complete line of the current file.
    End,
    /// Offset 0 of the current file.
    Beginning,
    /// Where a previous run stopped. If the checkpointed inode is no longer
    /// `eve.json`, it is looked up among `eve.json.1` … `.3`, finished, and
    /// the newer files follow. If it is gone altogether, reading starts at
    /// the oldest surviving generation.
    Checkpoint(Checkpoint),
}

/// Complete lines (without `\n`) and the checkpoint just after the last one.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub lines: Vec<Vec<u8>>,
    pub checkpoint: Checkpoint,
    /// Lines longer than 16 MiB passed over (not in `lines`).
    pub oversized: u64,
    /// A line or byte limit stopped the read: more is available now.
    pub limited: bool,
}

/// Collects lines up to a line count and a byte budget. The first line
/// always fits, so a line larger than the whole budget still goes through
/// (alone) and can never stall the reader.
struct Out {
    lines: Vec<Vec<u8>>,
    bytes: usize,
    max_lines: usize,
    max_bytes: usize,
    oversized: u64,
}

impl Out {
    fn fits(&self, len: usize) -> bool {
        self.lines.len() < self.max_lines
            && (self.lines.is_empty() || self.bytes.saturating_add(len) <= self.max_bytes)
    }

    fn push(&mut self, line: Vec<u8>) {
        self.bytes += line.len();
        self.lines.push(line);
    }
}

/// A rotated-away descriptor still drained in case the writer flushes late.
struct Grace {
    file: File,
    /// Bytes read from it not yet handed out.
    buf: Vec<u8>,
    /// Leading bytes of `buf` known to contain no `\n`.
    scanned: usize,
    /// Inside an over-long line (carried over from the tail at rotation).
    long_line: bool,
    last_data: Instant,
    warned: bool,
}

impl Grace {
    /// Moves complete lines from `buf` to `out`; returns whether `out`'s
    /// limits stopped it. An unterminated tail longer than [`MAX_LINE`]
    /// becomes an over-long line, dropped until its `\n`.
    fn take_lines(&mut self, out: &mut Out) -> bool {
        let mut start = 0;
        let mut scan = self.scanned;
        let mut limited = false;
        loop {
            let Some(i) = self.buf[scan..].iter().position(|&b| b == b'\n') else {
                scan = self.buf.len();
                break;
            };
            let end = scan + i;
            if self.long_line {
                self.long_line = false;
                out.oversized += 1;
            } else if out.fits(end - start) {
                out.push(self.buf[start..end].to_vec());
            } else {
                limited = true;
                scan = start;
                break;
            }
            start = end + 1;
            scan = start;
        }
        if out.lines.len() >= out.max_lines {
            limited = true;
        }
        self.buf.drain(..start);
        self.scanned = scan - start;
        // Only an unterminated tail is left when not limited.
        if !limited && (self.long_line || self.buf.len() > MAX_LINE) {
            self.long_line = true;
            self.buf.clear();
            self.scanned = 0;
        }
        limited
    }
}

pub struct Tailer {
    /// The configured `eve.json` path.
    path: PathBuf,
    /// Checkpoint key: always the configured path, whichever file is read.
    key: String,
    file: File,
    inode: u64,
    /// End of the last line handed out (the checkpoint offset).
    offset: u64,
    /// Position of the descriptor: `offset` plus bytes buffered or dropped.
    read_pos: u64,
    /// Bytes read past the last line handed out.
    buf: Vec<u8>,
    /// Leading bytes of `buf` known to contain no `\n`.
    scanned: usize,
    /// Inside an over-long line, dropping bytes until its `\n`.
    long_line: bool,
    present: bool,
    /// Files to read after the current one, oldest first, recorded by inode
    /// when opening for back-fill or a resume into a rotated file, so a
    /// rotation happening meanwhile cannot make us skip a generation.
    chain: VecDeque<u64>,
    grace: Option<Grace>,
    grace_period: Duration,
}

impl Tailer {
    pub fn open(path: &Path, start: StartAt) -> io::Result<Tailer> {
        match start {
            StartAt::Beginning => Tailer::with_file(path, File::open(path)?, 0, VecDeque::new()),
            StartAt::End => {
                let file = File::open(path)?;
                let end = last_line_end(&file)?;
                Tailer::with_file(path, file, end, VecDeque::new())
            }
            StartAt::Checkpoint(cp) => {
                match File::open(path) {
                    Ok(f) if f.metadata()?.ino() == cp.inode => {
                        let offset = resume_offset(path, &f, cp.offset)?;
                        return Tailer::with_file(path, f, offset, VecDeque::new());
                    }
                    Ok(_) => {}
                    Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e),
                }
                for k in 1..=ROTATED {
                    let p = rotated(path, k);
                    if let Ok(f) = File::open(&p)
                        && f.metadata()?.ino() == cp.inode
                    {
                        info!(file = %p.display(), offset = cp.offset,
                              "eve.json rotated while stopped; finishing the rotated file first");
                        let offset = resume_offset(path, &f, cp.offset)?;
                        return Tailer::with_file(path, f, offset, chain_after(path, k));
                    }
                }
                // Rotated past `.3` while stopped (or deleted): its unread
                // lines are lost, but every surviving generation is newer
                // than it, so read them all, oldest first.
                warn!(path = %path.display(), inode = cp.inode,
                      "checkpointed eve.json is gone (rotated past .{ROTATED} while stopped?); \
                       its unread lines are lost; resuming from the oldest remaining \
                       generation");
                Tailer::open_backfill(path)
            }
        }
    }

    /// Back-fill: starts at the oldest of `eve.json.3` … `.1` that exists,
    /// then reads the newer ones and `eve.json`, as they were at open time.
    pub fn open_backfill(path: &Path) -> io::Result<Tailer> {
        for k in (1..=ROTATED).rev() {
            match File::open(rotated(path, k)) {
                Ok(f) => return Tailer::with_file(path, f, 0, chain_after(path, k)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Tailer::open(path, StartAt::Beginning)
    }

    fn with_file(
        path: &Path,
        mut file: File,
        offset: u64,
        chain: VecDeque<u64>,
    ) -> io::Result<Tailer> {
        let meta = file.metadata()?;
        let offset = if meta.len() < offset {
            warn!(path = %path.display(), offset, len = meta.len(),
                  "file shorter than the checkpoint (truncated); reading from 0");
            0
        } else {
            offset
        };
        file.seek(SeekFrom::Start(offset))?;
        Ok(Tailer {
            path: path.to_path_buf(),
            key: path.to_string_lossy().into_owned(),
            file,
            inode: meta.ino(),
            offset,
            read_pos: offset,
            buf: Vec::new(),
            scanned: 0,
            long_line: false,
            present: path.exists(),
            chain,
            grace: None,
            grace_period: ROTATION_GRACE,
        })
    }

    /// How long a rotated-away file is still drained once idle (10 s).
    pub fn set_rotation_grace(&mut self, d: Duration) {
        self.grace_period = d;
    }

    /// The checkpoint just after the last line handed out.
    pub fn checkpoint(&self) -> Checkpoint {
        Checkpoint {
            path: self.key.clone(),
            inode: self.inode,
            offset: self.offset,
        }
    }

    /// Whether the configured path existed at the last check (it is briefly
    /// absent between a rotation's rename and Suricata's reopen).
    pub fn path_present(&self) -> bool {
        self.present
    }

    /// Complete lines available now: at most `max_lines`, and at most
    /// `max_bytes` of line bytes, except that a first line larger than
    /// `max_bytes` is returned alone. A trailing line without `\n` is held
    /// back until completed (or, once its file is rotated away, until the
    /// rotation grace ends, when it is handed out as is).
    pub fn read_available(&mut self, max_lines: usize, max_bytes: usize) -> io::Result<Chunk> {
        let mut out = Out {
            lines: Vec::new(),
            bytes: 0,
            max_lines,
            max_bytes,
            oversized: 0,
        };
        let mut limited = self.drain_grace(&mut out);
        // Truncation in place is detected when the file is now shorter than
        // what we read. `copytruncate` rotation is NOT supported: lines
        // written between its copy and its truncation are lost, and a file
        // that grows past our offset again before we look goes unnoticed.
        // ClearNDR rotates by rename.
        if self.file.metadata()?.len() < self.read_pos {
            warn!(path = %self.path.display(), offset = self.read_pos,
                  "eve.json truncated; reading from 0");
            self.restart_at_zero()?;
        }
        loop {
            if self.take_lines(&mut out) {
                limited = true;
                break;
            }
            if self.fill()? > 0 {
                continue;
            }
            if !self.rotate_if_done(&mut out)? {
                break;
            }
        }
        Ok(Chunk {
            lines: out.lines,
            checkpoint: self.checkpoint(),
            oversized: out.oversized,
            limited,
        })
    }

    fn restart_at_zero(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.offset = 0;
        self.read_pos = 0;
        self.buf.clear();
        self.scanned = 0;
        self.long_line = false;
        Ok(())
    }

    /// Reads once into `buf`; returns the byte count (0 at EOF).
    fn fill(&mut self) -> io::Result<usize> {
        let n = read_into(&mut self.file, &mut self.buf)?;
        self.read_pos += n as u64;
        Ok(n)
    }

    /// Moves complete lines from `buf` to `out`. Returns whether `out`'s
    /// limits stopped it.
    fn take_lines(&mut self, out: &mut Out) -> bool {
        let mut start = 0;
        let mut scan = self.scanned;
        let mut limited = false;
        loop {
            let Some(i) = self.buf[scan..].iter().position(|&b| b == b'\n') else {
                scan = self.buf.len();
                break;
            };
            let end = scan + i;
            if self.long_line {
                // The end of an over-long line: counted, not handed out.
                self.long_line = false;
                out.oversized += 1;
            } else if out.fits(end - start) {
                out.push(self.buf[start..end].to_vec());
            } else {
                limited = true;
                scan = start;
                break;
            }
            start = end + 1;
            scan = start;
        }
        if out.lines.len() >= out.max_lines {
            limited = true;
        }
        if start > 0 {
            // `buf` now starts right after the last line consumed.
            self.offset = self.read_pos - (self.buf.len() - start) as u64;
            self.buf.drain(..start);
        }
        self.scanned = scan - start;
        if self.long_line {
            // Still inside an over-long line: drop what arrived of it.
            self.buf.clear();
            self.scanned = 0;
        } else if self.buf.len() > MAX_LINE && self.scanned == self.buf.len() {
            warn!(path = %self.path.display(), offset = self.offset,
                  "line longer than {MAX_LINE} bytes; skipping it");
            self.long_line = true;
            self.buf.clear();
            self.scanned = 0;
        }
        limited
    }

    /// At EOF: if the path now names another file, finishes the old one and
    /// switches to the next file. Returns whether it switched (or found more
    /// data in the old file).
    ///
    /// Deployment assumption: a new `eve.json` appears when Suricata reopens
    /// its logs after ClearNDR's rename, so once the path names another inode
    /// the writer has moved on and the old file is complete. If something
    /// else creates the file first (logrotate's `create`), the writer may
    /// still append to the old file for a moment: the old descriptor is
    /// kept and drained until it has been idle for the grace period
    /// ([`Tailer::set_rotation_grace`], 10 s). Lines found there are handed
    /// out with the new file's checkpoint, so a crash during the grace
    /// period can lose them.
    fn rotate_if_done(&mut self, out: &mut Out) -> io::Result<bool> {
        let ino = match std::fs::metadata(&self.path) {
            Ok(m) => m.ino(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Renamed, not yet reopened: the writer may still append.
                self.present = false;
                return Ok(false);
            }
            Err(e) => return Err(e),
        };
        self.present = true;
        if ino == self.inode {
            return Ok(false);
        }
        // Read what the writer put in the old file before the switch.
        if self.fill()? > 0 {
            return Ok(true);
        }
        let (next, file) = self.next_file()?;
        let inode = file.metadata()?.ino();
        info!(file = %next.display(), inode, "eve.json rotated; following the new file");
        // A previous grace (two rotations within the grace period) ends now.
        self.end_grace(out, true);
        // The old file's unread tail (and whether it is an over-long line)
        // moves to the grace: it may still be completed there.
        let old = std::mem::replace(&mut self.file, file);
        self.grace = Some(Grace {
            file: old,
            buf: std::mem::take(&mut self.buf),
            scanned: 0,
            long_line: self.long_line,
            last_data: Instant::now(),
            warned: false,
        });
        self.inode = inode;
        self.restart_at_zero()?;
        Ok(true)
    }

    /// Drains the rotated-away descriptor, ending the grace once it has been
    /// idle for the grace period. Returns whether `out`'s limits stopped it.
    ///
    /// Like the main loop, complete lines are handed out before anything
    /// more is read, so the buffer only ever holds handed-out-able lines
    /// from one read plus an unterminated tail of at most [`MAX_LINE`].
    fn drain_grace(&mut self, out: &mut Out) -> bool {
        let Some(g) = self.grace.as_mut() else {
            return false;
        };
        let mut got = 0;
        let mut limited = false;
        let mut failed = false;
        loop {
            if g.take_lines(out) {
                limited = true;
                break;
            }
            match read_into(&mut g.file, &mut g.buf) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) => {
                    warn!("reading the rotated eve.json failed: {e}; closing it");
                    failed = true;
                    break;
                }
            }
        }
        if got > 0 {
            g.last_data = Instant::now();
            if !g.warned {
                warn!("the writer still appends to the rotated eve.json; draining it");
                g.warned = true;
            }
        }
        let idle = got == 0 && g.last_data.elapsed() >= self.grace_period;
        if failed {
            // Complete lines are already in `out`; hand out the tail too.
            self.end_grace(out, true);
        } else if idle && !limited {
            self.end_grace(out, false);
        }
        limited
    }

    /// Closes the rotated-away descriptor, handing out its unfinished last
    /// line (it will never be completed), or counting it if over-long.
    /// Unless `force`, waits for room in `out`.
    fn end_grace(&mut self, out: &mut Out, force: bool) {
        let Some(g) = self.grace.as_mut() else {
            return;
        };
        if g.long_line {
            out.oversized += 1;
        } else if !g.buf.is_empty() {
            if !force && !out.fits(g.buf.len()) {
                return;
            }
            out.push(std::mem::take(&mut g.buf));
        }
        self.grace = None;
    }

    /// The file written after the current one: the next one recorded at open
    /// (wherever it moved since), else the next newer rotated generation
    /// (when several rotations were missed), else `eve.json`.
    fn next_file(&mut self) -> io::Result<(PathBuf, File)> {
        while let Some(want) = self.chain.pop_front() {
            if let Some(found) = find_inode(&self.path, want) {
                return Ok(found);
            }
            warn!(
                inode = want,
                "a rotated eve.json waiting to be read is gone; skipping it"
            );
        }
        let current = (1..=ROTATED).find(|&k| ino_of(&rotated(&self.path, k)) == Some(self.inode));
        if let Some(k) = current {
            for newer in (1..k).rev() {
                let p = rotated(&self.path, newer);
                if let Ok(f) = File::open(&p) {
                    return Ok((p, f));
                }
            }
        }
        Ok((self.path.clone(), File::open(&self.path)?))
    }
}

/// Appends one `read` worth of bytes to `buf`; returns the count.
fn read_into(file: &mut File, buf: &mut Vec<u8>) -> io::Result<usize> {
    let start = buf.len();
    buf.resize(start + READ_SIZE, 0);
    let r = loop {
        match file.read(&mut buf[start..]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            r => break r,
        }
    };
    buf.truncate(start + *r.as_ref().unwrap_or(&0));
    r
}

fn rotated(path: &Path, k: u32) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{k}"));
    PathBuf::from(s)
}

fn ino_of(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.ino())
}

/// Inodes of the files newer than `path.k`, oldest first, `eve.json` last.
fn chain_after(path: &Path, k: u32) -> VecDeque<u64> {
    (1..k)
        .rev()
        .map(|j| rotated(path, j))
        .chain([path.to_path_buf()])
        .filter_map(|p| ino_of(&p))
        .collect()
}

/// The file among `eve.json` and its rotated generations with inode `want`.
fn find_inode(path: &Path, want: u64) -> Option<(PathBuf, File)> {
    std::iter::once(path.to_path_buf())
        .chain((1..=ROTATED).map(|k| rotated(path, k)))
        .find_map(|p| {
            let f = File::open(&p).ok()?;
            (f.metadata().ok()?.ino() == want).then_some((p, f))
        })
}

/// A checkpoint offset always follows a `\n`. If the byte before it is
/// something else, the inode was reused by another file: read it from 0.
fn resume_offset(path: &Path, file: &File, offset: u64) -> io::Result<u64> {
    if offset == 0 || file.metadata()?.len() < offset {
        // Shorter files are handled as truncated by `with_file`.
        return Ok(offset);
    }
    let mut b = [0u8];
    file.read_exact_at(&mut b, offset - 1)?;
    if b[0] == b'\n' {
        Ok(offset)
    } else {
        warn!(path = %path.display(), offset,
              "checkpoint is not at a line boundary (inode reused by another file?); \
               reading it from 0");
        Ok(0)
    }
}

/// Offset just after the last `\n` of `file` (0 if it has none), so a line
/// being written is later read whole instead of as a fragment.
fn last_line_end(file: &File) -> io::Result<u64> {
    let mut end = file.metadata()?.len();
    let mut block = vec![0u8; READ_SIZE];
    while end > 0 {
        let start = end.saturating_sub(READ_SIZE as u64);
        let b = &mut block[..(end - start) as usize];
        file.read_exact_at(b, start)?;
        if let Some(i) = b.iter().rposition(|&c| c == b'\n') {
            return Ok(start + i as u64 + 1);
        }
        end = start;
    }
    Ok(0)
}

// ------------------------------------------------------------- Collector

#[derive(Clone)]
pub struct CollectorConfig {
    pub eve_path: PathBuf,
    /// Sensor whose events form dataset `live` (`NETMAP_LIVE_SENSOR`).
    pub live_sensor: String,
    pub networks: Arc<Networks>,
    /// `None`: resume from the store's checkpoint; without one (first
    /// start), start at the end of `eve.json`, or back-fill if `backfill`.
    pub start: Option<StartAt>,
    /// `NETMAP_BACKFILL`: on first start, read `eve.json.3` … `eve.json`.
    pub backfill: bool,
    /// Most lines per batch (10 000).
    pub batch_lines: usize,
    /// `NETMAP_BATCH_MAX_BYTES`: most line bytes per batch (32 MiB). A single
    /// line larger than it forms a batch alone.
    pub batch_max_bytes: usize,
    /// Longest time spent filling a batch (1 s).
    pub batch_time: Duration,
    /// Pause when there is nothing to read (250 ms).
    pub idle_sleep: Duration,
    /// Retry period while `eve.json` is missing or after an error (2 s).
    pub missing_retry: Duration,
    /// When it turns `true`, the collector returns after the batch in
    /// progress is committed.
    pub stop: Option<watch::Receiver<bool>>,
    /// Baseline settings, shared with the API (built-in defaults if unset).
    /// Read by the observer thread while the store lock is held: writers
    /// must not hold its write side while taking the store lock (see
    /// `AppState::baseline_settings`).
    pub baseline_settings: Arc<RwLock<BaselineSettings>>,
    /// How often logged alert occurrences are folded into `baseline_alerts`
    /// (`ALERT_FOLD_EVERY`, 30 s).
    pub alert_fold_every: chrono::Duration,
    /// Test hook: when set to `n > 0`, the `n`-th read of `eve.json` from
    /// now fails (an I/O error, as a real one is handled).
    #[doc(hidden)]
    pub fail_read_at: Arc<AtomicU64>,
}

impl CollectorConfig {
    pub fn new(eve_path: PathBuf, live_sensor: String, networks: Arc<Networks>) -> Self {
        CollectorConfig {
            eve_path,
            live_sensor,
            networks,
            start: None,
            backfill: false,
            batch_lines: 10_000,
            batch_max_bytes: DEFAULT_BATCH_MAX_BYTES,
            batch_time: Duration::from_secs(1),
            idle_sleep: Duration::from_millis(250),
            missing_retry: Duration::from_secs(2),
            stop: None,
            baseline_settings: Arc::new(RwLock::new(crate::baseline::settings::builtin())),
            alert_fold_every: crate::baseline::state::ALERT_FOLD_EVERY,
            fail_read_at: Arc::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Plan {
    Start(StartAt),
    Backfill,
}

enum Tick {
    /// Lines were committed: read again at once.
    Busy,
    /// Nothing new.
    Idle,
    /// `eve.json` missing, or an error: wait `missing_retry`.
    Retry,
}

/// Everything immutable a tick needs.
struct Shared {
    path: PathBuf,
    live_sensor: String,
    batch_lines: usize,
    batch_max_bytes: usize,
    batch_time: Duration,
    store: Arc<Mutex<Store>>,
    health: Arc<HealthCounters>,
    networks: Arc<Networks>,
    baseline_settings: Arc<RwLock<BaselineSettings>>,
    alert_fold_every: chrono::Duration,
    fail_read_at: Arc<AtomicU64>,
}

/// Collector state, moved into each blocking tick and back.
struct State {
    tailer: Option<Tailer>,
    plan: Plan,
    /// The checkpoint the store holds.
    committed: Option<Checkpoint>,
    /// A batch whose commit failed (with its newest live timestamp),
    /// retried before reading further.
    pending: Option<(Batch, Option<DateTime<Utc>>)>,
    agg: Aggregator,
    /// Novelty state, loaded from the store (again after a restart, so keys
    /// of a batch that never committed are observed again). `None` until a
    /// load succeeds: nothing is observed meanwhile.
    baseline: Option<BaselineState>,
    /// A first back-fill has not reached the end of `eve.json` yet: flows
    /// are only learned (§6.2). Set by a fresh `Plan::Backfill` or by the
    /// stored `BACKFILL_PENDING` flag (a restart mid back-fill), never
    /// derived from `plan` (a reopen at the checkpoint keeps it).
    learn_only: bool,
    /// `BACKFILL_PENDING` is committed in the store.
    backfill_marked: bool,
    /// When [`prepare_baseline`] last took the store lock.
    seed_checked: Option<Instant>,
    /// Last open error logged, to log each distinct one once.
    open_err: Option<String>,
    /// Whether `eve.json` was missing at the last transition recorded in
    /// `baseline_eve_missing` (`None`: nothing recorded by this run yet).
    eve_missing: Option<bool>,
}

/// Tails `cfg.eve_path` into `store` until `cfg.stop` turns `true`. File
/// I/O, parsing, aggregation and DuckDB writes run on the blocking pool.
pub async fn run_collector(
    cfg: CollectorConfig,
    store: Arc<Mutex<Store>>,
    health: Arc<HealthCounters>,
) {
    let sh = Arc::new(Shared {
        path: cfg.eve_path.clone(),
        live_sensor: cfg.live_sensor.clone(),
        batch_lines: cfg.batch_lines.max(1),
        batch_max_bytes: cfg.batch_max_bytes.max(1),
        batch_time: cfg.batch_time,
        store,
        health,
        networks: cfg.networks.clone(),
        baseline_settings: cfg.baseline_settings.clone(),
        alert_fold_every: cfg.alert_fold_every,
        fail_read_at: cfg.fail_read_at.clone(),
    });
    let mut stop = cfg.stop.clone();
    let mut start = cfg.start.clone();
    'restart: loop {
        let mut st = initial_state(&cfg, &sh, start.take()).await;
        loop {
            let s = sh.clone();
            let (back, tick) = match tokio::task::spawn_blocking(move || {
                let t = tick(&mut st, &s);
                (st, t)
            })
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    // A panic in a tick: start over from the stored checkpoint.
                    error!("collector tick failed: {e}; restarting from the checkpoint");
                    if sleep_or_stop(&mut stop, cfg.missing_retry).await {
                        return;
                    }
                    continue 'restart;
                }
            };
            st = back;
            if stop_requested(&stop) {
                return;
            }
            let pause = match tick {
                Tick::Busy => continue,
                Tick::Idle => cfg.idle_sleep,
                Tick::Retry => cfg.missing_retry,
            };
            if sleep_or_stop(&mut stop, pause).await {
                return;
            }
        }
    }
}

/// Where to start: `start` if given, else the stored checkpoint, else the
/// end of the file (or back-fill).
async fn initial_state(cfg: &CollectorConfig, sh: &Arc<Shared>, start: Option<StartAt>) -> State {
    let s = sh.clone();
    let (committed, backfill_marked) = tokio::task::spawn_blocking(move || {
        let store = lock(&s.store);
        let cp = store.checkpoint(&s.path.to_string_lossy())?;
        let pending = crate::baseline::store::meta_get(store.writer(), BACKFILL_PENDING)?;
        anyhow::Ok((cp, pending.is_some()))
    })
    .await
    .map_err(anyhow::Error::from)
    .and_then(|r| r)
    .unwrap_or_else(|e| {
        error!("reading the eve.json checkpoint failed: {e:#}");
        (None, false)
    });
    let plan = match (start, &committed) {
        (Some(s), _) => Plan::Start(s),
        (None, Some(cp)) => Plan::Start(StartAt::Checkpoint(cp.clone())),
        (None, None) if cfg.backfill => Plan::Backfill,
        (None, None) => Plan::Start(StartAt::End),
    };
    let learn_only = backfill_marked || plan == Plan::Backfill;
    if backfill_marked {
        info!("resuming an unfinished back-fill: learning only until caught up");
    }
    State {
        tailer: None,
        plan,
        committed,
        pending: None,
        agg: Aggregator::new(cfg.networks.clone()),
        baseline: None,
        learn_only,
        backfill_marked,
        seed_checked: None,
        open_err: None,
        eve_missing: None,
    }
}

/// Records a change of `eve.json` presence in `baseline_eve_missing`
/// (ruling R22): opens an interval when it goes missing, closes the open
/// one (also one left by a previous run) when it is present. Written on
/// transitions only; a failed write is retried at the next observation.
fn note_eve(st: &mut State, sh: &Shared, present: bool) {
    sh.health.eve_present.store(present, Ordering::Relaxed);
    if st.eve_missing == Some(!present) {
        return;
    }
    let now = Utc::now();
    let store = lock(&sh.store);
    let r = if present {
        crate::baseline::store::eve_missing_close(store.writer(), now)
    } else {
        crate::baseline::store::eve_missing_open(store.writer(), now)
    };
    match r {
        Ok(()) => st.eve_missing = Some(!present),
        Err(e) => warn!("recording eve.json presence failed: {e:#}"),
    }
}

/// While seeding runs, its end is looked for at most this often.
const SEED_POLL: Duration = Duration::from_secs(5);

/// Whether a batch must take the store lock to prepare the baseline: to
/// load it, or while seeding runs to look for its end (at most every
/// [`SEED_POLL`]). Never once loaded and seeded, so parsing a batch never
/// waits for another writer (an archive COPY) before its own write.
fn baseline_prep_due(
    loaded: bool,
    seeded: bool,
    last_check: Option<Instant>,
    now: Instant,
) -> bool {
    match (loaded, seeded) {
        (false, _) => true,
        (true, true) => false,
        (true, false) => last_check.is_none_or(|t| now.duration_since(t) >= SEED_POLL),
    }
}

/// Loads the novelty state if needed, and notices the end of seeding.
fn prepare_baseline(st: &mut State, sh: &Shared) {
    let now = Instant::now();
    let b = st.baseline.as_ref();
    if !baseline_prep_due(
        b.is_some(),
        b.is_some_and(BaselineState::seeded),
        st.seed_checked,
        now,
    ) {
        return;
    }
    st.seed_checked = Some(now);
    let store = lock(&sh.store);
    match &mut st.baseline {
        Some(b) if b.seeded() => {}
        Some(b) => {
            if let Err(e) = b.refresh_seed(store.writer()) {
                warn!("reading the baseline seed state failed: {e:#}");
            }
        }
        None => match BaselineState::load(
            store.writer(),
            sh.baseline_settings.clone(),
            sh.networks.clone(),
        ) {
            Ok(mut b) => {
                b.set_alert_fold_every(sh.alert_fold_every);
                info!(
                    keys = b.keys(),
                    learned_hours = b.learned_hours(),
                    seeded = b.seeded(),
                    "baseline loaded"
                );
                st.baseline = Some(b);
            }
            Err(e) => error!("loading the baseline failed: {e:#}; novelty detection paused"),
        },
    }
}

fn tick(st: &mut State, sh: &Shared) -> Tick {
    if let Some((batch, newest_live)) = st.pending.take()
        && !commit(st, sh, batch, newest_live)
    {
        return Tick::Retry;
    }

    if st.tailer.is_none() {
        let opened = match &st.plan {
            Plan::Backfill => Tailer::open_backfill(&sh.path),
            Plan::Start(s) => Tailer::open(&sh.path, s.clone()),
        };
        match opened {
            Ok(t) => {
                let cp = t.checkpoint();
                info!(path = %sh.path.display(), inode = cp.inode, offset = cp.offset,
                      "tailing eve.json");
                st.open_err = None;
                st.tailer = Some(t);
            }
            Err(e) => {
                note_eve(st, sh, false);
                let msg = e.to_string();
                if st.open_err.as_deref() != Some(&msg) {
                    warn!(path = %sh.path.display(), "cannot open eve.json ({msg}); retrying");
                    st.open_err = Some(msg);
                }
                // A file that appears later is new: read it from its start.
                if e.kind() == io::ErrorKind::NotFound && st.plan == Plan::Start(StartAt::End) {
                    st.plan = Plan::Start(StartAt::Beginning);
                }
                return Tick::Retry;
            }
        }
    }
    let Some(t) = st.tailer.as_mut() else {
        return Tick::Retry;
    };

    let deadline = Instant::now() + sh.batch_time;
    let mut lines = Vec::new();
    let mut bytes = 0;
    let mut oversized = 0;
    // `at_eof`: the last read found nothing more (end of the file).
    let (checkpoint, at_eof) = loop {
        let read = if injected_read_fault(&sh.fail_read_at) {
            Err(io::Error::other("test hook: read refused"))
        } else {
            t.read_available(sh.batch_lines - lines.len(), sh.batch_max_bytes - bytes)
        };
        match read {
            Ok(c) => {
                let empty = c.lines.is_empty() && c.oversized == 0;
                let limited = c.limited;
                bytes += c.lines.iter().map(Vec::len).sum::<usize>();
                oversized += c.oversized;
                lines.extend(c.lines);
                // `limited`: calling again would let one more line through
                // (the first line of a call always fits).
                if empty
                    || limited
                    || lines.len() >= sh.batch_lines
                    || bytes >= sh.batch_max_bytes
                    || Instant::now() >= deadline
                {
                    break (c.checkpoint, empty);
                }
            }
            Err(e) => {
                // Lines read since the last commit are read again.
                error!(path = %sh.path.display(), "reading eve.json failed: {e}; reopening");
                st.tailer = None;
                if let Some(cp) = &st.committed {
                    st.plan = Plan::Start(StartAt::Checkpoint(cp.clone()));
                }
                return Tick::Retry;
            }
        }
    };
    let present = t.path_present();
    note_eve(st, sh, present);
    let read_something = !lines.is_empty() || oversized > 0;
    if !read_something && st.committed.as_ref() == Some(&checkpoint) {
        sh.health.record_caught_up();
        if st.baseline.is_none() {
            // Loads it (and so folds what a previous run left in the log)
            // without waiting for the next line.
            prepare_baseline(st, sh);
        }
        idle_batch(st, sh, checkpoint);
        return Tick::Idle;
    }

    if !lines.is_empty() {
        prepare_baseline(st, sh);
    }
    let mut events = Vec::new();
    let mut newest_live: Option<DateTime<Utc>> = None;
    let mut skipped = oversized;
    let mut example = (oversized > 0).then(|| LONG_LINE_EXAMPLE.to_owned());
    for line in &lines {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match parse_line_ts(line, &sh.live_sensor) {
            Ok((ev, live_ts)) => {
                newest_live = newest_live.max(live_ts);
                if let Some(ev) = ev {
                    st.agg.add(&ev);
                    events.push(ev);
                }
            }
            Err(e) => {
                skipped += 1;
                // The error only: lines are large and carry user data.
                example.get_or_insert_with(|| format!("{e} ({} octets)", line.len()));
            }
        }
    }
    if skipped > 0 {
        warn!(path = %sh.path.display(), inode = checkpoint.inode, skipped,
              example = example.as_deref().unwrap_or_default(),
              "skipped malformed eve.json lines");
        sh.health.record_skipped(skipped, example);
    }
    let mut batch = Batch {
        rollups: st.agg.drain(),
        events,
        checkpoint,
        baseline: BaselineDelta::default(),
    };
    // The novelty check runs on its own thread while DuckDB writes the
    // rest of the batch; its delta joins the same transaction.
    let now = Utc::now();
    let learn_only = st.learn_only;
    // Persist the unfinished back-fill with its first batch; clear it with
    // the batch that reaches the end of the file.
    let backfill_pending = match (learn_only, at_eof, st.backfill_marked) {
        (true, false, false) => Some(true),
        (true, true, true) => Some(false),
        _ => None,
    };
    let baseline = &mut st.baseline;
    let (res, delta) = std::thread::scope(|s| {
        let events = &batch.events;
        let observer = s.spawn(move || {
            let mut delta = BaselineDelta::default();
            if let Some(b) = baseline.as_mut() {
                for ev in events {
                    if let Event::Flow(f) = ev {
                        b.observe(f, now, learn_only, &mut delta);
                    }
                }
                b.finish_batch(now, &mut delta);
            }
            delta.backfill_pending = backfill_pending;
            delta
        });
        lock(&sh.store).write_batch_with(&batch, || {
            observer
                .join()
                .unwrap_or_else(|p| std::panic::resume_unwind(p))
        })
    });
    batch.baseline = delta;
    if !committed(st, batch, newest_live, res, sh) {
        return Tick::Retry;
    }
    if at_eof {
        st.learn_only = false;
        st.backfill_marked = false;
        sh.health.record_caught_up();
    }
    if read_something {
        Tick::Busy
    } else {
        Tick::Idle
    }
}

/// While nothing is read (caught up): ends an unfinished back-fill and
/// folds logged alert occurrences once due, in an empty batch (same
/// checkpoint). Commits nothing when there is neither.
fn idle_batch(st: &mut State, sh: &Shared, checkpoint: Checkpoint) {
    let now = Utc::now();
    let mut delta = BaselineDelta::default();
    if st.learn_only && st.backfill_marked {
        delta.backfill_pending = Some(false);
    }
    if let Some(b) = st.baseline.as_mut().filter(|b| b.fold_due(now)) {
        // Another writer (the volume evaluation) may have folded the log:
        // an empty log is no reason to commit (R16).
        match crate::baseline::store::alert_log_rows(lock(&sh.store).writer()) {
            Ok(0) => b.log_found_empty(now),
            _ => b.finish_batch(now, &mut delta),
        }
    }
    if delta.is_empty() {
        st.learn_only = false;
        return;
    }
    let batch = Batch {
        events: Vec::new(),
        rollups: Default::default(),
        checkpoint,
        baseline: delta,
    };
    if commit(st, sh, batch, None) {
        st.learn_only = false;
        st.backfill_marked = false;
    }
}

/// Counts a read down for [`CollectorConfig::fail_read_at`]; `true` for
/// the read that must fail.
fn injected_read_fault(at: &AtomicU64) -> bool {
    at.load(Ordering::Relaxed) > 0
        && at
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok_and(|n| n == 1)
}

/// Writes `batch`; on failure keeps it for the next tick (the tailer is
/// already past its lines, so dropping it would lose them).
fn commit(st: &mut State, sh: &Shared, batch: Batch, newest_live: Option<DateTime<Utc>>) -> bool {
    let res = lock(&sh.store).write_batch(&batch);
    committed(st, batch, newest_live, res, sh)
}

/// Records the outcome of writing `batch`.
fn committed(
    st: &mut State,
    batch: Batch,
    newest_live: Option<DateTime<Utc>>,
    res: anyhow::Result<()>,
    sh: &Shared,
) -> bool {
    match res {
        Ok(()) => {
            if let Some(b) = st.baseline.as_mut() {
                b.on_committed(&batch.baseline);
            }
            // Also when a failed batch is retried (`commit`): the flag it
            // carries is now what the store holds.
            if let Some(m) = batch.baseline.backfill_pending {
                st.backfill_marked = m;
            }
            sh.health
                .record_commit(batch.events.len() as u64, newest_live);
            st.committed = Some(batch.checkpoint);
            true
        }
        Err(e) => {
            error!("writing an eve.json batch failed: {e:#}; retrying");
            if let Some(b) = st.baseline.as_mut() {
                b.on_failed();
            }
            st.pending = Some((batch, newest_live));
            false
        }
    }
}

/// A panic while holding the lock cannot leave the store half-written (each
/// batch is one transaction), so a poisoned lock is still usable.
fn lock(m: &Mutex<Store>) -> MutexGuard<'_, Store> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn stop_requested(stop: &Option<watch::Receiver<bool>>) -> bool {
    stop.as_ref().is_some_and(|rx| *rx.borrow())
}

/// Sleeps `d`, waking early on a stop request. Returns whether to stop.
async fn sleep_or_stop(stop: &mut Option<watch::Receiver<bool>>, d: Duration) -> bool {
    let Some(rx) = stop else {
        tokio::time::sleep(d).await;
        return false;
    };
    if *rx.borrow() {
        return true;
    }
    tokio::select! {
        _ = tokio::time::sleep(d) => {}
        r = rx.changed() => if r.is_err() {
            // Sender gone: nobody can ask to stop any more.
            tokio::time::sleep(d).await;
        },
    }
    *rx.borrow()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn baseline_prep_skips_the_lock_once_loaded_and_seeded() {
        let now = Instant::now();
        let ago = |d: Duration| now.checked_sub(d).unwrap();
        // Not loaded yet: always (the load needs the store).
        assert!(baseline_prep_due(false, false, None, now));
        assert!(baseline_prep_due(false, false, Some(now), now));
        // Loaded and seeded: never (no store lock per batch, I1).
        assert!(!baseline_prep_due(true, true, None, now));
        assert!(!baseline_prep_due(
            true,
            true,
            Some(ago(SEED_POLL * 10)),
            now
        ));
        // Seeding: at most every SEED_POLL.
        assert!(baseline_prep_due(true, false, None, now));
        assert!(!baseline_prep_due(true, false, Some(now), now));
        assert!(!baseline_prep_due(
            true,
            false,
            Some(ago(SEED_POLL / 2)),
            now
        ));
        assert!(baseline_prep_due(true, false, Some(ago(SEED_POLL)), now));
    }
}
