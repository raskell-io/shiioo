#!/bin/sh
# `shiioo` inside a container run. The office's own binary is built for the
# host and cannot run here, so this script answers the subcommands an
# agent uses with calls to the office's API, the way the permission hook
# does: `shiioo brain context|find|show|capture [--brain <name>] ...`.
# Needs curl and jq (both in the harness image) and the SHIIOO_SERVER_URL,
# SHIIOO_API_TOKEN and SHIIOO_RUN_ID variables the worker sets.
set -u

usage() {
    echo "usage: shiioo brain context|find|show|capture [--brain <name>] [<words>...]" >&2
    echo "(inside a container run only 'shiioo brain' is available)" >&2
    exit 2
}

[ "${1:-}" = "brain" ] || usage
shift
op="${1:-}"
[ -n "$op" ] || usage
shift
case "$op" in
    context) field="" ;;
    find) field="query" ;;
    show) field="id" ;;
    capture) field="text" ;;
    *) usage ;;
esac

brain=""
words=""
while [ $# -gt 0 ]; do
    case "$1" in
        --brain) [ $# -ge 2 ] || usage; brain="$2"; shift 2 ;;
        --brain=*) brain="${1#--brain=}"; shift ;;
        *) words="${words:+$words }$1"; shift ;;
    esac
done
if [ -n "$field" ] && [ -z "$words" ]; then
    usage
fi
: "${SHIIOO_SERVER_URL:?not inside a Shiioo run}"
: "${SHIIOO_API_TOKEN:?not inside a Shiioo run}"
: "${SHIIOO_RUN_ID:?not inside a Shiioo run}"

body=$(jq -n --arg run "$SHIIOO_RUN_ID" --arg brain "$brain" --arg field "$field" --arg value "$words" \
    '{run: $run} + (if $brain == "" then {} else {brain: $brain} end)
                 + (if $field == "" then {} else {($field): $value} end)') || exit 1

out="${TMPDIR:-/tmp}/shiioo-brain.$$"
trap 'rm -f "$out"' EXIT
# A capture may wait for the owner's approval if the rules ask.
code=$(curl -sS -o "$out" -w '%{http_code}' -X POST --max-time 21660 \
    -H "Authorization: Bearer $SHIIOO_API_TOKEN" -H "Content-Type: application/json" \
    --data-binary "$body" "$SHIIOO_SERVER_URL/v1/brain/$op") || {
    echo "shiioo brain: the office could not be reached" >&2
    exit 1
}
case "$code" in
    2*) jq -r '.output' "$out" ;;
    *)
        echo "shiioo brain $op: $(jq -r '.detail // .title // "failed"' "$out" 2>/dev/null || echo "HTTP $code")" >&2
        exit 1
        ;;
esac
