use selectorforge::journal::Tail;
use selectorforge::posting::Term;
use selectorforge::primary::{Batch, Check, Fields, Key, KeyWindow, Operation, Row};
use selectorforge::recovery::{Database, Maintenance};
use selectorforge::segment::Side;
use selectorforge::select::{Continuation, Query, Walk, parse};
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

/// The continuation round-trips through the CLI: a single `find` emits a
/// token; a fresh process can continue from that token alone, and the pages
/// join into one complete result with no gaps or duplicates.
#[test]
fn continuation_resumes_across_processes_without_gaps_or_duplicates() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);

    // Page through a selector one row at a time using only tokens.
    let mut seen = Vec::new();
    let first = dir.ok(&["find", "lab", "(eq color red)", "--limit", "1"]);
    let mut token = extract(&first, "token").to_owned();
    seen.extend(ids(&first));
    let mut guard = 0;
    loop {
        let next = dir.ok(&["find", "--token", &token]);
        seen.extend(ids(&next));
        let following = extract(&next, "token").to_owned();
        assert!(!following.is_empty(), "every page carries a next token");
        let complete = next.contains("\"complete\":true");
        token = following;
        if complete {
            break;
        }
        guard += 1;
        assert!(guard < 10, "pagination should terminate");
    }
    assert!(!seen.is_empty());
    assert_eq!(seen, ["a", "c"]);
}

/// A token minted at sequence 1 keeps returning the same view even after the
/// reader's process exits, writers commit later data, and the store flushes
/// and compacts. The result must not gain rows from newer data nor lose
/// rows that the original view contained.
#[test]
fn continuation_keeps_its_view_across_writes_flush_and_compact() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);

    let first = dir.ok(&["find", "lab", "(eq color red)", "--at", "1", "--limit", "1"]);
    let mut token = extract(&first, "token").to_owned();
    assert_eq!(ids(&first), ["a"]);

    // Later writers publish revision2 and reshape the store on disk.
    dir.ok(&["apply", fixture("revision2.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    dir.ok(&["compact"]);
    dir.ok(&["collect"]);

    // A separate process continues from the token alone.
    let second = dir.ok(&["find", "--token", &token]);
    assert!(second.contains("\"sequence\":1"));
    assert_eq!(ids(&second), ["c"]);
    token = extract(&second, "token").to_owned();
    assert!(second.contains("\"complete\":true"));

    // The finished token reports the same pinned view.
    let last = dir.ok(&["find", "--token", &token]);
    assert!(ids(&last).is_empty());
    assert!(last.contains("\"complete\":true"));
}

/// A continuation is bound to the database that minted it. Another database
/// with identical sequences and identical row keys must reject the token.
#[test]
fn continuation_is_rejected_by_a_different_database() {
    let source = Arena::new();
    source.ok(&["init"]);
    source.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    source.ok(&["flush"]);
    let page = source.ok(&["find", "lab", "(eq color red)", "--limit", "1"]);
    let token = extract(&page, "token").to_owned();

    // A second, independently initialized database receives the same rows
    // and sequences.
    let other = Arena::new();
    other.ok(&["init"]);
    other.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    other.ok(&["flush"]);
    assert!(other.ok(&["find", "lab", "(eq color red)"]).contains("\"id\":\"a\""));

    let rejected = other.run(&["find", "--token", &token]);
    assert_eq!(rejected.status.code(), Some(3), "{}", String::from_utf8_lossy(&rejected.stderr));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("not minted by this database"));
}

/// Supplying a namespace or selector that differs from the credential is an
/// explicit conflict, not a silently different query.
#[test]
fn continuation_rejects_divergent_namespace_or_selector() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);
    let page = dir.ok(&["find", "lab", "(eq color red)", "--limit", "1"]);
    let token = extract(&page, "token").to_owned();

    let wrong_namespace = dir.run(&["find", "annex", "(eq color red)", "--token", &token]);
    assert_eq!(wrong_namespace.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&wrong_namespace.stderr).contains("scoped to namespace"));

    let wrong_selector = dir.run(&["find", "lab", "(eq color blue)", "--token", &token]);
    assert_eq!(wrong_selector.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&wrong_selector.stderr).contains("selector differs"));

    // Repeating the original namespace and selector is accepted.
    let exact = dir.ok(&["find", "lab", "(eq color red)", "--token", &token]);
    assert_eq!(ids(&exact), ["c"]);
}

/// A durable token can reopen a walk inside a fresh serve session.
#[test]
fn walk_token_survives_session_restart() {
    let dir = Arena::new();
    dir.ok(&["init"]);
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);

    let session = format!(
        "walk-open\tw\tlab\t(eq color red)\t--limit\t1\nwalk-step\tw\nwalk-token\tw\nquit\n"
    );
    let output = run_serve(&dir, &session);
    let token = extract_last(&output, "token").to_owned();
    assert!(output.contains("\"id\":\"a\"") || output.contains("\"ids\":[\"a\"]"));

    // The reading process is gone; a new session resumes from the token.
    let resumed = run_serve(&dir, &format!("walk-resume\tr\t{token}\nwalk-step\tr\nquit\n"));
    assert!(resumed.contains("\"ids\":[\"c\"]"), "{resumed}");
    assert!(resumed.contains("\"complete\":true"));
}

fn run_serve(dir: &Arena, input: &str) -> String {
    use std::io::Write;
    let mut child = dir.command();
    child.arg("serve");
    child.stdin(std::process::Stdio::piped());
    child.stdout(std::process::Stdio::piped());
    child.stderr(std::process::Stdio::piped());
    let mut child = child.spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

fn extract<'a>(json: &'a str, key: &str) -> &'a str {
    let needle = format!("\"{key}\":\"");
    let start = json.find(&needle).unwrap_or_else(|| panic!("missing {key} in {json}")) + needle.len();
    let end = json[start..].find('"').unwrap();
    &json[start..start + end]
}

fn extract_last<'a>(json: &'a str, key: &str) -> &'a str {
    let needle = format!("\"{key}\":\"");
    let start = json.rfind(&needle).unwrap_or_else(|| panic!("missing {key} in {json}")) + needle.len();
    let end = json[start..].find('"').unwrap();
    &json[start..start + end]
}

fn ids(json: &str) -> Vec<String> {
    // Extract row ids from a find response's `rows` array.
    let field = "\"id\":\"";
    let mut out = Vec::new();
    let mut rest = json;
    while let Some(index) = rest.find(field) {
        let start = index + field.len();
        let end = rest[start..].find('"').unwrap();
        out.push(rest[start..start + end].to_owned());
        rest = &rest[start + end..];
    }
    out
}

/// The in-process API seals and opens continuations, rejects tampering, and
/// refuses a credential from a different database.
#[test]
fn continuation_round_trips_and_detects_tampering() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    dir.ok(&["apply", fixture("revision1.tsv").to_str().unwrap()]);
    dir.ok(&["flush"]);

    let view = db.snapshot().unwrap();
    let identity = db.identity().unwrap();
    let walk = Walk::new(view.clone(), red(), 1).unwrap();
    let token = walk.continuation(&identity).unwrap().encode(&identity).unwrap();
    let opened = Continuation::decode(&token, &identity).unwrap();
    assert_eq!(opened.snapshot, 1);
    assert_eq!(opened.namespace, "lab");
    assert_eq!(opened.limit, 1);

    // Flip one payload character; the seal must reject it.
    let mut bytes = token.clone().into_bytes();
    let position = bytes.len() - 3;
    bytes[position] = if bytes[position] == b'0' { b'1' } else { b'0' };
    let tampered = String::from_utf8(bytes).unwrap();
    assert!(Continuation::decode(&tampered, &identity).is_err());

    // A different database has a different identity, so it refuses the token.
    let other_dir = Arena::new();
    let other = Database::initialize(&other_dir.0).unwrap();
    let other_identity = other.identity().unwrap();
    assert!(Continuation::decode(&token, &other_identity).is_err());
    assert!(other_identity.id() != identity.id());
}
