use selectorforge::journal::Tail;
use selectorforge::posting::Term;
use selectorforge::primary::{Batch, Check, Fields, Key, KeyWindow, Operation, Row};
use selectorforge::recovery::{Database, Maintenance};
use selectorforge::segment::Side;
use selectorforge::select::{Query, Walk, parse};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const CLI: &str = env!("CARGO_BIN_EXE_selectorforge");
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Arena(PathBuf);

impl Arena {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir();
        for attempt in 0..1000 {
            let path = root.join(format!("selectorforge-test-{}-{n}-{attempt}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("temporary database: {error}"),
            }
        }
        panic!("could not allocate test directory");
    }

    fn command(&self) -> Command {
        let mut child = Command::new(CLI);
        child.arg("--db").arg(&self.0);
        child
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("fixtures").join(name)
}

fn term(namespace: &str, color: &str) -> Term {
    Term::new(namespace, "color", color).unwrap()
}

fn red() -> Query {
    Query::new(KeyWindow::new("lab").unwrap(), parse("(eq color red)").unwrap()).unwrap()
}

fn keys(page: &selectorforge::select::Page<'_>) -> Vec<String> {
    page.rows.iter().map(|version| version.row.as_ref().unwrap().key.id().to_owned()).collect()
}

#[test]
fn independent_writes_segments_and_old_views() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    assert_eq!(db.snapshot().unwrap().status().head, 0);
    assert!(dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]).contains("\"sequence\":1"));
    dir.ok(&["flush"]);
    let first = db.snapshot().unwrap();
    assert_eq!(keys(&red().page(&first, 10).unwrap()), ["a", "c"]);
    let mut walk = Walk::new(first.clone(), red(), 1).unwrap();
    assert_eq!(walk.step().unwrap().keys[0].id(), "a");

    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    let second = Database::open(&dir.0).snapshot().unwrap();
    let result = red().page(&second, 10).unwrap();
    assert_eq!(keys(&result), ["d"]);
    assert_eq!(result.stats.candidates, 3);
    assert_eq!(result.stats.false_positives, 2);
    assert_eq!(result.stats.physical.segment_runs, 2);
    assert_eq!(result.stats.physical.events, 5);

    let rest = walk.step().unwrap();
    assert!(rest.state.complete);
    assert_eq!(rest.keys[0].id(), "c");
    assert_eq!(rest.state.snapshot, 1);
    assert_eq!(second.index().membership(&term("annex", "red"), 2).unwrap().len(), 1);
    let audit = second.reconcile_membership("lab", [term("lab", "red"), term("lab", "blue")], 2).unwrap();
    assert!(audit.consistent());
    assert_eq!(audit.rows_examined, 3);

    let conflict = dir.run(&["apply", fixture("conflict.tsv").to_str().unwrap()]);
    assert_eq!(conflict.status.code(), Some(3));
    assert_eq!(db.snapshot().unwrap().archive(), second.archive());

    let manifest = db.maintain(Maintenance::Compact).unwrap();
    assert_eq!(manifest.runs().len(), 1);
    assert_eq!(manifest.through(Side::Rows), 2);
    assert_eq!(manifest.through(Side::Postings), 2);
    assert_eq!(db.collect().unwrap().len(), 4);
    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert!(reopened.audit(2).consistent());
    assert_eq!(keys(&red().page(&reopened.at(1).unwrap(), 10).unwrap()), ["a", "c"]);
    assert_eq!(keys(&red().page(&first, 10).unwrap()), ["a", "c"]);
    assert_eq!(keys(&red().page(&reopened, 10).unwrap()), ["d"]);

    let inventory = db.inventory().unwrap();
    assert_eq!((inventory.rows.live.files, inventory.index.live.files), (1, 1));
    assert_eq!((inventory.rows.replayed_records, inventory.index.replayed_records), (0, 0));
    assert_eq!(inventory.rows.stored_records, 7);
}

#[test]
fn first_unsealed_frames_never_become_partial_rows() {
    for (point, tail, committed) in [
        ("partial-body", "partial-frame", false),
        ("body-synced", "unsealed", false),
        ("partial-seal", "partial-seal", false),
        ("seal-synced", "clean", true),
    ] {
        let dir = Arena::new();
        dir.ok(&["init"]);
        dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);

        let stop = dir.run(&["--stop", point, "apply", fixture("revision2.tsv").to_str().unwrap()]);
        assert_eq!(stop.status.code(), Some(86), "{}", String::from_utf8_lossy(&stop.stderr));
        assert!(String::from_utf8_lossy(&stop.stderr).contains(&format!("READY {point}")));
        let db = Database::open(&dir.0);
        let view = db.snapshot().unwrap();
        let expect = if committed { 2 } else { 1 };
        assert_eq!(view.sequence(), expect);
        assert_eq!(view.status().row_watermark, 1);
        assert_eq!(view.status().posting_watermark, 1);
        assert_eq!(view.archive().tail.label(), tail);
        assert_eq!(view.archive().tail != Tail::Clean, !committed);
        assert_eq!(view.get(&Key::new("lab", "d").unwrap()).is_some(), committed);
        let member_count = view.index().membership(&term("lab", "red"), expect).unwrap().len();
        assert_eq!(member_count, if committed { 1 } else { 2 });
        assert!(view.audit(1).consistent());
        let removed = db.trim_tail().unwrap();
        assert_eq!(removed > 0, !committed);
        assert_eq!(db.trim_tail().unwrap(), 0);
        let head = db.snapshot().unwrap();
        assert_eq!(head.archive().tail, Tail::Clean);
        assert_eq!(head.sequence(), expect);
    }
}

#[test]
fn physical_pair_publication_uses_one_manifest() {
    for point in ["rows-installed", "postings-installed", "manifest-staged", "manifest-published"] {
        let dir = Arena::new();
        dir.ok(&["init"]);
        dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);
        dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);

        let stop = dir.run(&["--stop", point, "flush"]);
        assert_eq!(stop.status.code(), Some(86), "{}", String::from_utf8_lossy(&stop.stderr));
        let db = Database::open(&dir.0);
        let reopened = db.snapshot().unwrap();
        let expected = if point == "manifest-published" { 2 } else { 1 };
        assert_eq!(reopened.status().row_watermark, expected);
        assert_eq!(reopened.status().posting_watermark, expected);
        assert_eq!(reopened.sequence(), 2);
        assert_eq!(keys(&red().page(&reopened, 20).unwrap()), ["d"]);
        assert!(db.snapshot().unwrap().audit(2).consistent());
        let manifest = db.maintain(Maintenance::Flush).unwrap();
        assert_eq!(manifest.through(Side::Rows), 2);
        assert_eq!(manifest.through(Side::Postings), 2);
    }
}

#[test]
fn conditional_process_writers_and_readers_agree_on_commit() {    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["put", "lab", "a", "missing", "baseline", "color=red"]);
    let db = Database::open(&dir.0);
    let old = db.snapshot().unwrap();

    let mut a = dir.command();
    let mut b = dir.command();
    a.args(["put", "lab", "a", "@1", "winner-a", "color=amber"]);
    b.args(["put", "lab", "a", "@1", "winner-b", "color=blue"]);
    let first = std::thread::spawn(move || a.output().unwrap());
    let second = std::thread::spawn(move || b.output().unwrap());
    let mut codes = [first.join().unwrap().status.code(), second.join().unwrap().status.code()];
    codes.sort();
    assert_eq!(codes, [Some(0), Some(3)]);
    assert_eq!(db.snapshot().unwrap().sequence(), 2);
    assert_eq!(keys(&red().page(&old, 1).unwrap()), ["a"]);
    assert!(red().page(&db.snapshot().unwrap(), 1).unwrap().rows.is_empty());

    let mut batch = Batch::default();
    let key = Key::new("lab", "a").unwrap();
    let row = Row::new(key, Fields::default(), "plain").unwrap();
    batch.add(Operation::Put { row, check: Check::At(2) }).unwrap();
    assert_eq!(db.commit(&batch).unwrap().sequence, 3);
}

#[test]
fn retention_keeps_baseline_and_shrinks_both_streams() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    let db = Database::open(&dir.0);
    let full = db.snapshot().unwrap();
    assert_eq!(full.retained(), 0);
    assert_eq!(full.status().row_events, 7);
    let before_pressure = db.inventory().unwrap();
    assert_eq!(before_pressure.rows.stored_records, 7);

    // Boundary 2: `a` was red at 1 and is blue at 2, `c` was deleted at 2, `b` was
    // already blue before the boundary, and `d`/annex-a are only introduced after it.
    let old = db.snapshot().unwrap();
    let manifest = db.retain(2).unwrap();
    assert_eq!(manifest.retained(), 2);
    assert_eq!(manifest.runs().len(), 1);
    assert_eq!(manifest.through(Side::Rows), 2);
    assert_eq!(manifest.through(Side::Postings), 2);

    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(reopened.retained(), 2);
    assert!(reopened.audit(4).consistent());

    // Results at or after the boundary stay exact, including an pre-boundary
    // attribute that is still effective and a deletion that stays deleted.
    assert_eq!(keys(&red().page(&reopened.at(2).unwrap(), 20).unwrap()), ["d"]);
    assert_eq!(keys(&red().page(&reopened, 20).unwrap()), ["d"]);
    assert!(reopened.get(&Key::new("lab", "c").unwrap()).is_some_and(|version| !version.present()));
    assert_eq!(reopened.index().membership(&term("lab", "amber"), 2).unwrap().len(), 1);
    assert_eq!(reopened.index().membership(&term("lab", "blue"), 2).unwrap().len(), 2);

    // Re-insertion after the boundary is exact too (c was deleted at 2 then
    // restored at 3).
    dir.ok(&["put", "lab", "c", "missing", "gamma restored", "color=red"]);
    let latest = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(keys(&red().page(&latest, 20).unwrap()), ["c", "d"]);

    // Below the boundary is explicitly rejected rather than silently wrong.
    let stale = dir.run(&["find", "lab", "(eq color red)", "--at", "1"]);
    assert_eq!(stale.status.code(), Some(4), "{}", String::from_utf8_lossy(&stale.stderr));
    assert!(String::from_utf8_lossy(&stale.stderr).contains("retained boundary 2"));
    assert_eq!(reopened.at(1).unwrap_err().code(), "unavailable");
    assert_eq!(reopened.at(0).unwrap_err().code(), "unavailable");

    // Physical shrink is real: both sorted files drop records they no longer need.
    let after = db.inventory().unwrap();
    assert!(after.rows.stored_records < before_pressure.rows.stored_records);
    assert!(after.index.stored_records < before_pressure.index.stored_records);
    assert_eq!(after.rows.replayed_records, after.archive.row_events - after.rows.stored_records);
    assert_eq!(after.index.replayed_records, after.archive.posting_events - after.index.stored_records);

    // An already-open older view keeps reading to completion from the snapshot it
    // captured before retention ran.
    let mut walk = Walk::new(old.at(1).unwrap(), red(), 1).unwrap();
    assert_eq!(walk.step().unwrap().keys[0].id(), "a");
    let rest = walk.step().unwrap();
    assert!(rest.state.complete);
    assert_eq!(rest.keys[0].id(), "c");
    assert_eq!(keys(&red().page(&old, 20).unwrap()), ["d"]);
    assert_eq!(keys(&red().page(&old.at(1).unwrap(), 20).unwrap()), ["a", "c"]);

    // Conditional writes that span the boundary still resolve from the baseline.
    dir.ok(&["put", "lab", "b", "@1", "beta revised", "color=green"]);
    let head = db.snapshot().unwrap();
    assert_eq!(head.sequence(), 4);
    assert_eq!(keys(&red().page(&head, 20).unwrap()), ["c", "d"]);

    // `collect` reclaims every superseded generation file.
    let removed = db.collect().unwrap();
    assert!(removed.iter().any(|file| file.generation < after.generation));
}

#[test]
fn retention_refuses_boundaries_it_cannot_serve() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    let db = Database::open(&dir.0);

    let above = dir.run(&["retain", "2"]);
    assert_eq!(above.status.code(), Some(4), "{}", String::from_utf8_lossy(&above.stderr));
    assert!(db.retain(1).is_ok());
    let below = dir.run(&["retain", "0"]);
    assert_eq!(below.status.code(), Some(3), "{}", String::from_utf8_lossy(&below.stderr));
    assert!(db.retain(1).is_ok());
    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(reopened.retained(), 1);
    assert_eq!(keys(&red().page(&reopened, 20).unwrap()), ["a", "c"]);
    assert!(reopened.at(0).unwrap_err().code() == "unavailable");
}
