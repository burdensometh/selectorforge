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
    assert_eq!(result.stats.candidates, 1);
    assert_eq!(result.stats.checked_rows, 1);
    assert_eq!(result.stats.false_positives, 0);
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
fn batch_removals_shrink_review_scope_and_survive_compaction() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    let mut first = String::new();
    for n in 1..=8 {
        first.push_str(&format!("put\tlab\tr{n}\tmissing\tbody-{n}\ttag=hot\tgrp=a\n"));
    }
    first.push_str("put\tlab\tz9\tmissing\tbody-z\tgrp=a\n");
    let rounds = [
        first,
        "put\tlab\tr1\t@1\tbody-1b\tgrp=a\nput\tlab\tr2\t@1\tbody-2b\tgrp=a\nput\tlab\tr3\t@1\tbody-3b\tgrp=a\nput\tlab\tr4\t@1\tbody-4b\tgrp=a\ndelete\tlab\tr5\t@1\n".to_owned(),
        "delete\tlab\tr6\t@1\nput\tlab\tr7\t@1\tbody-7c\tgrp=a\nput\tlab\tr2\t@2\tbody-2c\ttag=hot\tgrp=a\n".to_owned(),
    ];
    for (round, lines) in rounds.iter().enumerate() {
        let path = dir.0.join(format!("round{round}.tsv"));
        fs::write(&path, lines).unwrap();
        dir.ok(&["apply", path.to_str().unwrap()]);
        dir.ok(&["flush"]);
    }

    let hot = || Query::new(KeyWindow::new("lab").unwrap(), parse("(eq tag hot)").unwrap()).unwrap();
    let db = Database::open(&dir.0);
    let view = db.snapshot().unwrap();
    assert_eq!(view.sequence(), 3);

    // Only the rows still carrying the attribute are reviewed: r8 was never
    // touched and r2 was re-added in a later segment than its removal.
    let latest = hot().page(&view, 50).unwrap();
    assert_eq!(keys(&latest), ["r2", "r8"]);
    assert_eq!(latest.stats.candidates, 2);
    assert_eq!(latest.stats.checked_rows, 2);
    assert_eq!(latest.stats.false_positives, 0);
    assert_eq!(latest.stats.physical.segment_runs, 3);
    assert_eq!(latest.stats.physical.events, 16);

    // Earlier snapshots keep the complete result of their generation.
    let at2 = view.at(2).unwrap();
    let middle = hot().page(&at2, 50).unwrap();
    assert_eq!(keys(&middle), ["r6", "r7", "r8"]);
    assert_eq!(middle.stats.candidates, 3);
    assert_eq!(middle.stats.checked_rows, 3);
    assert_eq!(middle.stats.false_positives, 0);
    let at1 = view.at(1).unwrap();
    let initial = hot().page(&at1, 50).unwrap();
    assert_eq!(initial.stats.matches, 8);
    assert_eq!(initial.stats.candidates, 8);
    assert_eq!(initial.stats.checked_rows, 8);

    let count = hot().count(&view).unwrap();
    assert_eq!(count.stats.matches, 2);
    assert_eq!(count.stats.checked_rows, 2);

    // The query candidate set agrees with the membership reconciliation scope.
    let term = Term::new("lab", "tag", "hot").unwrap();
    assert_eq!(view.index().membership(&term, 3).unwrap().len(), 2);
    assert!(view.reconcile_membership("lab", [term], 4).unwrap().consistent());
    assert!(view.audit(3).consistent());

    // Compaction rewrites the same events into one run; results and review
    // scope are identical before and after the merge.
    db.maintain(Maintenance::Compact).unwrap();
    db.collect().unwrap();
    let reopened = Database::open(&dir.0).snapshot().unwrap();
    let merged = hot().page(&reopened, 50).unwrap();
    assert_eq!(keys(&merged), ["r2", "r8"]);
    assert_eq!(merged.stats.candidates, 2);
    assert_eq!(merged.stats.checked_rows, 2);
    assert_eq!(merged.stats.false_positives, 0);
    assert_eq!(merged.stats.physical.segment_runs, 1);
    assert_eq!(merged.stats.physical.events, 16);
    let reopened_at2 = reopened.at(2).unwrap();
    assert_eq!(keys(&hot().page(&reopened_at2, 50).unwrap()), ["r6", "r7", "r8"]);
    let reopened_at1 = reopened.at(1).unwrap();
    assert_eq!(hot().page(&reopened_at1, 50).unwrap().stats.matches, 8);
    assert!(reopened.audit(3).consistent());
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
