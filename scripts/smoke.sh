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

# Revert one commit as a whole, then confirm idempotence and old views.
bdb="$scratch/revert"
run2() {
    "$binary" --db "$bdb" "$@"
}
run2 init >/dev/null
printf 'put\tlab\tp\tmissing\tkeep\tcolor=blue\n' > "$scratch/base.tsv"
printf 'put\tlab\ta\tmissing\talpha original\tcolor=red\tcolor=amber\nput\tlab\tc\tmissing\tgamma\tcolor=red\n' > "$scratch/r1.tsv"
printf 'put\tlab\ta\t@2\talpha moved\tcolor=blue\nput\tlab\tb2\tmissing\tfresh\tcolor=red\ndelete\tlab\tc\t@2\n' > "$scratch/r2.tsv"
run2 apply "$scratch/base.tsv" >/dev/null
run2 apply "$scratch/r1.tsv" >/dev/null
run2 apply "$scratch/r2.tsv" >/dev/null
rev=$(run2 revert 3)
assert_contains "$rev" '"target":3'
assert_contains "$rev" '"sequence":4'
assert_contains "$rev" '"already":false'
assert_contains "$(run2 get lab a)" '"body":"alpha original"'
assert_contains "$(run2 get lab a)" '"amber"'
assert_contains "$(run2 get lab b2)" '"row":null'
assert_contains "$(run2 get lab c)" '"body":"gamma"'
assert_contains "$(run2 get lab p)" '"body":"keep"'
assert_contains "$(run2 find lab '(eq color red)' --at 3)" '"id":"b2"'
assert_contains "$(run2 find lab '(eq color red)')" '"id":"c"'
assert_contains "$(run2 reverts)" '"target":3'
assert_contains "$(run2 revert 3)" '"already":true'
assert_contains "$(run2 status)" '"sequence":4'
run2 flush >/dev/null
run2 compact >/dev/null
run2 collect >/dev/null
assert_contains "$(run2 verify)" '"consistent":true'
assert_contains "$(run2 revert 3)" '"already":true'
assert_contains "$(run2 status)" '"sequence":4'

printf '%s\n' 'selectorforge public smoke passed'
