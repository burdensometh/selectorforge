use super::json::Json;
use selectorforge::journal::{CommitReceipt, Transaction};
use selectorforge::posting::{Action, Audit, Difference, Event, SearchWork, Term};
use selectorforge::primary::{Change, Check, Key, PrimaryPage, Version};
use selectorforge::recovery::{ReadView, StopPoint};
use selectorforge::segment::{Manifest, PhysicalFile, RunInfo, Side};
use selectorforge::select::{Count, Page, Plan, QueryStats, TermWork};
use selectorforge::{Error, Sequence};
use std::collections::BTreeSet;

pub fn response(kind: &'static str, fields: impl IntoIterator<Item = (&'static str, Json)>) -> Json {
    Json::object([("ok", true.into()), ("kind", kind.into())].into_iter().chain(fields))
}

pub fn error(error: &Error) -> Json {
    Json::object([
        ("ok", false.into()),
        ("code", error.code().into()),
        ("message", error.to_string().into()),
    ])
}

pub fn help() -> Json {
    const COMMANDS: &[&str] = &[
        "init",
        "put NS ID any|missing|@SEQ BODY [FIELD=VALUE ...]",
        "delete NS ID any|missing|@SEQ",
        "apply FILE|-",
        "get NS ID [--at SEQ]",
        "history NS ID [--at SEQ] [--before-seq SEQ] [--limit N]",
        "rows NS [--at SEQ] [--prefix ID] [--after ID] [--before ID] [--limit N]",
        "find NS SELECTOR [--at SEQ] [--prefix ID] [--after ID] [--before ID] [--limit N]",
        "find [NS SELECTOR] --token TOKEN",
        "walk-open NS SELECTOR [--at SEQ] [--prefix ID] [--after ID] [--before ID] [--limit N]",
        "walk-step TOKEN [NS SELECTOR]",
        "count NS SELECTOR [--at SEQ] [--prefix ID] [--after ID] [--before ID]",
        "explain NS SELECTOR [--at SEQ] [--prefix ID] [--after ID] [--before ID]",
        "members NS FIELD VALUE [--at SEQ]",
        "trace NS FIELD VALUE [--at SEQ] [--after ID --after-seq SEQ] [--limit N]",
        "status [--at SEQ]",
        "verify [--at SEQ]",
        "reconcile NS FIELD=VALUE [FIELD=VALUE ...] [--at SEQ]",
        "sample NS SELECTOR START END [--limit N] [--prefix ID] [--after ID] [--before ID]",
        "ledger [--after-seq SEQ] [--limit N]",
        "receipt SEQ",
        "flush",
        "compact",
        "files",
        "inventory",
        "collect",
        "trim-tail",
        "serve",
    ];
    response("help", [
        ("usage", "selectorforge [--db PATH] [--stop POINT|--pause POINT] COMMAND".into()),
        ("commands", Json::array(COMMANDS.iter().copied().map(Json::from))),
        ("stop_points", Json::array(StopPoint::points().into_iter().map(|point| Json::from(point.name())))),
    ])
}

pub fn commit(receipt: CommitReceipt) -> Json {
    response("commit", [
        ("sequence", receipt.sequence.into()),
        ("wal_start", receipt.body_start.into()),
        ("wal_end", receipt.end.into()),
    ])
}

pub fn status(view: &ReadView) -> Json {
    let state = view.status();
    response("status", [
        ("sequence", view.sequence().into()),
        ("head", state.head.into()),
        ("row_watermark", state.row_watermark.into()),
        ("posting_watermark", state.posting_watermark.into()),
        ("generation", state.manifest_generation.into()),
        ("segments", state.segment_pairs.into()),
        ("row_events", state.row_events.into()),
        ("posting_events", state.posting_events.into()),
        ("known_keys", state.known_keys.into()),
        ("wal_bytes", state.wal_bytes.into()),
        ("confirmed_bytes", state.wal_confirmed_bytes.into()),
        ("tail", state.tail.label().into()),
    ])
}

pub fn get(seq: Sequence, key: &Key, version: Option<&Version>) -> Json {
    response("get", [
        ("sequence", seq.into()),
        ("key", key_json(key)),
        ("version", version.map_or(Json::Null, version_json)),
    ])
}

pub fn history(seq: Sequence, key: &Key, versions: &[Version], limit: usize) -> Json {
    let start = versions.len().saturating_sub(limit);
    let entries = &versions[start..];
    let next = if start > 0 { entries.first().map(|version| version.seq) } else { None };
    response("history", [
        ("sequence", seq.into()),
        ("key", key_json(key)),
        ("versions", Json::array(entries.iter().rev().map(version_json))),
        ("more", (start > 0).into()),
        ("next_before_seq", next.into()),
    ])
}

pub fn rows(seq: Sequence, page: PrimaryPage<'_>) -> Json {
    let after = if page.more {
        page.rows.last().and_then(|version| version.row.as_ref()).map(|row| row.key.id())
    } else {
        None
    };
    response("rows", [
        ("sequence", seq.into()),
        ("rows", Json::array(page.rows.iter().map(|version| version_json(version)))),
        ("next_after", after.into()),
    ])
}

pub fn find_page(page: Page<'_>, token: Option<String>, continuation: &selectorforge::select::Continuation) -> Json {
    let rows = page.rows.into_iter().map(version_json);
    response("find", [
        ("sequence", page.snapshot.into()),
        ("rows", Json::array(rows)),
        ("next_after", page.resume_after.into()),
        ("token", token.into()),
        ("walk", continuation_json(continuation)),
        ("stats", stats(page.stats)),
    ])
}

pub fn walk_open(token: &str, snapshot: Sequence, state: selectorforge::select::WalkState) -> Json {
    response("walk-open", [
        ("token", token.into()),
        ("snapshot", snapshot.into()),
        ("walk", walk_state(&state)),
    ])
}

pub fn walk_step(token: &str, page: selectorforge::select::WalkPage) -> Json {
    response("walk-step", [
        ("token", token.into()),
        ("walk", walk_state(&page.state)),
        ("ids", Json::array(page.keys.iter().map(|key| Json::from(key.id())) )),
        ("rows", Json::array(page.versions.iter().map(version_json))),
        ("remaining", page.remaining.into()),
        ("stats", stats(page.stats)),
    ])
}

fn continuation_json(continuation: &selectorforge::select::Continuation) -> Json {
    Json::object([
        ("snapshot", continuation.snapshot.into()),
        ("namespace", continuation.namespace.clone().into()),
        ("selector", continuation.selector().into()),
        ("pages", continuation.pages.into()),
        ("rows", continuation.rows.into()),
        ("last", continuation.last.clone().into()),
        ("complete", continuation.complete.into()),
    ])
}

pub fn count(count: Count) -> Json {
    response("count", [
        ("sequence", count.snapshot.into()),
        ("total", count.stats.matches.into()),
        ("stats", stats(count.stats)),
    ])
}

pub fn explain(seq: Sequence, plan: Plan) -> Json {
    response("explain", [
        ("sequence", seq.into()),
        ("scan", plan.is_scan().into()),
        ("candidates", plan.unique_candidates().into()),
        ("physical", work(plan.physical)),
        ("terms", Json::array(plan.terms.iter().map(term_work))),
    ])
}

pub fn members(seq: Sequence, term: &Term, keys: BTreeSet<Key>) -> Json {
    response("members", [
        ("sequence", seq.into()),
        ("term", term_json(term)),
        ("total", keys.len().into()),
        ("keys", Json::array(keys.iter().map(key_json))),
    ])
}

pub fn manifest(kind: &'static str, data: &Manifest) -> Json {
    let pairs = data.runs().iter().map(|pair| Json::object([
        ("generation", pair.generation.into()),
        ("rows", run_info(pair.rows)),
        ("postings", run_info(pair.postings)),
    ]));
    response(kind, [
        ("generation", data.generation().into()),
        ("row_watermark", data.through(Side::Rows).into()),
        ("posting_watermark", data.through(Side::Postings).into()),
        ("segments", Json::array(pairs)),
    ])
}

pub fn files(kind: &'static str, files: Vec<PhysicalFile>) -> Json {
    let bytes = files.iter().map(|file| file.bytes).sum::<u64>();
    response(kind, [
        ("total_bytes", bytes.into()),
        ("files", Json::array(files.into_iter().map(|file| Json::object([
            ("name", file.name.into()),
            ("bytes", file.bytes.into()),
            ("generation", file.generation.into()),
            ("side", file.side.label().into()),
            ("live", file.live.into()),
            ("staging", file.staging.into()),
        ])))),
    ])
}

pub fn reconcile(report: selectorforge::recovery::MembershipReport) -> Json {
    let terms = report.terms.iter().map(|check| Json::object([
        ("term", term_json(&check.term)),
        ("row_count", check.rows.into()),
        ("posting_count", check.postings.into()),
        ("missing", check.missing.into()),
        ("extra", check.extra.into()),
        ("missing_examples", Json::array(check.missing_examples.iter().map(key_json))),
        ("extra_examples", Json::array(check.extra_examples.iter().map(key_json))),
    ]));
    response("reconcile", [
        ("sequence", report.sequence.into()),
        ("namespace", report.namespace.clone().into()),
        ("rows_examined", report.rows_examined.into()),
        ("consistent", report.consistent().into()),
        ("terms", Json::array(terms)),
    ])
}

pub fn samples(series: selectorforge::select::SelectionSamples) -> Json {
    let points = series.points.iter().map(|point| Json::object([
        ("sequence", point.sequence.into()),
        ("exact_matches", point.exact_matches.into()),
        ("verified_candidates", point.verified_candidates.into()),
        ("discarded_candidates", point.discarded_candidates.into()),
    ]));
    response("sample", [
        ("head", series.captured_head.into()),
        ("points", Json::array(points)),
    ])
}

pub fn audit(report: Audit) -> Json {
    response("verify", [
        ("sequence", report.through.into()),
        ("consistent", report.consistent().into()),
        ("expected_events", report.expected.into()),
        ("actual_events", report.actual.into()),
        ("differences", report.difference_count.into()),
        ("examples", Json::array(report.examples.iter().map(difference))),
    ])
}

pub fn inventory(data: selectorforge::recovery::Inventory) -> Json {
    response("inventory", [
        ("generation", data.generation.into()),
        ("wal_head", data.archive.commits.into()),
        ("wal_bytes", data.archive.size.into()),
        ("wal_confirmed_bytes", data.archive.valid_bytes.into()),
        ("wal_unbound_bytes", data.archive.tail_bytes().into()),
        ("tail", data.archive.tail.label().into()),
        ("rows", stream(&data.rows)),
        ("postings", stream(&data.index)),
        ("segment_files", data.files.len().into()),
    ])
}

fn stream(data: &selectorforge::recovery::StreamInventory) -> Json {
    fn tally(data: selectorforge::recovery::ByteTally) -> Json {
        Json::object([("files", data.files.into()), ("bytes", data.bytes.into())])
    }
    Json::object([
        ("side", data.side.label().into()),
        ("through", data.through.into()),
        ("stored_records", data.stored_records.into()),
        ("replayed_records", data.replayed_records.into()),
        ("live", tally(data.live)),
        ("retired", tally(data.retired)),
        ("staging", tally(data.staging)),
    ])
}

pub fn trace(term: &Term, page: selectorforge::posting::TracePage<'_>) -> Json {
    use selectorforge::posting::RunSource;
    let next = if page.more {
        page.entries.last().map_or(Json::Null, |event| {
            Json::object([("id", event.key.id().into()), ("sequence", event.sequence.into())])
        })
    } else {
        Json::Null
    };
    response("trace", [
        ("term", term_json(term)),
        ("sequence", page.through.into()),
        ("next", next),
        ("runs", page.runs.into()),
        ("events_examined", page.events_examined.into()),
        ("events", Json::array(page.entries.iter().map(|event| {
            let (source, generation) = match event.source {
                RunSource::Replay => ("wal", None),
                RunSource::Segment(generation) => ("segment", Some(generation)),
            };
            let action = if event.action == Action::Add { "add" } else { "remove" };
            Json::object([
                ("key", key_json(event.key)),
                ("sequence", event.sequence.into()),
                ("action", action.into()),
                ("source", source.into()),
                ("generation", generation.into()),
            ])
        }))),
    ])
}

pub fn walk_state(state: &selectorforge::select::WalkState) -> Json {
    Json::object([
        ("sequence", state.snapshot.into()),
        ("namespace", state.namespace.clone().into()),
        ("pages", state.pages.into()),
        ("rows", state.rows.into()),
        ("last", state.last.as_deref().into()),
        ("complete", state.complete.into()),
    ])
}

pub fn walk_page(name: &str, token: &str, page: selectorforge::select::WalkPage) -> Json {    response("walk-step", [
        ("name", name.into()),
        ("token", token.into()),
        ("walk", walk_state(&page.state)),
        ("ids", Json::array(page.keys.iter().map(|key| Json::from(key.id())))),
        ("rows", Json::array(page.versions.iter().map(version_json))),
        ("remaining", page.remaining.into()),
        ("stats", stats(page.stats)),
    ])
}

pub fn transaction(transaction: &Transaction, receipt: CommitReceipt) -> Json {
    let adds = transaction.postings.iter().filter(|event| event.action == Action::Add).count();
    let removals = transaction.postings.len() - adds;
    Json::object([
        ("sequence", receipt.sequence.into()),
        ("wal_start", receipt.body_start.into()),
        ("wal_end", receipt.end.into()),
        ("adds", adds.into()),
        ("removes", removals.into()),
        ("changes", Json::array(transaction.rows.changes.iter().map(change_json))),
    ])
}

fn key_json(key: &Key) -> Json {
    Json::object([
        ("namespace", key.namespace().into()),
        ("id", key.id().into()),
    ])
}

fn version_json(version: &Version) -> Json {
    let row = version.row.as_ref().map_or(Json::Null, |row| {
        let attrs = row.fields.iter().map(|(field, values)| Json::object([
            ("field", field.into()),
            ("values", Json::array(values.iter().cloned().map(Json::from))),
        ]));
        Json::object([
            ("key", key_json(&row.key)),
            ("body", row.body.clone().into()),
            ("attributes", Json::array(attrs)),
        ])
    });
    Json::object([("sequence", version.seq.into()), ("row", row)])
}

fn change_json(change: &Change) -> Json {
    let check = match change.check {
        Check::Any => "any".into(),
        Check::Missing => "missing".into(),
        Check::At(seq) => format!("@{seq}").into(),
    };
    Json::object([
        ("key", key_json(&change.key)),
        ("check", check),
        ("previous", change.before.into()),
        ("present", change.after.is_some().into()),
    ])
}

fn term_json(term: &Term) -> Json {
    Json::object([
        ("namespace", term.namespace().into()),
        ("field", term.field().into()),
        ("value", term.value().into()),
    ])
}

fn event_json(event: &Event) -> Json {
    let action = if event.action == Action::Add { "add" } else { "remove" };
    Json::object([
        ("term", term_json(&event.term)),
        ("key", key_json(&event.key)),
        ("sequence", event.seq.into()),
        ("action", action.into()),
    ])
}

fn difference(difference: &Difference) -> Json {
    match difference {
        Difference::Missing(expected) => Json::object([("missing", event_json(expected))]),
        Difference::Extra(actual) => Json::object([("extra", event_json(actual))]),
        Difference::WrongAction { expected, actual } => Json::object([
            ("expected", event_json(expected)),
            ("actual", event_json(actual)),
        ]),
    }
}

fn work(work: SearchWork) -> Json {
    Json::object([
        ("runs", work.runs.into()),
        ("segment_runs", work.segment_runs.into()),
        ("events", work.events.into()),
        ("additions", work.additions.into()),
    ])
}

fn term_work(planned: &TermWork) -> Json {
    Json::object([
        ("term", term_json(&planned.term)),
        ("candidates", planned.candidates.into()),
        ("physical", work(planned.physical)),
    ])
}

fn stats(stats: QueryStats) -> Json {
    Json::object([
        ("scan", stats.scanned.into()),
        ("physical", work(stats.physical)),
        ("candidates", stats.candidates.into()),
        ("checked_rows", stats.checked_rows.into()),
        ("false_positives", stats.false_positives.into()),
        ("matches", stats.matches.into()),
    ])
}

fn run_info(run: RunInfo) -> Json {
    Json::object([
        ("after", run.coverage.after.into()),
        ("through", run.coverage.through.into()),
        ("records", run.records.into()),
        ("digest", run.digest.into()),
        ("bytes", run.bytes.into()),
    ])
}
