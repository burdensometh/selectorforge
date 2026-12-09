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

/// Flip a byte inside a materialized posting segment so its checksum fails.
fn corrupt_postings(dir: &Arena, generation: u64) {
    let name = format!("seg-{generation:020}-postings.sst");
    let path = dir.0.join(name);
    let mut bytes = fs::read(&path).unwrap();
    // The first frame is the header; the second frame is a data record.
    // Corrupt a payload byte in the middle so the frame CRC no longer matches.
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xff;
    fs::write(&path, &bytes).unwrap();
}

#[test]
fn damaged_index_keeps_rows_writable_and_reports_attributes_unavailable() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    corrupt_postings(&dir, 2);

    // Reopening must succeed: primary rows are authoritative and independent.
    let db = Database::open(&dir.0);
    let view = db.snapshot().unwrap();
    assert!(!view.index_available());
    assert_eq!(view.sequence(), 2);
    assert_eq!(view.status().row_watermark, 2);
    assert_eq!(view.status().posting_watermark, 0);
    // Primary reads are still exact.
    assert!(view.get(&Key::new("lab", "d").unwrap()).is_some());
    assert_eq!(view.history(&Key::new("lab", "a").unwrap()).len(), 2);

    // Attribute-backed queries cannot guarantee correctness: report unavailable.
    let err = red().page(&view, 10).err().expect("attribute query must fail");
    assert!(matches!(err, selectorforge::Error::Unavailable(_)), "{err:?}");
    let err = view.index().membership(&term("lab", "red"), 2).err().expect("members must fail");
    assert!(matches!(err, selectorforge::Error::Unavailable(_)));
    let err = view.index().trace(&term("lab", "red"), 2, None, 10).err().expect("trace must fail");
    assert!(matches!(err, selectorforge::Error::Unavailable(_)));
    assert!(view.audit_checked(1).is_err());

    // The whole-row selector `all` does not consult postings and stays correct.
    let all = selectorforge::select::Query::new(
        KeyWindow::new("lab").unwrap(),
        selectorforge::select::Expression::All,
    ).unwrap();
    let page = all.page(&view, 10).unwrap();
    assert_eq!(keys(&page), ["a", "b", "d"]);

    // Writes still advance while the index is degraded.
    let receipt = dir.ok(&["put", "lab", "e", "missing", "epsilon", "color=green"]);
    assert!(receipt.contains("\"sequence\":3"));
    let view = db.snapshot().unwrap();
    assert_eq!(view.sequence(), 3);
    assert!(view.get(&Key::new("lab", "e").unwrap()).is_some());
    assert!(!view.index_available());

    // The status response advertises the degraded index.
    let status = dir.ok(&["status"]);
    assert!(status.contains("\"index_available\":false"));

    // Publishing while the index is unavailable would push the posting
    // watermark past queryable data, so flush/compact are refused until a
    // rebuild has restored the index.
    let flush = dir.run(&["flush"]);
    assert_eq!(flush.status.code(), Some(4), "{}", String::from_utf8_lossy(&flush.stderr));
    let compact = dir.run(&["compact"]);
    assert_eq!(compact.status.code(), Some(4));
}

#[test]
fn rebuild_restores_index_including_concurrent_commits_and_old_snapshots() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    corrupt_postings(&dir, 2);

    // A genuine commit lands after the index broke but before the rebuild.
    dir.ok(&["put", "lab", "e", "missing", "epsilon", "color=green"]);

    // The rebuild must fold in that committed transaction and restore a full,
    // self-consistent posting history derived from the primary rows.
    let rebuilt = dir.ok(&["rebuild"]);
    assert!(rebuilt.contains("\"kind\":\"rebuild\""));
    assert!(rebuilt.contains("\"posting_watermark\":3"));

    let db = Database::open(&dir.0);
    let view = db.snapshot().unwrap();
    assert!(view.index_available());
    assert_eq!(view.status().posting_watermark, 3);
    assert!(view.audit_checked(4).unwrap().consistent());
    assert!(view.reconcile_membership("lab", [term("lab", "red"), term("lab", "green")], 3).unwrap().consistent());

    // A rebuilt-index snapshot reads the attributes as they were at each past
    // sequence; the freshly written commit appears only at its own sequence.
    assert_eq!(keys(&red().page(&view.at(1).unwrap(), 10).unwrap()), ["a", "c"]);
    assert_eq!(keys(&red().page(&view.at(2).unwrap(), 10).unwrap()), ["d"]);
    assert_eq!(view.index().membership(&term("lab", "green"), 2).unwrap().len(), 0);
    assert_eq!(view.index().membership(&term("lab", "green"), 3).unwrap().len(), 1);

    // A snapshot captured right after the rebuild keeps answering the view it
    // captured even while newer writes land. The rebuild already included the
    // commit that arrived before it; the commit after it is visible only newer.
    dir.ok(&["put", "lab", "f", "missing", "zeta", "color=red"]);
    let newer = db.snapshot().unwrap();
    assert_eq!(newer.sequence(), 4);
    assert_eq!(keys(&red().page(&newer, 10).unwrap()), ["d", "f"]);
    assert_eq!(keys(&red().page(&view, 10).unwrap()), ["d"]);
    assert_eq!(keys(&red().page(&view.at(1).unwrap(), 10).unwrap()), ["a", "c"]);
    assert!(view.status().index_available);
}

#[test]
fn interrupted_rebuild_leaves_a_retryable_or_complete_index() {
    for point in ["rows-installed", "postings-installed", "manifest-staged", "manifest-published"] {
        let dir = Arena::new();
        dir.ok(&["init"]);
        dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);
        dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);
        corrupt_postings(&dir, 2);

        let stop = dir.run(&["--stop", point, "rebuild"]);
        assert_eq!(stop.status.code(), Some(86), "{point}: {}", String::from_utf8_lossy(&stop.stderr));

        let db = Database::open(&dir.0);
        let view = db.snapshot().unwrap();
        let published = point == "manifest-published";
        // The advertised watermark never runs ahead of what can actually be
        // queried: only a fully published manifest exposes the new index.
        if published {
            assert!(view.index_available(), "{point}");
            assert_eq!(view.status().posting_watermark, 2);
            assert_eq!(keys(&red().page(&view, 10).unwrap()), ["d"]);
            assert!(view.audit_checked(2).unwrap().consistent());
        } else {
            assert!(!view.index_available(), "{point}");
            assert_eq!(view.status().posting_watermark, 0);
            let err = red().page(&view, 10).err().expect("degraded");
            assert!(matches!(err, selectorforge::Error::Unavailable(_)));
            // A retry completes the rebuild and yields a correct index.
            dir.ok(&["rebuild"]);
            let retried = db.snapshot().unwrap();
            assert!(retried.index_available());
            assert_eq!(retried.status().posting_watermark, 2);
            assert!(retried.audit_checked(2).unwrap().consistent());
        }
    }
}

#[test]
fn concurrent_commit_during_rebuild_is_folded_into_the_index() {
    // Real processes: one rebuilds the damaged index while another commits.
    // Whichever interleaving the file lock produces, the commit must survive,
    // the rebuild must succeed, and the final index must agree with the rows.
    for _ in 0..8 {
        let dir = Arena::new();
        dir.ok(&["init"]);
        dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);
        dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
        dir.ok(&["flush"]);
        corrupt_postings(&dir, 2);

        let left = dir.command();
        let right = dir.command();
        let mut rebuild = left;
        rebuild.args(["rebuild"]);
        let mut write = right;
        write.args(["put", "lab", "g", "missing", "eta", "color=green"]);
        let a = std::thread::spawn(move || rebuild.output().unwrap());
        let b = std::thread::spawn(move || write.output().unwrap());
        let rebuild_out = a.join().unwrap();
        let write_out = b.join().unwrap();
        assert!(rebuild_out.status.success(), "rebuild: {}", String::from_utf8_lossy(&rebuild_out.stderr));
        assert!(write_out.status.success(), "write: {}", String::from_utf8_lossy(&write_out.stderr));

        let db = Database::open(&dir.0);
        let view = db.snapshot().unwrap();
        assert!(view.index_available());
        assert_eq!(view.sequence(), 3);
        assert!(view.get(&Key::new("lab", "g").unwrap()).is_some());
        assert!(view.audit_checked(4).unwrap().consistent());
        assert_eq!(view.index().membership(&term("lab", "green"), 3).unwrap().len(), 1);
        assert_eq!(keys(&red().page(&view.at(1).unwrap(), 10).unwrap()), ["a", "c"]);
    }
}
