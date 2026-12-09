#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
binary=${1:-"$project/target/release/selectorforge"}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/selectorforge-smoke.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT
db="$scratch/db"

run() {
    "$binary" --db "$db" "$@"
}

assert_contains() {
    case "$1" in
        *"$2"*) ;;
        *) printf '%s\n' "missing $2 in $1" >&2; exit 1 ;;
    esac
}

run init
run apply "$project/fixtures/revision1.tsv"
run flush
run apply "$project/fixtures/revision2.tsv"
run flush
new=$(run find lab '(eq color red)')
assert_contains "$new" '"false_positives":2'
assert_contains "$new" '"segment_runs":2'
assert_contains "$new" '"id":"d"'
old=$(run find lab '(eq color red)' --at 1)
assert_contains "$old" '"id":"a"'
assert_contains "$old" '"id":"c"'
prefixed=$(run find lab '(prefix color r)')
assert_contains "$prefixed" '"id":"d"'
if printf '%s' "$prefixed" | grep -q '"id":"b"'; then
    printf '%s\n' 'prefix selector returned a value outside the prefix range' >&2; exit 1
fi
prefixed_old=$(run find lab '(prefix color r)' --at 1)
assert_contains "$prefixed_old" '"id":"a"'
assert_contains "$prefixed_old" '"id":"c"'
assert_contains "$(run explain lab '(prefix color r)')" '"scan":false'
assert_contains "$(run explain lab '(prefix color r)')" '"prefix":true'
assert_contains "$(run reconcile lab color=red color=blue)" '"consistent":true'
assert_contains "$(run status)" '"posting_watermark":2'
assert_contains "$(run ledger --limit 1)" '"next_after":1'
printf '%s\n' "$new" "$old"

set +e
run --stop partial-seal put lab a @2 'incomplete' color=yellow
code=$?
set -e
test "$code" -eq 86
assert_contains "$(run status)" '"tail":"partial-seal"'
assert_contains "$(run get lab a)" '"body":"alpha moved"'
run trim-tail
assert_contains "$(run status)" '"tail":"clean"'
run compact
run collect
assert_contains "$(run verify)" '"consistent":true'
printf '%s\n' 'selectorforge public smoke passed'
