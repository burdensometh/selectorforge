# SelectorForge

SelectorForge is an embedded multi-value attribute store with ordered disk segments and a sealed transaction log. Each write publishes a batch of primary-row versions and their derived posting events at one sequence. A reader can hold a fixed sequence while other processes write and merge segments.

## Run the engine

Use Linux and Rust 1.89 or later. The engine and tests have no third-party crate dependencies.

```sh
cargo test --locked --offline
cargo build --locked --offline --release
sh scripts/smoke.sh target/release/selectorforge
```

Run the same public checks in an isolated container.

```sh
docker build --network none --target test -t selectorforge-check .
docker run --rm --network none --memory 768m --cpus 2 --pids-limit 96 selectorforge-check
```

With the release executable on your path, the sample revisions show query results before and after real on-disk segment publication.

```sh
selectorforge --db example-db init
selectorforge --db example-db apply fixtures/revision1.tsv
selectorforge --db example-db flush
selectorforge --db example-db apply fixtures/revision2.tsv
selectorforge --db example-db flush
selectorforge --db example-db find lab '(eq color red)' --at 1
selectorforge --db example-db find lab '(eq color red)'
selectorforge --db example-db trace lab color red
selectorforge --db example-db reconcile lab color=red color=blue
selectorforge --db example-db inventory
selectorforge --db example-db rebuild
```

The historical query returns `a` and `c`. The latest query returns `d`. The latter has three candidates, of which two fail primary-row verification. `trace` shows the actual posting actions and the generations that supplied them. `inventory` shows each physical stream’s coverage along with stored and replayed record counts.

## Writes and snapshots

A key consists of a namespace and an ID. `put` replaces the entire row. Its trailing `FIELD=VALUE` arguments form attribute sets, so repeating the same value has one effect. The body is opaque UTF-8. A command can require `missing`, an exact revision such as `@1`, or `any`. A tombstone counts as missing and remains an addressable version. A batch can mention each key once. A failed condition rejects the entire batch and consumes no sequence.

`apply` accepts a tab-separated input file made of `put` and `delete` commands. Blank lines and lines beginning with `#` are skipped. Tabs separate argument fields. The wire form recognizes `\\`, `\t`, `\n`, and `\r`. Use `apply -` for an entire batch on standard input. The first committed sequence is 1. Sequence 0 is the empty view.

A selector accepts `all`, equality such as `(eq color red)`, and nested `(and ...)` or `(or ...)` expressions. Quote strings containing spaces with double quotes. Selection is scoped to one namespace. Matches are returned in ascending ID order. Supply `--at` with the returned sequence and `--after` with the returned continuation to keep subsequent pages within the same logical view. The bounds `--after` and `--before` are exclusive. `members` independently resolves the action history for one posting term. `find` verifies historical positive candidates against the primary row visible at the requested sequence.

`serve` accepts one tab-separated command per line and emits one JSON response per request. `pin NAME [SEQ]` captures a read view and selects it. `use NAME` selects another pin, `live` resumes current reads, `pins` lists pins, and `unpin NAME` releases a pin. Reads default to the pin’s selected sequence and may explicitly request any sequence at or below its captured head. `walk-open NAME NS SELECTOR` accepts the same options as `find`, and `walk-step NAME` issues successive pages in the captured view. Use `walks` and `walk-close NAME` to manage walks. `quit` closes the session.

## Files and recovery

- `events.wal` holds checksummed bodies and matching seals. A successful response follows a synchronized seal. A client that disconnects by this point can see a committed transaction when it reopens. `ledger` lists sealed transaction coordinates and `receipt SEQ` shows a particular confirmed entry.
- Each generation has a separately checksummed primary and posting file in sorted order. `MANIFEST` binds both files and their independent coverage intervals. `flush` adds the pending interval and `compact` consolidates histories into one pair. `collect` removes unreferenced segment files.
- Opening reconciles both stored histories with sealed WAL and applies any covered gaps from the committed log beyond the respective materialized endpoints. A partial terminal frame or an unsealed body never publishes a transaction. A complete frame with a checksum error prevents opening. Use `trim-tail` to remove only an incomplete tail from an otherwise valid archive.
- The primary row stream is authoritative and must load cleanly. The posting stream is derived data: if a posting segment is unreadable, opening still succeeds, the full row history (including committed WAL) remains readable and writable, and the index is marked unavailable. Attribute-backed reads (`find` and `count` with equality terms, `members`, `trace`, `verify`) then fail with `unavailable` rather than answer from a partial index; whole-row reads (`all`, `rows`, `get`, `history`) stay correct. `status` reports `index_available` and keeps `posting_watermark` at 0 while degraded, so the watermark never claims queryable data that is not there. `flush` and `compact` are refused until the index is rebuilt, because publishing from an empty index would advance coverage it cannot back.
- `rebuild` recreates the posting index in place from the authoritative primary row history. It derives every posting for the retained history, writes a fresh generation pair and atomically publishes the manifest, folding in any transactions that committed before the rebuild. It never consults the damaged posting files. If the process exits before `manifest-published`, the old (still unavailable) index remains and the rebuild can be retried; once the manifest is published, the complete new index is used. Existing immutable views captured earlier keep answering the sequence they captured.
- A writer takes the library’s Linux file lock before it rebuilds and extends the durable prefix. A reader takes a shared lock while capturing a self-contained immutable view. Open and commit scale with retained history. The engine retains WAL and all historical row and posting versions.

`--stop POINT` emits a marker to standard error then exits with code 86. `--pause POINT` emits the same marker and waits for the byte `+` on standard input. An external observer can terminate that process after the marker. These switches are available on write and maintenance commands. `help` lists the valid stop points and command forms. Use a disposable database for controlled process interruption. The tests exercise process exits on real files. Storage-device power-loss testing requires a different environment.
