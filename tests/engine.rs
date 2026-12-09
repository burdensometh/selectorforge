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

    fn write_batch(&self, name: &str, body: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::write(&path, body).unwrap();
        path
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
fn conditional_process_writers_and_readers_agree_on_commit() {
    let dir = Arena::new();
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
fn revert_restores_new_overwrite_and_delete_atomically() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    let db = Database::open(&dir.0);

    // Before reverting, seq 2 has overwritten a, deleted c, and created d.
    let moved = dir.ok(&["get", "lab", "a"]);
    assert!(moved.contains("\"body\":\"alpha moved\""));
    assert!(dir.ok(&["find", "lab", "(eq color red)"]).contains("\"id\":\"d\""));

    let reverted = dir.ok(&["revert", "2"]);
    assert!(reverted.contains("\"target\":2"));
    assert!(reverted.contains("\"already\":false"));
    assert!(reverted.contains("\"reverted\":true"));

    let view = db.snapshot().unwrap();
    assert_eq!(view.sequence(), 3);

    // a is restored to its pre-2 content and attributes.
    let alpha = dir.ok(&["get", "lab", "a"]);
    assert!(alpha.contains("\"body\":\"alpha original\""));
    assert!(alpha.contains("\"red\""));
    assert!(alpha.contains("\"amber\""));
    // c is resurrected and d is removed.
    let gamma = dir.ok(&["get", "lab", "c"]);
    assert!(gamma.contains("\"body\":\"gamma\""));
    let delta = dir.ok(&["get", "lab", "d"]);
    assert!(delta.contains("\"row\":null"));
    // Unrelated rows are untouched.
    assert!(dir.ok(&["get", "lab", "b"]).contains("\"body\":\"beta\""));

    // The original commit keeps its historical read view.
    let historical = db.snapshot().unwrap().at(2).unwrap();
    assert_eq!(keys(&red().page(&historical, 10).unwrap()), ["d"]);
    let before = db.snapshot().unwrap().at(1).unwrap();
    assert_eq!(keys(&red().page(&before, 10).unwrap()), ["a", "c"]);
    assert_eq!(keys(&red().page(&view, 10).unwrap()), ["a", "c"]);

    // Primary and posting streams stay consistent after the revert.
    assert!(view.audit(4).consistent());
    let report = view.reconcile_membership("lab", [term("lab", "red")], 4).unwrap();
    assert!(report.consistent());

    // The revert relation survives a full reopen and is queryable.
    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(reopened.revert_of(2), Some(3));
    assert!(dir.ok(&["reverts"]).contains("\"target\":2"));
    assert!(dir.ok(&["ledger"]).contains("\"reverts\":2"));
}

#[test]
fn revert_rejects_any_touched_row_with_a_later_update() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);

    // A later update touches one row (d) that commit 2 also touched.
    let later = dir.write_batch("later.tsv", "put\tlab\td\t@2\tdelta later\tcolor=green\n");
    dir.ok(&["apply", later.to_str().unwrap()]);
    let head_before = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(head_before.sequence(), 3);

    let conflict = dir.run(&["revert", "2"]);
    assert_eq!(conflict.status.code(), Some(3));
    let message = String::from_utf8_lossy(&conflict.stderr);
    assert!(message.contains("cannot revert commit 2"), "{message}");

    // Every row the target touched is left exactly as it was.
    let after = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(after.sequence(), 3);
    assert_eq!(after.archive(), head_before.archive());
    assert!(dir.ok(&["get", "lab", "a"]).contains("\"body\":\"alpha moved\""));
    assert!(dir.ok(&["get", "lab", "c"]).contains("\"row\":null"));
    assert!(dir.ok(&["get", "lab", "d"]).contains("\"body\":\"delta later\""));
    assert!(dir.ok(&["get", "lab", "d"]).contains("\"green\""));
    assert_eq!(after.revert_of(2), None);

    // Unrelated rows can still be written independently.
    dir.ok(&["put", "lab", "e", "missing", "epsilon", "color=blue"]);
    assert_eq!(Database::open(&dir.0).snapshot().unwrap().sequence(), 4);
}

#[test]
fn revert_is_atomic_across_wal_stop_points() {
    for (point, committed) in [
        ("partial-body", false),
        ("body-synced", false),
        ("partial-seal", false),
        ("seal-synced", true),
    ] {
        let dir = Arena::new();
        dir.ok(&["init"]);
        dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
        dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);

        let stop = dir.run(&["--stop", point, "revert", "2"]);
        assert_eq!(stop.status.code(), Some(86), "{}", String::from_utf8_lossy(&stop.stderr));
        let db = Database::open(&dir.0);
        let view = db.snapshot().unwrap();
        if committed {
            assert_eq!(view.sequence(), 3);
            assert_eq!(view.revert_of(2), Some(3));
            assert!(dir.ok(&["get", "lab", "a"]).contains("\"body\":\"alpha original\""));
        } else {
            assert_eq!(view.sequence(), 2);
            assert_eq!(view.revert_of(2), None);
            assert!(dir.ok(&["get", "lab", "a"]).contains("\"body\":\"alpha moved\""));
        }

        // After trimming any incomplete tail, a fresh revert succeeds exactly
        // once and the original historical view is preserved.
        db.trim_tail().unwrap();
        let out = dir.ok(&["revert", "2"]);
        if committed {
            assert!(out.contains("\"already\":true"));
        } else {
            assert!(out.contains("\"already\":false"));
            assert_eq!(Database::open(&dir.0).snapshot().unwrap().sequence(), 3);
        }
        let reverted = Database::open(&dir.0).snapshot().unwrap();
        assert_eq!(reverted.revert_of(2), Some(3));
        assert_eq!(keys(&red().page(&reverted.at(2).unwrap(), 10).unwrap()), ["d"]);
        assert_eq!(keys(&red().page(&reverted, 10).unwrap()), ["a", "c"]);
    }
}

#[test]
fn revert_survives_segment_publication_and_compaction() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["revert", "2"]);
    dir.ok(&["flush"]);
    dir.ok(&["compact"]);
    dir.ok(&["collect"]);

    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(reopened.sequence(), 3);
    assert_eq!(reopened.revert_of(2), Some(3));
    assert!(reopened.audit(4).consistent());
    assert_eq!(keys(&red().page(&reopened, 10).unwrap()), ["a", "c"]);
    assert_eq!(keys(&red().page(&reopened.at(2).unwrap(), 10).unwrap()), ["d"]);
    // Idempotency is rebuilt from the sealed WAL after compaction too.
    assert!(dir.ok(&["revert", "2"]).contains("\"already\":true"));
    assert_eq!(Database::open(&dir.0).snapshot().unwrap().sequence(), 3);
}

#[test]
fn reverting_twice_is_idempotent_even_after_reopen() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);

    let first = dir.ok(&["revert", "2"]);
    assert!(first.contains("\"already\":false"));
    let sequence = Database::open(&dir.0).snapshot().unwrap().sequence();
    assert_eq!(sequence, 3);

    // Simulate a lost receipt: drop the in-memory handle and reopen.
    drop(Database::open(&dir.0));
    let before = Database::open(&dir.0).snapshot().unwrap();
    let second = dir.ok(&["revert", "2"]);
    assert!(second.contains("\"already\":true"));
    assert!(second.contains("\"sequence\":3"));
    let after = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(after.archive(), before.archive());
    assert_eq!(after.sequence(), 3);
    assert!(dir.ok(&["revert", "2"]).contains("\"already\":true"));

    // A distinct target on an untouched history still writes a distinct
    // compensating commit.
    let other = Arena::new();
    other.ok(&["init"]);
    other.ok(&["put", "lab", "x", "missing", "one", "color=red"]);
    other.ok(&["put", "lab", "y", "missing", "two", "color=blue"]);
    let first = other.ok(&["revert", "1"]);
    assert!(first.contains("\"already\":false"));
    other.ok(&["revert", "2"]);
    assert!(other.ok(&["reverts"]).contains("\"target\":1"));
    assert!(other.ok(&["reverts"]).contains("\"target\":2"));
    let two = Database::open(&other.0).snapshot().unwrap();
    assert_eq!(two.revert_of(1), Some(3));
    assert_eq!(two.revert_of(2), Some(4));
    assert_eq!(two.sequence(), 4);

    // A revert commit cannot itself be reverted; the idempotent relation for
    // the original target stays unambiguous.
    let restricted = other.run(&["revert", "3"]);
    assert_eq!(restricted.status.code(), Some(3));
    assert_eq!(Database::open(&other.0).snapshot().unwrap().sequence(), 4);
}
