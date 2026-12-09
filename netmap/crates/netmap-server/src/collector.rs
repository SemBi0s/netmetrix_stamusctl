//! Tails Suricata's `eve.json` into the store (spec §5.1).
//!
//! [`Tailer`] hands out complete lines and the `(inode, offset)` checkpoint
//! that follows them. It survives rename rotation (ClearNDR renames
//! `eve.json` → `eve.json.1` → … `.3`, then asks Suricata to reopen): the old
//! descriptor is read until it is at EOF **and** the path names another
//! inode, then the next newer file is opened at offset 0. A file shorter than
//! the read position was truncated and is read again from 0.
//!
//! [`run_collector`] reads batches, parses and aggregates them, and commits
//! rows and checkpoint in one transaction, so every line lands exactly once.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use tokio::sync::watch;
use tracing::{error, info, warn};

use crate::eve::parse_line;
use crate::health::HealthCounters;
use crate::net::Networks;
use crate::rollup::Aggregator;
use crate::store::{Batch, Checkpoint, Store};

/// Rotated generations kept next to `eve.json` (`.1` newest … `.3` oldest).
const ROTATED: u32 = 3;
/// Bytes read from the file per `read` call.
const READ_SIZE: usize = 64 * 1024;
/// A line longer than this is dropped (and reported as malformed) instead of
/// being buffered whole.
const MAX_LINE: usize = 16 * 1024 * 1024;
/// Bytes of an over-long line kept so it still fails to parse visibly.
const LONG_LINE_HEAD: usize = 64;

/// Where a [`Tailer`] starts reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartAt {
    /// After the last complete line of the current file.
    End,
    /// Offset 0 of the current file.
    Beginning,
    /// Where a previous run stopped. If the checkpointed inode is no longer
    /// `eve.json`, it is looked up among `eve.json.1` … `.3`, finished, and
    /// the newer files follow.
    Checkpoint(Checkpoint),
}

/// Complete lines (without `\n`) and the checkpoint just after the last one.
#[derive(Debug, Clone)]
pub struct Chunk {
    pub lines: Vec<Vec<u8>>,
    pub checkpoint: Checkpoint,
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
    /// Head of an over-long line being skipped, until its `\n` arrives.
    long_line: Option<Vec<u8>>,
    present: bool,
}

impl Tailer {
    pub fn open(path: &Path, start: StartAt) -> io::Result<Tailer> {
        match start {
            StartAt::Beginning => Tailer::with_file(path, File::open(path)?, 0),
            StartAt::End => {
                let file = File::open(path)?;
                let end = last_line_end(&file)?;
                Tailer::with_file(path, file, end)
            }
            StartAt::Checkpoint(cp) => {
                let current = match File::open(path) {
                    Ok(f) if f.metadata()?.ino() == cp.inode => {
                        return Tailer::with_file(path, f, cp.offset);
                    }
                    Ok(f) => Some(f),
                    Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                    Err(e) => return Err(e),
                };
                for k in 1..=ROTATED {
                    let p = rotated(path, k);
                    if let Ok(f) = File::open(&p)
                        && f.metadata()?.ino() == cp.inode
                    {
                        info!(file = %p.display(), offset = cp.offset,
                              "eve.json rotated while stopped; finishing the rotated file first");
                        return Tailer::with_file(path, f, cp.offset);
                    }
                }
                let f = current.ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
                warn!(path = %path.display(), inode = cp.inode,
                      "checkpointed file is gone (rotated out?); lines after the checkpoint \
                       in it are lost, reading eve.json from offset 0");
                Tailer::with_file(path, f, 0)
            }
        }
    }

    /// Back-fill: starts at the oldest of `eve.json.3` … `.1` that exists,
    /// then follows the newer files up to `eve.json`.
    pub fn open_backfill(path: &Path) -> io::Result<Tailer> {
        for k in (1..=ROTATED).rev() {
            match File::open(rotated(path, k)) {
                Ok(f) => return Tailer::with_file(path, f, 0),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Tailer::open(path, StartAt::Beginning)
    }

    fn with_file(path: &Path, mut file: File, offset: u64) -> io::Result<Tailer> {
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
            long_line: None,
            present: path.exists(),
        })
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

    /// Up to `max_lines` complete lines available now. A trailing line
    /// without `\n` is held back until completed (or until the file is
    /// rotated away, when it is handed out as is).
    pub fn read_available(&mut self, max_lines: usize) -> io::Result<Chunk> {
        let mut lines = Vec::new();
        if self.file.metadata()?.len() < self.read_pos {
            warn!(path = %self.path.display(), offset = self.read_pos,
                  "eve.json truncated; reading from 0");
            self.restart_at_zero()?;
        }
        loop {
            self.take_lines(&mut lines, max_lines);
            if lines.len() >= max_lines {
                break;
            }
            if self.fill()? > 0 {
                continue;
            }
            if !self.rotate_if_done(&mut lines)? {
                break;
            }
        }
        Ok(Chunk {
            lines,
            checkpoint: self.checkpoint(),
        })
    }

    fn restart_at_zero(&mut self) -> io::Result<()> {
        self.file.seek(SeekFrom::Start(0))?;
        self.offset = 0;
        self.read_pos = 0;
        self.buf.clear();
        self.scanned = 0;
        self.long_line = None;
        Ok(())
    }

    /// Reads once into `buf`; returns the byte count (0 at EOF).
    fn fill(&mut self) -> io::Result<usize> {
        let start = self.buf.len();
        self.buf.resize(start + READ_SIZE, 0);
        let n = loop {
            match self.file.read(&mut self.buf[start..]) {
                Ok(n) => break n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    self.buf.truncate(start);
                    return Err(e);
                }
            }
        };
        self.buf.truncate(start + n);
        self.read_pos += n as u64;
        Ok(n)
    }

    /// Moves complete lines from `buf` to `out`, up to `max` in `out`.
    fn take_lines(&mut self, out: &mut Vec<Vec<u8>>, max: usize) {
        let mut start = 0;
        let mut scan = self.scanned;
        while out.len() < max {
            let Some(i) = self.buf[scan..].iter().position(|&b| b == b'\n') else {
                scan = self.buf.len();
                break;
            };
            let end = scan + i;
            match self.long_line.take() {
                Some(head) => out.push(head),
                None => out.push(self.buf[start..end].to_vec()),
            }
            start = end + 1;
            scan = start;
        }
        if start > 0 {
            // `buf` now starts right after the last line handed out.
            self.offset = self.read_pos - (self.buf.len() - start) as u64;
            self.buf.drain(..start);
        }
        self.scanned = scan - start;
        if self.long_line.is_some() {
            // Still inside an over-long line: drop what arrived of it.
            self.buf.clear();
            self.scanned = 0;
        } else if self.buf.len() > MAX_LINE && self.scanned == self.buf.len() {
            warn!(path = %self.path.display(), offset = self.offset,
                  "line longer than {MAX_LINE} bytes; skipping it");
            self.long_line = Some(self.buf[..LONG_LINE_HEAD].to_vec());
            self.buf.clear();
            self.scanned = 0;
        }
    }

    /// At EOF: if the path now names another file, finishes the old one and
    /// switches to the next newer file. Returns whether it switched.
    fn rotate_if_done(&mut self, out: &mut Vec<Vec<u8>>) -> io::Result<bool> {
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
        // The new file exists, so the writer has reopened: anything it wrote
        // to the old file is visible now. Drain it before leaving.
        if self.fill()? > 0 {
            return Ok(true);
        }
        if let Some(head) = self.long_line.take() {
            out.push(head);
        } else if !self.buf.is_empty() {
            // A last line that will never be completed.
            out.push(std::mem::take(&mut self.buf));
        }
        let next = self.next_file();
        let file = File::open(&next)?;
        let inode = file.metadata()?.ino();
        info!(file = %next.display(), inode, "eve.json rotated; following the new file");
        self.file = file;
        self.inode = inode;
        self.restart_at_zero()?;
        Ok(true)
    }

    /// The file written after the current one: the next newer rotated
    /// generation (when several rotations were missed), else `eve.json`.
    fn next_file(&self) -> PathBuf {
        let current = (1..=ROTATED).find(|&k| ino_of(&rotated(&self.path, k)) == Some(self.inode));
        if let Some(k) = current {
            for newer in (1..k).rev() {
                let p = rotated(&self.path, newer);
                if p.exists() {
                    return p;
                }
            }
        }
        self.path.clone()
    }
}

fn rotated(path: &Path, k: u32) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(format!(".{k}"));
    PathBuf::from(s)
}

fn ino_of(path: &Path) -> Option<u64> {
    std::fs::metadata(path).ok().map(|m| m.ino())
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
    /// Longest time spent filling a batch (1 s).
    pub batch_time: Duration,
    /// Pause when there is nothing to read (250 ms).
    pub idle_sleep: Duration,
    /// Retry period while `eve.json` is missing or after an error (2 s).
    pub missing_retry: Duration,
    /// When it turns `true`, the collector returns after the batch in
    /// progress is committed.
    pub stop: Option<watch::Receiver<bool>>,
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
            batch_time: Duration::from_secs(1),
            idle_sleep: Duration::from_millis(250),
            missing_retry: Duration::from_secs(2),
            stop: None,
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
    batch_time: Duration,
    store: Arc<Mutex<Store>>,
    health: Arc<HealthCounters>,
}

/// Collector state, moved into each blocking tick and back.
struct State {
    tailer: Option<Tailer>,
    plan: Plan,
    /// The checkpoint the store holds.
    committed: Option<Checkpoint>,
    /// A batch whose commit failed, retried before reading further.
    pending: Option<(Batch, Option<DateTime<Utc>>)>,
    agg: Aggregator,
    /// Last open error logged, to log each distinct one once.
    open_err: Option<String>,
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
        batch_time: cfg.batch_time,
        store,
        health,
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
    let committed =
        tokio::task::spawn_blocking(move || lock(&s.store).checkpoint(&s.path.to_string_lossy()))
            .await
            .map_err(anyhow::Error::from)
            .and_then(|r| r)
            .unwrap_or_else(|e| {
                error!("reading the eve.json checkpoint failed: {e:#}");
                None
            });
    let plan = match (start, &committed) {
        (Some(s), _) => Plan::Start(s),
        (None, Some(cp)) => Plan::Start(StartAt::Checkpoint(cp.clone())),
        (None, None) if cfg.backfill => Plan::Backfill,
        (None, None) => Plan::Start(StartAt::End),
    };
    State {
        tailer: None,
        plan,
        committed,
        pending: None,
        agg: Aggregator::new(cfg.networks.clone()),
        open_err: None,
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
                sh.health
                    .eve_present
                    .store(false, std::sync::atomic::Ordering::Relaxed);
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
    let checkpoint = loop {
        match t.read_available(sh.batch_lines - lines.len()) {
            Ok(c) => {
                let empty = c.lines.is_empty();
                lines.extend(c.lines);
                if empty || lines.len() >= sh.batch_lines || Instant::now() >= deadline {
                    break c.checkpoint;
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
    sh.health
        .eve_present
        .store(t.path_present(), std::sync::atomic::Ordering::Relaxed);
    if lines.is_empty() && st.committed.as_ref() == Some(&checkpoint) {
        return Tick::Idle;
    }

    let mut events = Vec::new();
    let mut newest_live: Option<DateTime<Utc>> = None;
    let mut skipped = 0;
    let mut example = None;
    for line in &lines {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match parse_line(line, &sh.live_sensor) {
            Ok(Some(ev)) => {
                if ev.dataset() == "live" {
                    newest_live = newest_live.max(Some(ev.ts()));
                }
                st.agg.add(&ev);
                events.push(ev);
            }
            Ok(None) => {}
            Err(e) => {
                skipped += 1;
                // The error only: lines are large and carry user data.
                example.get_or_insert_with(|| format!("{e} ({} bytes)", line.len()));
            }
        }
    }
    if skipped > 0 {
        warn!(path = %sh.path.display(), inode = checkpoint.inode, skipped,
              example = example.as_deref().unwrap_or_default(),
              "skipped malformed eve.json lines");
        sh.health.record_skipped(skipped, example);
    }
    let batch = Batch {
        rollups: st.agg.drain(),
        events,
        checkpoint,
    };
    if !commit(st, sh, batch, newest_live) {
        return Tick::Retry;
    }
    if lines.is_empty() {
        Tick::Idle
    } else {
        Tick::Busy
    }
}

/// Writes `batch`; on failure keeps it for the next tick (the tailer is
/// already past its lines, so dropping it would lose them).
fn commit(st: &mut State, sh: &Shared, batch: Batch, newest_live: Option<DateTime<Utc>>) -> bool {
    match lock(&sh.store).write_batch(&batch) {
        Ok(()) => {
            sh.health
                .record_commit(batch.events.len() as u64, newest_live);
            st.committed = Some(batch.checkpoint);
            true
        }
        Err(e) => {
            error!("writing an eve.json batch failed: {e:#}; retrying");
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
