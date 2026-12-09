use super::{Action, Event, Run, RunSource, Term};
use crate::primary::Key;

fn event(term: Term, id: &str, seq: u64, action: Action) -> Event {
    let key = Key::new(term.namespace(), id).unwrap();
    Event { term, key, seq, action }
}

fn term(namespace: &str, field: &str, value: &str) -> Term {
    Term::new(namespace, field, value).unwrap()
}

fn run() -> Run {
    let events = vec![
        event(term("annex", "tag", "sensor-1"), "g", 1, Action::Add),
        event(term("lab", "tag", "alpha"), "a", 1, Action::Add),
        event(term("lab", "tag", "sensor-1"), "b", 1, Action::Add),
        // Key b gains a second prefixed value at seq 2: two add events for one
        // key, so candidate collection must deduplicate.
        event(term("lab", "tag", "sensor-2"), "b", 2, Action::Add),
        // Key c added at seq 1; its term is removed at seq 2 on a later term
        // coordinate, mirroring how real derived events sort within a run.
        event(term("lab", "tag", "sensor-3"), "c", 1, Action::Add),
        event(term("lab", "tag", "sensor-4"), "c", 2, Action::Remove),
        event(term("lab", "tag", "switch-1"), "e", 1, Action::Add),
        event(term("lab", "zone", "sensor-9"), "f", 1, Action::Add),
    ];
    Run::new(RunSource::Replay, events).unwrap()
}

#[test]
fn prefix_slice_covers_exactly_the_matching_terms() {
    let run = run();
    let anchor = term("lab", "tag", "sensor-");
    let slice = run.events_for_prefix(&anchor);
    let values: Vec<_> = slice.iter().map(|event| event.term.value().to_owned()).collect();
    assert_eq!(values, ["sensor-1", "sensor-2", "sensor-3", "sensor-4"]);
    // The different field and namespace must remain outside the range.
    assert!(slice.iter().all(|event| event.term.field() == "tag" && event.term.namespace() == "lab"));
}

#[test]
fn empty_prefix_stays_inside_one_field_block() {
    let run = run();
    let anchor = term("lab", "tag", "");
    let values: Vec<_> = run
        .events_for_prefix(&anchor)
        .iter()
        .map(|event| event.term.value().to_owned())
        .collect();
    assert_eq!(values, ["alpha", "sensor-1", "sensor-2", "sensor-3", "sensor-4", "switch-1"]);
}

#[test]
fn prefix_without_matches_returns_an_empty_slice() {
    let run = run();
    assert!(run.events_for_prefix(&term("lab", "tag", "zzz")).is_empty());
    assert!(run.events_for_prefix(&term("lab", "missing", "")).is_empty());
}

#[test]
fn prefix_ending_in_ff_bytes_does_not_leave_the_field_block() {
    // A value whose final byte is 0xFF has no byte successor; the range end
    // must still stop at the field boundary instead of spilling into the next
    // field or namespace.
    let events = vec![
        event(term("lab", "tag", "a\u{ff}"), "a", 1, Action::Add),
        event(term("lab", "tag", "a\u{ff}x"), "b", 1, Action::Add),
        event(term("lab", "zone", "a\u{ff}z"), "c", 1, Action::Add),
        event(term("lab2", "tag", "a\u{ff}q"), "d", 1, Action::Add),
    ];
    let run = Run::new(RunSource::Replay, events).unwrap();
    let ids: Vec<_> = run
        .events_for_prefix(&term("lab", "tag", "a\u{ff}"))
        .iter()
        .map(|event| event.key.id().to_owned())
        .collect();
    assert_eq!(ids, ["a", "b"]);
}

#[test]
fn prefix_candidates_deduplicate_keys_and_respect_snapshot() {
    let run = run();
    let anchor = term("lab", "tag", "sensor-");
    let mut keys = std::collections::BTreeSet::new();
    let (examined, additions) = run.prefix_candidates(&anchor, 1, &mut keys);
    assert_eq!(examined, 4);
    assert_eq!(additions, 2);
    let ids: Vec<_> = keys.iter().map(|key| key.id().to_owned()).collect();
    assert_eq!(ids, ["b", "c"]);

    // At sequence 2 key b gains a second prefixed value (still one candidate)
    // while key c's removal is on another term; its earlier add still leaves
    // it as a posting-level candidate, which primary verification settles.
    let mut later = std::collections::BTreeSet::new();
    let (_, later_additions) = run.prefix_candidates(&anchor, 2, &mut later);
    assert_eq!(later_additions, 3);
    assert!(later.contains(&Key::new("lab", "b").unwrap()));
    assert!(later.contains(&Key::new("lab", "c").unwrap()));
    assert_eq!(later.len(), 2);
}
