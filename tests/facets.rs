use selectorforge::primary::{Batch, Check, Fields, Key, KeyWindow, Operation, Row};
use selectorforge::recovery::{Database, Maintenance};
use selectorforge::select::{
    Expression, FacetQuery, FacetRequest, parse,
};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

const CLI: &str = env!("CARGO_BIN_EXE_selectorforge");
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Arena(PathBuf);

impl Arena {
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir();
        for attempt in 0..1000 {
            let path = root.join(format!(
                "selectorforge-facet-{}-{}-{}",
                std::process::id(),
                n,
                attempt
            ));
            if fs::create_dir(&path).is_ok() {
                return Self(path);
            }
        }
        panic!("could not allocate test directory");
    }

    fn run(&self, args: &[&str]) -> String {
        let output = Command::new(CLI)
            .arg("--db")
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    }

    fn fail(&self, args: &[&str]) -> i32 {
        Command::new(CLI)
            .arg("--db")
            .arg(&self.0)
            .args(args)
            .output()
            .unwrap()
            .status
            .code()
            .unwrap()
    }
}

impl Drop for Arena {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn key(id: &str) -> Key {
    Key::new("shop", id).unwrap()
}

fn put(db: &Database, id: &str, check: Check, pairs: &[(&str, &str)]) {
    let row = Row::new(
        key(id),
        Fields::from_pairs(
            pairs
                .iter()
                .map(|(f, v)| (f.to_string(), v.to_string()))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
        id.to_owned(),
    )
    .unwrap();
    let mut batch = Batch::default();
    batch.add(Operation::Put { row, check }).unwrap();
    db.commit(&batch).unwrap();
}

fn delete(db: &Database, id: &str, check: Check) {
    let mut batch = Batch::default();
    batch.add(Operation::Delete { key: key(id), check }).unwrap();
    db.commit(&batch).unwrap();
}

/// p1 red/east, p2 red/west, p3 blue/east, p4 green/west, p5 red+blue/east.
fn seed(db: &Database) {
    put(db, "p1", Check::Missing, &[("color", "red"), ("site", "east")]);
    put(db, "p2", Check::Missing, &[("color", "red"), ("site", "west")]);
    put(db, "p3", Check::Missing, &[("color", "blue"), ("site", "east")]);
    put(db, "p4", Check::Missing, &[("color", "green"), ("site", "west")]);
    put(
        db,
        "p5",
        Check::Missing,
        &[("color", "red"), ("color", "blue"), ("site", "east")],
    );
}

fn window() -> KeyWindow {
    KeyWindow::new("shop").unwrap()
}

fn eq(field: &str, value: &str) -> Expression {
    Expression::Eq {
        field: field.to_owned(),
        value: value.to_owned(),
    }
}

fn report_map(report: &selectorforge::select::FacetReport) -> BTreeMap<String, BTreeMap<String, usize>> {
    report
        .facets
        .iter()
        .map(|facet| {
            (
                facet.field.clone(),
                facet
                    .values
                    .iter()
                    .map(|value| (value.value.clone(), value.count))
                    .collect(),
            )
        })
        .collect()
}

#[test]
fn facet_counts_relax_own_attribute_but_keep_others() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();

    // Current filter: color=red AND site=east -> p1, p5.
    let base = Expression::And(vec![eq("color", "red"), eq("site", "east")]);
    let query = FacetQuery::new(
        window(),
        base,
        vec![
            FacetRequest::new("color", vec!["red".into(), "blue".into(), "green".into()]).unwrap(),
            FacetRequest::new("site", vec!["east".into(), "west".into()]).unwrap(),
        ],
    )
    .unwrap();
    let report = query.run(&view).unwrap();

    assert_eq!(report.snapshot, view.sequence());
    assert_eq!(report.base_matches, 2);
    let map = report_map(&report);
    // Color facet drops the color filter, keeping site=east:
    //   red -> p1,p5 ; blue -> p3,p5 ; green -> none.
    assert_eq!(map["color"]["red"], 2);
    assert_eq!(map["color"]["blue"], 2);
    assert_eq!(map["color"]["green"], 0);
    // Site facet drops the site filter, keeping color=red:
    //   east -> p1,p5 ; west -> p2.
    assert_eq!(map["site"]["east"], 2);
    assert_eq!(map["site"]["west"], 1);
}

#[test]
fn same_attribute_unions_and_cross_attributes_intersect() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();

    // color=red OR color=blue -> p1,p2,p3,p5.
    let base = Expression::Or(vec![eq("color", "red"), eq("color", "blue")]);
    let query = FacetQuery::new(
        window(),
        base,
        vec![FacetRequest::new(
            "color",
            vec!["red".into(), "blue".into(), "green".into()],
        )
        .unwrap()],
    )
    .unwrap();
    let report = query.run(&view).unwrap();
    assert_eq!(report.base_matches, 4);
    let map = report_map(&report);
    // Relaxing the only attribute leaves the whole namespace per value.
    assert_eq!(map["color"]["red"], 3); // p1,p2,p5
    assert_eq!(map["color"]["blue"], 2); // p3,p5
    assert_eq!(map["color"]["green"], 1); // p4

    // Intersection: red AND west -> only p2.
    let base = Expression::And(vec![eq("color", "red"), eq("site", "west")]);
    let query = FacetQuery::new(
        window(),
        base,
        vec![
            FacetRequest::new("color", vec!["red".into(), "blue".into()]).unwrap(),
            FacetRequest::new("site", vec!["east".into(), "west".into()]).unwrap(),
        ],
    )
    .unwrap();
    let report = query.run(&view).unwrap();
    assert_eq!(report.base_matches, 1);
    let map = report_map(&report);
    assert_eq!(map["site"]["west"], 1); // still red
    assert_eq!(map["site"]["east"], 2); // red+east
    assert_eq!(map["color"]["red"], 1); // still west
    assert_eq!(map["color"]["blue"], 0); // no blue/west row
}

#[test]
fn each_primary_key_is_verified_only_once_per_report() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();

    let base = Expression::And(vec![eq("color", "blue"), eq("site", "east")]); // p1? no -> p3,p5
    let query = FacetQuery::new(
        window(),
        base,
        vec![
            FacetRequest::new(
                "color",
                vec!["red".into(), "blue".into(), "green".into()],
            )
            .unwrap(),
            FacetRequest::new(
                "site",
                vec!["east".into(), "west".into(), "north".into()],
            )
            .unwrap(),
        ],
    )
    .unwrap();
    let report = query.run(&view).unwrap();

    // Six facet-value selectors plus the base all share one row cache. The
    // candidate union is {p1,p3,p5} (three distinct keys), so only three rows
    // may be read regardless of how many selectors name them.
    assert_eq!(report.base_matches, 2);
    assert!(report.stats.checked_rows <= report.stats.candidates);
    assert_eq!(report.stats.checked_rows, 3);
    assert_eq!(report.stats.candidates, 3);
}

#[test]
fn stale_posting_candidates_are_verified_once_across_facets() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    // p1 moves red -> blue and p2 (red/west) is deleted, so the historical red
    // postings still name both keys even though neither currently matches red.
    put(
        &db,
        "p1",
        Check::At(1),
        &[("color", "blue"), ("site", "east")],
    );
    delete(&db, "p2", Check::At(2));
    db.maintain(Maintenance::Flush).unwrap();
    let view = Database::open(&dir.0).snapshot().unwrap();

    // No active filter: ask for every color value. The red posting run still
    // proposes the stale keys p1 and p2 alongside the live red row p5.
    let query = FacetQuery::new(
        window(),
        Expression::All,
        vec![FacetRequest::new(
            "color",
            vec!["red".into(), "blue".into(), "green".into()],
        )
        .unwrap()],
    )
    .unwrap();
    let report = query.run(&view).unwrap();
    let map = report_map(&report);

    // Only p5 (and the new-shape p1/p3) decide counts; p2 is gone and p1 no
    // longer carries red, so red counts p5 alone.
    assert_eq!(map["color"]["red"], 1);
    assert_eq!(map["color"]["blue"], 3); // p1 (now blue), p3, and p5
    assert_eq!(map["color"]["green"], 1); // p4
    // The deleted p2 was read once and recorded as a single false positive; it
    // is not re-read for the blue or green facet selectors.
    assert_eq!(report.stats.false_positives, 1);
    assert!(report.stats.checked_rows <= report.stats.candidates);
    assert_eq!(report.stats.matches, report.stats.checked_rows - report.stats.false_positives);
}

#[test]
fn counts_are_independent_of_page_size() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();

    let query = FacetQuery::new(
        window(),
        Expression::All,
        vec![FacetRequest::new(
            "color",
            vec!["red".into(), "blue".into(), "green".into()],
        )
        .unwrap()],
    )
    .unwrap();
    // The facet API takes no limit at all; running it twice on the same view
    // must always yield identical, fully-counted totals.
    let first = query.run(&view).unwrap();
    let second = query.run(&view).unwrap();
    assert_eq!(first.facets, second.facets);
    let map = report_map(&first);
    assert_eq!(map["color"]["red"], 3);
    assert_eq!(map["color"]["blue"], 2);
    assert_eq!(map["color"]["green"], 1);
    assert_eq!(first.base_matches, 5);
}

#[test]
fn historical_and_current_counts_stay_correct_after_mutations() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let first = db.snapshot().unwrap();
    assert_eq!(first.sequence(), 5);

    // p1 changes red -> blue; p2 is deleted; a new red/north row appears.
    put(
        &db,
        "p1",
        Check::At(1),
        &[("color", "blue"), ("site", "east")],
    );
    delete(&db, "p2", Check::At(2));
    put(
        &db,
        "p6",
        Check::Missing,
        &[("color", "red"), ("site", "north")],
    );
    db.maintain(Maintenance::Flush).unwrap();
    let current = Database::open(&dir.0).snapshot().unwrap();

    let make = |view: &selectorforge::recovery::ReadView| {
        let query = FacetQuery::new(
            window(),
            Expression::And(vec![eq("color", "red"), eq("site", "east")]),
            vec![
                FacetRequest::new("color", vec!["red".into(), "blue".into()]).unwrap(),
                FacetRequest::new("site", vec!["east".into(), "west".into()]).unwrap(),
            ],
        )
        .unwrap();
        query.run(view).unwrap()
    };

    // The pinned old snapshot still sees the original five rows.
    let old_report = make(&first);
    assert_eq!(old_report.snapshot, 5);
    assert_eq!(old_report.base_matches, 2);
    let old = report_map(&old_report);
    assert_eq!(old["color"]["red"], 2);
    assert_eq!(old["site"]["east"], 2);
    assert_eq!(old["site"]["west"], 1);

    // The current view: red+east only survives on p5.
    let new_report = make(&current);
    assert_eq!(new_report.base_matches, 1);
    let now = report_map(&new_report);
    assert_eq!(now["color"]["red"], 1);
    // Relaxing color keeps site=east; blue then matches p1,p3,p5.
    assert_eq!(now["color"]["blue"], 3);
    assert_eq!(now["site"]["east"], 1);
    assert_eq!(now["site"]["west"], 0); // p2 deleted, no red/west row remains

    // A historical read through the reopened database matches the pin.
    let reopened_old = current.at(5).unwrap();
    assert_eq!(make(&reopened_old).facets, old_report.facets);
}

#[test]
fn windowed_facet_counts_stay_inside_the_key_window() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();
    let window = KeyWindow::new("shop")
        .unwrap()
        .after("p3")
        .unwrap()
        .before("p7")
        .unwrap();
    let query = FacetQuery::new(
        window,
        Expression::All,
        vec![FacetRequest::new("color", vec!["red".into(), "blue".into()]).unwrap()],
    )
    .unwrap();
    let report = query.run(&view).unwrap();
    let map = report_map(&report);
    // Only p4,p5,p6 ids are in range; p6 does not exist, so p4,p5.
    assert_eq!(report.base_matches, 2);
    assert_eq!(map["color"]["red"], 1); // p5
    assert_eq!(map["color"]["blue"], 1); // p5
}

#[test]
fn cli_facets_emit_counts_and_reject_bad_input() {
    let dir = Arena::new();
    Database::initialize(&dir.0).unwrap();
    let db = Database::open(&dir.0);
    seed(&db);

    let output = dir.run(&[
        "facets", "shop", "color=red", "site=east",
        "--", "color=red", "color=blue", "color=green", "site=east", "site=west",
    ]);
    assert!(output.contains("\"kind\":\"facets\""));
    assert!(output.contains("\"base_matches\":2"));
    assert!(output.contains("\"value\":\"blue\",\"count\":2"));
    assert!(output.contains("\"value\":\"west\",\"count\":1"));

    // No separator means filter terms double as the reported facet values.
    let simple = dir.run(&["facets", "shop", "color=red", "site=east"]);
    assert!(simple.contains("\"base_matches\":2"));
    assert!(simple.contains("\"value\":\"red\",\"count\":2"));

    // Empty facet request and unknown options are rejected as input errors.
    assert_eq!(dir.fail(&["facets", "shop"]), 2);
    assert_eq!(dir.fail(&["facets", "shop", "--limit", "5", "--", "color=red"]), 2);
    assert_eq!(dir.fail(&["facets", "shop", "bogus-term"]), 2);
}

#[test]
fn cli_facets_respect_pinned_snapshot() {
    let dir = Arena::new();
    Database::initialize(&dir.0).unwrap();
    let db = Database::open(&dir.0);
    seed(&db);
    put(
        &db,
        "p1",
        Check::At(1),
        &[("color", "blue"), ("site", "east")],
    );

    // At the historical snapshot p1 was still red: red+east -> p1,p5 (2).
    let old = dir.run(&["facets", "shop", "--at", "5", "color=red", "site=east"]);
    assert!(old.contains("\"sequence\":5"));
    assert!(old.contains("\"base_matches\":2"));

    // At head p1 is blue, so red+east only matches p5.
    let now = dir.run(&["facets", "shop", "color=red", "site=east"]);
    assert!(now.contains("\"base_matches\":1"));
}

#[test]
fn arbitrary_selector_composes_with_facet_terms() {
    let dir = Arena::new();
    let db = Database::initialize(&dir.0).unwrap();
    seed(&db);
    let view = db.snapshot().unwrap();

    // An explicit parenthesized base selector AND-ed with navigation terms.
    let query = FacetQuery::new(
        window(),
        parse("(and (eq site east) (or (eq color red) (eq color blue)))").unwrap(),
        vec![FacetRequest::new("site", vec!["east".into(), "west".into()]).unwrap()],
    )
    .unwrap();
    let report = query.run(&view).unwrap();
    // east rows that are red or blue: p1,p3,p5.
    assert_eq!(report.base_matches, 3);
    let map = report_map(&report);
    assert_eq!(map["site"]["east"], 3);
    // Relaxing site keeps the color filter; p2 is red/west so west counts 1,
    // while the green/west row p4 is excluded by the color constraint.
    assert_eq!(map["site"]["west"], 1);
}
