//! Collector: tailing `eve.json` across rotation, truncation, restarts and a
//! missing file (spec §5.1). Real files in a temp dir, real DuckDB store.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netmap_server::collector::{
    Chunk, CollectorConfig, DEFAULT_BATCH_MAX_BYTES, LONG_LINE_EXAMPLE, StartAt, Tailer,
    parse_batch_max_bytes, run_collector,
};
use netmap_server::health::HealthCounters;
use netmap_server::net::Networks;
use netmap_server::store::{Store, StoreConfig};
use tempfile::TempDir;
use tokio::sync::watch;

fn append(path: &Path, data: &str) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    f.write_all(data.as_bytes()).unwrap();
}

fn ino(path: &Path) -> u64 {
    fs::metadata(path).unwrap().ino()
}

fn rotated(path: &Path, n: u32) -> PathBuf {
    PathBuf::from(format!("{}.{n}", path.display()))
}

fn strs(c: &Chunk) -> Vec<String> {
    c.lines
        .iter()
        .map(|l| String::from_utf8(l.clone()).unwrap())
        .collect()
}

/// Reads until `want` lines arrived (or 20 empty reads), returning them and
/// the last checkpoint.
fn read_n(t: &mut Tailer, want: usize) -> (Vec<String>, Chunk) {
    let mut out = Vec::new();
    let mut last = None;
    for _ in 0..20 {
        let c = t.read_available(1000, usize::MAX).unwrap();
        out.extend(strs(&c));
        last = Some(c);
        if out.len() >= want {
            break;
        }
    }
    (out, last.unwrap())
}

// ---------------------------------------------------------------- Tailer

#[test]
fn reads_complete_lines_only() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "a\nb\npart");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["a", "b"]);
    assert_eq!(c.checkpoint.offset, 4, "offset stops after the last \\n");
    assert_eq!(c.checkpoint.inode, ino(&p));
    assert_eq!(c.checkpoint.path, p.to_str().unwrap());
    assert!(t.read_available(100, usize::MAX).unwrap().lines.is_empty());

    append(&p, "ial\n");
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["partial"]);
    assert_eq!(c.checkpoint.offset, 12);
}

#[test]
fn max_lines_is_respected() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "1\n2\n3\n4\n5\n");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    let c = t.read_available(2, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["1", "2"]);
    assert_eq!(c.checkpoint.offset, 4);
    assert_eq!(
        strs(&t.read_available(10, usize::MAX).unwrap()),
        ["3", "4", "5"]
    );
}

#[test]
fn start_at_end_skips_history_but_not_a_partial_line() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "old1\nold2\nhal");
    let mut t = Tailer::open(&p, StartAt::End).unwrap();
    let c = t.read_available(100, usize::MAX).unwrap();
    assert!(c.lines.is_empty());
    // The line being written when we started is read whole, not as a tail.
    assert_eq!(c.checkpoint.offset, 10);
    append(&p, "f\nnew\n");
    assert_eq!(
        strs(&t.read_available(100, usize::MAX).unwrap()),
        ["half", "new"]
    );
}

#[test]
fn follows_rename_rotation() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "a\nb\n");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    assert_eq!(
        strs(&t.read_available(100, usize::MAX).unwrap()),
        ["a", "b"]
    );

    append(&p, "c\n");
    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&p, "d\ne\n");

    let (lines, last) = read_n(&mut t, 3);
    assert_eq!(lines, ["c", "d", "e"]);
    assert_eq!(last.checkpoint.inode, ino(&p));
    assert_eq!(last.checkpoint.offset, 4);
    assert_eq!(last.checkpoint.path, p.to_str().unwrap());
}

#[test]
fn keeps_reading_renamed_file_until_reopen() {
    // ClearNDR renames first, then asks Suricata to reopen: in between the
    // writer still appends to the renamed file and `eve.json` is absent.
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "a\n");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["a"]);

    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&rotated(&p, 1), "b\n");
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["b"]);
    assert!(!t.path_present());
    append(&rotated(&p, 1), "c\n");
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["c"]);

    append(&p, "d\n");
    let (lines, last) = read_n(&mut t, 1);
    assert_eq!(lines, ["d"]);
    assert!(t.path_present());
    assert_eq!(last.checkpoint.inode, ino(&p));
}

#[test]
fn handles_truncation() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "one\ntwo\nthree\n");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    assert_eq!(t.read_available(100, usize::MAX).unwrap().lines.len(), 3);

    let f = OpenOptions::new().write(true).open(&p).unwrap();
    f.set_len(0).unwrap();
    drop(f);
    append(&p, "x\n");
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["x"]);
    assert_eq!(c.checkpoint.offset, 2);
}

#[test]
fn checkpoint_resumes_in_rotated_file_then_newer_ones() {
    // Stopped across two rotations: the checkpointed file is now `.2`, a
    // whole file sits in `.1`, and a new `eve.json` exists.
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "a\nb\n");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    let c = t.read_available(1, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["a"]);
    let cp = c.checkpoint;
    drop(t);

    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&p, "c\n");
    fs::rename(rotated(&p, 1), rotated(&p, 2)).unwrap();
    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&p, "d\n");

    let mut t = Tailer::open(&p, StartAt::Checkpoint(cp)).unwrap();
    let (lines, last) = read_n(&mut t, 3);
    assert_eq!(lines, ["b", "c", "d"]);
    assert_eq!(last.checkpoint.inode, ino(&p));
}

#[test]
fn checkpoint_with_vanished_inode_starts_at_zero() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "x\ny\n");
    let cp = netmap_server::store::Checkpoint {
        path: p.to_str().unwrap().into(),
        inode: ino(&p) + 1_000_000,
        offset: 2,
    };
    let mut t = Tailer::open(&p, StartAt::Checkpoint(cp)).unwrap();
    assert_eq!(
        strs(&t.read_available(100, usize::MAX).unwrap()),
        ["x", "y"]
    );
}

#[test]
fn backfill_reads_rotated_files_oldest_first() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&rotated(&p, 3), "r3\n");
    append(&rotated(&p, 2), "r2\n");
    append(&rotated(&p, 1), "r1\n");
    append(&p, "cur\n");
    let mut t = Tailer::open_backfill(&p).unwrap();
    let (lines, last) = read_n(&mut t, 4);
    assert_eq!(lines, ["r3", "r2", "r1", "cur"]);
    assert_eq!(last.checkpoint.inode, ino(&p));
}

#[test]
fn missing_file_is_not_found() {
    let dir = TempDir::new().unwrap();
    let err = Tailer::open(&dir.path().join("eve.json"), StartAt::End)
        .err()
        .unwrap();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

// ------------------------------------------------------------- Collector

const FLOW: &str = include_str!("fixtures/flow.jsonl");
const TEMPLATE_ID: &str = "\"flow_id\":339749668511882";

/// One flow line with a distinct `flow_id`.
fn flow_line(id: u64) -> String {
    assert!(FLOW.contains(TEMPLATE_ID));
    let mut l = FLOW
        .trim_end()
        .replace(TEMPLATE_ID, &format!("\"flow_id\":{id}"));
    l.push('\n');
    l
}

fn flows(ids: std::ops::Range<u64>) -> String {
    ids.map(flow_line).collect()
}

struct Env {
    _dir: TempDir,
    eve: PathBuf,
    store: Arc<Mutex<Store>>,
    health: Arc<HealthCounters>,
}

fn env() -> Env {
    let dir = TempDir::new().unwrap();
    let eve = dir.path().join("logs").join("eve.json");
    fs::create_dir_all(eve.parent().unwrap()).unwrap();
    let store = Store::open(&StoreConfig {
        data_dir: dir.path().join("data"),
        memory_limit: "256MB".into(),
        threads: 1,
    })
    .unwrap();
    let health = Arc::new(HealthCounters::new(dir.path().join("data")));
    Env {
        _dir: dir,
        eve,
        store: Arc::new(Mutex::new(store)),
        health,
    }
}

impl Env {
    fn cfg(&self, start: Option<StartAt>, stop: watch::Receiver<bool>) -> CollectorConfig {
        let mut c = CollectorConfig::new(
            self.eve.clone(),
            "suricata".into(),
            Arc::new(Networks::parse("192.0.2.0/24", "").unwrap()),
        );
        c.start = start;
        c.idle_sleep = Duration::from_millis(20);
        c.missing_retry = Duration::from_millis(20);
        c.stop = Some(stop);
        c
    }

    fn count(&self, sql: &str) -> i64 {
        let s = self.store.lock().unwrap();
        s.reader()
            .unwrap()
            .query_row(sql, [], |r| r.get::<_, i64>(0))
            .unwrap()
    }

    fn checkpoint(&self) -> Option<netmap_server::store::Checkpoint> {
        let s = self.store.lock().unwrap();
        s.checkpoint(self.eve.to_str().unwrap()).unwrap()
    }

    /// Starts the collector; returns its stop switch and handle.
    fn spawn(
        &self,
        start: Option<StartAt>,
        batch_lines: usize,
    ) -> (watch::Sender<bool>, tokio::task::JoinHandle<()>) {
        let (tx, rx) = watch::channel(false);
        let mut cfg = self.cfg(start, rx);
        cfg.batch_lines = batch_lines;
        let h = tokio::spawn(run_collector(cfg, self.store.clone(), self.health.clone()));
        (tx, h)
    }

    /// Runs the collector until `cond` holds (10 s max), then stops it.
    async fn run_until(&self, start: Option<StartAt>, cond: impl Fn(&Env) -> bool) {
        let (tx, h) = self.spawn(start, 10_000);
        wait_for(|| cond(self)).await;
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), h)
            .await
            .expect("collector stops")
            .unwrap();
    }
}

async fn wait_for(cond: impl Fn() -> bool) {
    for _ in 0..500 {
        if cond() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("condition not reached in 10 s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_from_checkpoint_no_dup_no_loss() {
    let e = env();
    fs::write(&e.eve, flows(0..1000)).unwrap();

    // First run: a stop already requested means exactly one batch.
    let (tx, rx) = watch::channel(true);
    let mut cfg = e.cfg(Some(StartAt::Beginning), rx);
    cfg.batch_lines = 100;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_collector(cfg, e.store.clone(), e.health.clone()),
    )
    .await
    .expect("collector stops");
    drop(tx);
    assert_eq!(e.count("SELECT count(*) FROM flows"), 100);
    let cp = e.checkpoint().expect("checkpoint committed");
    assert_eq!(cp.offset, flows(0..100).len() as u64);

    // Restart from the committed checkpoint and finish.
    e.run_until(Some(StartAt::Checkpoint(cp)), |e| {
        e.count("SELECT count(*) FROM flows") >= 1000
    })
    .await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 1000);
    assert_eq!(e.count("SELECT count(DISTINCT flow_id) FROM flows"), 1000);
    assert_eq!(
        e.checkpoint().unwrap().offset,
        fs::metadata(&e.eve).unwrap().len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_after_rotation_while_stopped() {
    let e = env();
    fs::write(&e.eve, flows(0..10)).unwrap();
    e.run_until(Some(StartAt::Beginning), |e| {
        e.count("SELECT count(*) FROM flows") >= 10
    })
    .await;

    // While stopped: more lines land in the old file, which is then rotated,
    // and the new file receives its own lines.
    append(&e.eve, &flows(10..15));
    fs::rename(&e.eve, rotated(&e.eve, 1)).unwrap();
    fs::write(&e.eve, flows(15..20)).unwrap();

    // Default start: resume from the stored checkpoint.
    e.run_until(None, |e| e.count("SELECT count(*) FROM flows") >= 20)
        .await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 20);
    assert_eq!(e.count("SELECT count(DISTINCT flow_id) FROM flows"), 20);
    let cp = e.checkpoint().unwrap();
    assert_eq!(cp.inode, ino(&e.eve));
    assert_eq!(cp.offset, fs::metadata(&e.eve).unwrap().len());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_start_begins_at_end_and_checkpoints() {
    let e = env();
    fs::write(&e.eve, flows(0..5)).unwrap();
    e.run_until(None, |e| e.checkpoint().is_some()).await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 0);
    // The next start resumes from there: lines written while stopped count.
    append(&e.eve, &flows(5..8));
    e.run_until(None, |e| e.count("SELECT count(*) FROM flows") >= 3)
        .await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 3);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_file_reports_absent() {
    let e = env();
    // Start from "present" so the first tick must visibly flip it.
    e.health.eve_present.store(true, Ordering::Relaxed);
    let (tx, h) = e.spawn(None, 10_000);
    wait_for(|| !e.health.snapshot().eve_present).await;
    assert!(!e.health.snapshot().caught_up, "no eve.json: not caught up");

    // A file that appears later is read from its start.
    fs::write(&e.eve, flows(0..2)).unwrap();
    wait_for(|| e.count("SELECT count(*) FROM flows") == 2).await;
    assert!(e.health.snapshot().eve_present);
    tx.send(true).unwrap();
    h.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn skipped_lines_counted() {
    let e = env();
    let stats =
        r#"{"timestamp":"2026-12-08T18:42:32.878756+0000","event_type":"stats","stats":{}}"#;
    let body = format!(
        "{}{{\"event_type\": garbage\n{}\n\n{}",
        flow_line(1),
        stats,
        flows(2..4)
    );
    fs::write(&e.eve, body).unwrap();
    e.run_until(Some(StartAt::Beginning), |e| {
        e.count("SELECT count(*) FROM flows") >= 3
    })
    .await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 3);
    let snap = e.health.snapshot();
    // Ignored event types and blank lines are not errors.
    assert_eq!(snap.skipped_lines, 1);
    assert_eq!(e.health.skipped_lines.load(Ordering::Relaxed), 1);
    let example = e.health.last_skip_error().expect("an example is kept");
    assert!(example.contains("JSON"), "{example}");
    assert!(!example.contains("garbage"), "never the line itself");
    assert_eq!(snap.skip_example.as_deref(), Some(example.as_str()));
    assert_eq!(e.health.events_total.load(Ordering::Relaxed), 3);
    assert!(snap.eve_present);
    assert!(snap.db_bytes > 0);
    assert!(snap.rss_bytes > 0);
    assert!(snap.ingest_lag_secs.is_some());
}

#[test]
fn empty_health_snapshot() {
    let e = env();
    let h = HealthCounters::new(e._dir.path().join("data"));
    let s = h.snapshot();
    assert!(!s.eve_present);
    assert!(!s.caught_up);
    assert_eq!(s.ingest_lag_secs, None);
    assert_eq!(s.last_event_age_secs, None);
    assert_eq!(s.events_per_sec, 0.0);
    assert_eq!(s.skipped_lines, 0);
    assert_eq!(s.parquet_bytes, 0);
    assert_eq!(s.skip_example, None);
    assert!(s.db_bytes > 0, "the store file exists");
}

// ------------------------------------------------------ Fix round 1 tests

#[test]
fn byte_budget_limits_lines_but_never_stalls() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    let big = "x".repeat(40);
    append(&p, &format!("123456789\n123456789\n123456789\n{big}\nb\n"));
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    // 9 + 9 bytes fit in 25; a third line would make 27.
    let c = t.read_available(100, 25).unwrap();
    assert_eq!(c.lines.len(), 2);
    assert!(c.limited);
    assert_eq!(c.checkpoint.offset, 20);
    assert_eq!(t.read_available(100, 25).unwrap().lines.len(), 1);
    // A line larger than the whole budget goes through alone.
    assert_eq!(strs(&t.read_available(100, 25).unwrap()), [big]);
    assert_eq!(strs(&t.read_available(100, 25).unwrap()), ["b"]);
}

#[test]
fn unfinished_line_and_late_writes_after_rotation() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "a\npar");
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    t.set_rotation_grace(Duration::from_millis(300));
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["a"]);

    // logrotate `create`: the new file exists before the writer reopens.
    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&p, "x\n");
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["x"]);
    assert_eq!(c.checkpoint.inode, ino(&p));

    // The writer finishes its line and adds more to the old file.
    append(&rotated(&p, 1), "t\nlate\nfrag");
    assert_eq!(
        strs(&t.read_available(100, usize::MAX).unwrap()),
        ["part", "late"]
    );
    // The unfinished last line is held while the grace lasts...
    assert!(t.read_available(100, usize::MAX).unwrap().lines.is_empty());
    // ...and handed out as is once the old file stayed idle that long.
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["frag"]);
    append(&p, "y\n");
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["y"]);
}

#[test]
fn backfill_survives_live_rotation() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&rotated(&p, 3), "r3a\nr3b\n");
    append(&rotated(&p, 2), "r2\n");
    append(&rotated(&p, 1), "r1\n");
    append(&p, "cur\n");
    let mut t = Tailer::open_backfill(&p).unwrap();
    assert_eq!(strs(&t.read_available(1, usize::MAX).unwrap()), ["r3a"]);

    // A daily rotation happens mid back-fill: `.3` is dropped (we still hold
    // it open), every generation shifts, a new `eve.json` starts.
    fs::remove_file(rotated(&p, 3)).unwrap();
    fs::rename(rotated(&p, 2), rotated(&p, 3)).unwrap();
    fs::rename(rotated(&p, 1), rotated(&p, 2)).unwrap();
    fs::rename(&p, rotated(&p, 1)).unwrap();
    append(&p, "new\n");

    let (lines, last) = read_n(&mut t, 5);
    assert_eq!(lines, ["r3b", "r2", "r1", "cur", "new"]);
    assert_eq!(last.checkpoint.inode, ino(&p));
}

#[test]
fn checkpoint_mid_line_means_inode_reuse() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, "aaaa\nbbbb\n");
    let cp = |offset| netmap_server::store::Checkpoint {
        path: p.to_str().unwrap().into(),
        inode: ino(&p),
        offset,
    };
    // Same inode, but offset 3 is inside a line: another file reused it.
    let mut t = Tailer::open(&p, StartAt::Checkpoint(cp(3))).unwrap();
    assert_eq!(
        strs(&t.read_available(100, usize::MAX).unwrap()),
        ["aaaa", "bbbb"]
    );
    // A genuine checkpoint (after a `\n`) is honoured.
    let mut t = Tailer::open(&p, StartAt::Checkpoint(cp(5))).unwrap();
    assert_eq!(strs(&t.read_available(100, usize::MAX).unwrap()), ["bbbb"]);
}

fn huge_line() -> String {
    "x".repeat(17 * 1024 * 1024)
}

#[test]
fn over_long_line_is_counted_not_returned() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&p, &format!("a\n{}\nb\n", huge_line()));
    let mut t = Tailer::open(&p, StartAt::Beginning).unwrap();
    let (mut lines, mut oversized) = (Vec::new(), 0);
    for _ in 0..5 {
        let c = t.read_available(100, usize::MAX).unwrap();
        lines.extend(strs(&c));
        oversized += c.oversized;
    }
    assert_eq!(lines, ["a", "b"]);
    assert_eq!(oversized, 1);
    assert_eq!(t.checkpoint().offset, fs::metadata(&p).unwrap().len());
}

#[test]
fn batch_max_bytes_from_env() {
    assert_eq!(parse_batch_max_bytes(None).unwrap(), 32 * 1024 * 1024);
    assert_eq!(DEFAULT_BATCH_MAX_BYTES, 32 * 1024 * 1024);
    assert_eq!(
        parse_batch_max_bytes(Some("")).unwrap(),
        DEFAULT_BATCH_MAX_BYTES
    );
    assert_eq!(parse_batch_max_bytes(Some(" 1048576 ")).unwrap(), 1 << 20);
    assert!(parse_batch_max_bytes(Some("0")).is_err());
    assert!(parse_batch_max_bytes(Some("32M")).is_err());
}

/// Runs exactly one batch (stop already requested) with a byte budget.
async fn one_batch(e: &Env, start: StartAt, max_bytes: usize) {
    let (_tx, rx) = watch::channel(true);
    let mut cfg = e.cfg(Some(start), rx);
    cfg.batch_max_bytes = max_bytes;
    tokio::time::timeout(
        Duration::from_secs(10),
        run_collector(cfg, e.store.clone(), e.health.clone()),
    )
    .await
    .expect("collector stops");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batch_byte_budget_caps_and_never_stalls() {
    let e = env();
    let line = flow_line(0).len();
    fs::write(&e.eve, flows(0..10)).unwrap();
    // Room for three lines (and a bit): one batch holds exactly three.
    one_batch(&e, StartAt::Beginning, 3 * line + line / 2).await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 3);
    // A budget smaller than one line: each batch still takes one line.
    let cp = e.checkpoint().unwrap();
    one_batch(&e, StartAt::Checkpoint(cp), 10).await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn caught_up_collector_has_no_lag_while_the_event_age_grows() {
    let e = env();
    // Only a `stats` line (ignored type) from the live sensor, 6 s old:
    // Suricata is quiet, netmap is not late (review M5).
    let old = (chrono::Utc::now() - chrono::Duration::seconds(6)).format("%Y-%m-%dT%H:%M:%S%.6f%z");
    fs::write(
        &e.eve,
        format!(
            "{{\"timestamp\":\"{old}\",\"event_type\":\"stats\",\"host\":\"suricata\",\"stats\":{{}}}}\n"
        ),
    )
    .unwrap();
    let (tx, h) = e.spawn(Some(StartAt::Beginning), 10_000);
    wait_for(|| e.health.snapshot().caught_up).await;
    let s = e.health.snapshot();
    assert_eq!(s.ingest_lag_secs, Some(0.0), "at the end of the file");
    let first = s.last_event_age_secs.unwrap();
    assert!((5.0..10.0).contains(&first), "{first}");
    assert_eq!(e.health.events_total.load(Ordering::Relaxed), 0);
    // Nothing more is written: the age keeps growing, the lag stays 0.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let s = e.health.snapshot();
    assert!(s.caught_up);
    assert_eq!(s.ingest_lag_secs, Some(0.0));
    let later = s.last_event_age_secs.unwrap();
    assert!(later >= first + 0.35, "{first} -> {later}");
    tx.send(true).unwrap();
    h.await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn over_long_line_counted_as_skipped() {
    let e = env();
    fs::write(
        &e.eve,
        format!("{}{}\n{}", flow_line(1), huge_line(), flow_line(2)),
    )
    .unwrap();
    e.run_until(Some(StartAt::Beginning), |e| {
        e.count("SELECT count(*) FROM flows") >= 2
    })
    .await;
    assert_eq!(e.count("SELECT count(*) FROM flows"), 2);
    let snap = e.health.snapshot();
    assert_eq!(snap.skipped_lines, 1);
    assert_eq!(snap.skip_example.as_deref(), Some(LONG_LINE_EXAMPLE));
    assert_eq!(LONG_LINE_EXAMPLE, "ligne de plus de 16 Mio");
}

// ------------------------------------------------------ Fix round 2 tests

/// Starts a tailer on `p` holding `before`, then rotates: `p` → `p.1`, new
/// `p` holding `new`, and reads the new file's lines.
fn rotated_tailer(p: &Path, before: &str, new: &str, grace: Duration) -> Tailer {
    append(p, before);
    let mut t = Tailer::open(p, StartAt::Beginning).unwrap();
    t.set_rotation_grace(grace);
    t.read_available(100, usize::MAX).unwrap();
    fs::rename(p, rotated(p, 1)).unwrap();
    append(p, new);
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), [new.trim_end()]);
    assert_eq!(c.oversized, 0);
    t
}

#[test]
fn grace_drain_hands_out_every_line_under_tight_limits() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    let mut t = rotated_tailer(&p, "a\n", "n\n", Duration::from_secs(60));
    // More than 16 MiB of short lines land in the rotated file late.
    let n = 90_000;
    let late: String = (0..n).map(|i| format!("{i:0>199}\n")).collect();
    assert!(late.len() > 16 * 1024 * 1024);
    append(&rotated(&p, 1), &late);

    let mut got = Vec::with_capacity(n);
    let mut oversized = 0;
    for _ in 0..(n / 10 + 10) {
        let c = t.read_available(10, usize::MAX).unwrap();
        assert!(c.lines.len() <= 10);
        oversized += c.oversized;
        got.extend(strs(&c));
        if got.len() >= n {
            break;
        }
    }
    let want: Vec<String> = (0..n).map(|i| format!("{i:0>199}")).collect();
    assert_eq!(got.len(), n, "every line exactly once");
    assert!(got == want, "in order, none lost or repeated");
    assert_eq!(oversized, 0);
}

#[test]
fn over_long_line_across_rotation_counted_once() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    // The old file ends inside an over-long line when it is rotated.
    let mut t = rotated_tailer(
        &p,
        &format!("a\n{}", huge_line()),
        "n\n",
        Duration::from_millis(200),
    );
    // The writer completes it late, then writes one more line.
    append(&rotated(&p, 1), "tail\nlate\n");
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(strs(&c), ["late"]);
    assert_eq!(c.oversized, 1);
    std::thread::sleep(Duration::from_millis(250));
    let c = t.read_available(100, usize::MAX).unwrap();
    assert!(c.lines.is_empty());
    assert_eq!(c.oversized, 0, "not counted again when the grace ends");
}

#[test]
fn over_long_line_never_completed_counted_at_grace_end() {
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    let mut t = rotated_tailer(
        &p,
        &format!("a\n{}", huge_line()),
        "n\n",
        Duration::from_millis(100),
    );
    std::thread::sleep(Duration::from_millis(150));
    let c = t.read_available(100, usize::MAX).unwrap();
    assert!(c.lines.is_empty());
    assert_eq!(c.oversized, 1);
    let c = t.read_available(100, usize::MAX).unwrap();
    assert_eq!(c.oversized, 0);
}

#[test]
fn checkpoint_inode_rotated_out_starts_at_oldest_generation() {
    // Stopped for days: the checkpointed file went past `.3` and was
    // deleted; every surviving generation is newer and unread.
    let dir = TempDir::new().unwrap();
    let p = dir.path().join("eve.json");
    append(&rotated(&p, 3), "o3\n");
    append(&rotated(&p, 2), "o2\n");
    append(&rotated(&p, 1), "o1\n");
    append(&p, "cur\n");
    let cp = netmap_server::store::Checkpoint {
        path: p.to_str().unwrap().into(),
        inode: ino(&p) + 1_000_000,
        offset: 2,
    };
    let mut t = Tailer::open(&p, StartAt::Checkpoint(cp)).unwrap();
    let (lines, last) = read_n(&mut t, 4);
    assert_eq!(lines, ["o3", "o2", "o1", "cur"]);
    assert_eq!(last.checkpoint.inode, ino(&p));
}

#[test]
fn future_dated_line_does_not_hide_a_stall() {
    let dir = TempDir::new().unwrap();
    let h = HealthCounters::new(dir.path());
    // Clock skew: a live line one hour ahead.
    h.record_commit(0, Some(chrono::Utc::now() + chrono::Duration::hours(1)));
    let first = h.snapshot().last_event_age_secs.unwrap();
    assert!(first < 1.0, "{first}");
    std::thread::sleep(Duration::from_millis(300));
    let snap = h.snapshot();
    assert!(!snap.caught_up);
    assert_eq!(snap.ingest_lag_secs, snap.last_event_age_secs);
    let later = snap.last_event_age_secs.unwrap();
    assert!(later >= first + 0.25, "{first} -> {later}");
}
