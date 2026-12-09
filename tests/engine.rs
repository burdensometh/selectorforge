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

fn query(selector: &str) -> Query {
    Query::new(KeyWindow::new("lab").unwrap(), parse(selector).unwrap()).unwrap()
}

fn put(db: &Database, id: &str, check: Check, body: &str, pairs: &[(&str, &str)]) {
    let row = Row::new(
        Key::new("lab", id).unwrap(),
        Fields::from_pairs(pairs.iter().map(|(field, value)| ((*field).to_owned(), (*value).to_owned()))).unwrap(),
        body,
    )
    .unwrap();
    let mut batch = Batch::default();
    batch.add(Operation::Put { row, check }).unwrap();
    db.commit(&batch).unwrap();
}

fn delete(db: &Database, id: &str, check: Check) {
    let mut batch = Batch::default();
    batch.add(Operation::Delete { key: Key::new("lab", id).unwrap(), check }).unwrap();
    db.commit(&batch).unwrap();
}

fn ids(page: &selectorforge::select::Page<'_>) -> Vec<String> {
    page.rows.iter().map(|version| version.row.as_ref().unwrap().key.id().to_owned()).collect()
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
fn prefix_selector_uses_only_matching_term_ranges_across_segments() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();

    // Sequence 1: row a carries two values sharing the prefix, row b shares
    // only the field, row c carries another prefixed value.
    put(&db, "a", Check::Missing, "alpha", &[
        ("tag", "sensor-1"), ("tag", "sensor-2"), ("color", "red"),
    ]);
    put(&db, "b", Check::Missing, "beta", &[("tag", "switch-1"), ("color", "red")]);
    put(&db, "c", Check::Missing, "gamma", &[("tag", "sensor-3"), ("color", "blue")]);
    db.maintain(Maintenance::Flush).unwrap();
    let first = db.snapshot().unwrap().at(3).unwrap();

    let prefix = || query("(prefix tag sensor-)");

    // At the first materialized snapshot, three posting events carry the
    // prefix and row a still produces one candidate despite two matching values.
    let page = prefix().page(&first, 50).unwrap();
    assert_eq!(ids(&page), ["a", "c"]);
    assert_eq!(page.stats.candidates, 2);
    assert_eq!(page.stats.matches, 2);
    assert_eq!(page.stats.physical.events, 3);
    assert_eq!(page.stats.physical.segment_runs, 1);
    assert!(!page.stats.scanned);

    // Sequence 4 rewrites c inside the prefix range and sequence 5 adds d.
    put(&db, "c", Check::At(3), "gamma moved", &[("tag", "sensor-30"), ("color", "red")]);
    put(&db, "d", Check::Missing, "delta", &[("tag", "sensor-4"), ("color", "blue")]);
    db.maintain(Maintenance::Flush).unwrap();

    // Later sequences delete d and add an out-of-prefix tag that must never be
    // examined by the prefix lookup; this run stays in the WAL replay.
    delete(&db, "d", Check::At(5));
    put(&db, "e", Check::Missing, "epsilon", &[("tag", "probe-1"), ("color", "red")]);
    put(&db, "f", Check::Missing, "phi", &[
        ("name", "传感器A"), ("name", "传感器AB"), ("color", "red"),
    ]);
    put(&db, "g", Check::Missing, "gimel", &[("name", "探测器C"), ("color", "blue")]);

    let head = db.snapshot().unwrap();
    let page = prefix().page(&head, 50).unwrap();
    assert_eq!(ids(&page), ["a", "c"]);
    assert_eq!(page.stats.candidates, 3);
    assert_eq!(page.stats.matches, 2);
    assert_eq!(page.stats.false_positives, 1);
    // Segment 1: 3 prefix events, segment 2: 3 (remove + two adds), replay: 1.
    // switch-1 and probe-1 events are outside the range and never counted.
    assert_eq!(page.stats.physical.events, 7);
    assert_eq!(page.stats.physical.runs, 3);
    assert_eq!(page.stats.physical.segment_runs, 2);

    // The earlier pinned snapshot remains exact after later updates and deletes.
    let old = prefix().page(&first, 50).unwrap();
    assert_eq!(ids(&old), ["a", "c"]);
    assert_eq!(old.stats.matches, 2);

    // Intersection with equality.
    let both = query("(and (prefix tag sensor-) (eq color red))");
    assert_eq!(ids(&both.page(&head, 50).unwrap()), ["a", "c"]);

    // Union merges candidate keys, then primary verification decides membership.
    let either = query("(or (prefix tag sensor-) (eq color red))");
    let union_page = either.page(&head, 50).unwrap();
    assert_eq!(ids(&union_page), ["a", "b", "c", "e", "f"]);
    assert_eq!(union_page.stats.false_positives, 1); // deleted d

    let explanation = either.explain(&head).unwrap();
    assert_eq!(explanation.len(), 2);
    let prefix_work = explanation.iter().find(|work| work.prefix).unwrap();
    assert_eq!(prefix_work.term.field(), "tag");
    assert_eq!(prefix_work.term.value(), "sensor-");
    assert_eq!(prefix_work.physical.events, 7);
    assert!(explanation.iter().filter(|work| !work.prefix).count() == 1);

    // Prefix range never pulls in neighboring terms: an exact lookup of the
    // out-of-prefix tag examines only its own single term's events.
    let outside = query("(eq tag probe-1)");
    assert_eq!(outside.explain(&head).unwrap()[0].physical.events, 1);

    // UTF-8 byte prefix: both Chinese values share the prefix and row f is
    // returned once; the differently prefixed row g never matches.
    let chinese = query("(prefix name 传感)");
    assert_eq!(ids(&chinese.page(&head, 50).unwrap()), ["f"]);
    assert!(!parse("(prefix name 探测)").unwrap().matches(
        &head.get(&Key::new("lab", "f").unwrap()).unwrap().row.as_ref().unwrap().fields
    ));

    // An empty value prefix spans the whole field block: every surviving row
    // with a tag attribute qualifies, regardless of its value's prefix.
    let all_tags = query("(prefix tag \"\")");
    assert_eq!(ids(&all_tags.page(&head, 50).unwrap()), ["a", "b", "c", "e"]);
    let early_tags = all_tags.page(&first, 50).unwrap();
    assert_eq!(ids(&early_tags), ["a", "b", "c"]);

    // Key window pagination applies on top of the indexed candidates.
    let paged = Query::new(
        KeyWindow::new("lab").unwrap().after("b").unwrap(),
        parse("(prefix tag sensor-)").unwrap(),
    )
    .unwrap();
    assert_eq!(ids(&paged.page(&head, 50).unwrap()), ["c"]);

    // Compaction consolidates the sorted segments without changing any view.
    db.maintain(Maintenance::Compact).unwrap();
    let reopened = Database::open(&dir.0).snapshot().unwrap();
    assert_eq!(ids(&prefix().page(&reopened, 50).unwrap()), ["a", "c"]);
    let compacted = prefix().page(&reopened, 50).unwrap();
    assert_eq!(compacted.stats.physical.segment_runs, 1);
    assert_eq!(ids(&prefix().page(&reopened.at(3).unwrap(), 50).unwrap()), ["a", "c"]);
    assert_eq!(ids(&chinese.page(&reopened, 50).unwrap()), ["f"]);
}
