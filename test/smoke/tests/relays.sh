#!/usr/bin/env bash
# Exercise endpoint selection and required-relay gates without public services.
set -euo pipefail
unset FAIL_URL FAIL_STATUS GITHUB_STEP_SUMMARY GITHUB_RUN_ID
script=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/relays.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/test/smoke" "$work/sh"
cp "$script" "$work/test/smoke/relays.sh"
cp "$(cd "$(dirname "$script")/../.." && pwd)/sh/jq.sh" "$work/sh/jq.sh"
cat >"$work/test/smoke/smoke.sh" <<'SMOKE'
#!/usr/bin/env bash
set -euo pipefail
urls=()
while [[ $# -gt 0 ]]; do
    case "$1" in
        --relay) urls+=("$2"); shift ;;
        --results) results=$2; shift ;;
        *) exit 2 ;;
    esac
    shift
done
for url in "${urls[@]}"; do
    status=PASS version=moq-transport-22
    [[ "$url" != "${FAIL_URL:-}" ]] || status="${FAIL_STATUS:-FAIL}" version="${FAIL_VERSION:-}"
    printf '%s\trust\trust\t%s\t\t%s\tbroken\n%s\tDONE\n' "$url" "$status" "$version" "$url" >>"$results"
done
SMOKE
chmod +x "$work/test/smoke/smoke.sh"
cat >"$work/registry.json" <<'JSON'
{"implementations": {
  "moq-dev-rs": {"roles": {"relay": {"remote": [{"url": "https://moq.example"}]}}},
  "stitcher-moq": {"roles": {"relay": {"remote": [
    {"url": "https://stitcher.example"},
    {"url": "https://stitcher.example"},
    {"url": "http://stitcher.example/custom"},
    {"url": "moqt://stitcher.example"}
  ]}}},
  "other": {"roles": {"relay": {"remote": [{"url": "https://other.example"}]}}}
}}
JSON
cat >"$work/test/smoke/interop-baseline.json" <<'JSON'
{"relays": {"https://other.example": ["rust → rust", "js-web → rust"], "https://gone.example": ["rust → rust"]}}
JSON

bash "$work/test/smoke/relays.sh" --registry "$work/registry.json" --json "$work/results.json" >"$work/log" 2>&1
if [[ $(<"$work/log") == *$'\r'* ]]; then
    echo 'unexpected CR in relay report' >&2
    exit 1
fi
jq -e '[.endpoints[].url] == [
    "https://moq.example", "wss://moq.example",
    "https://stitcher.example/moq-test", "wss://stitcher.example/moq-test",
    "http://stitcher.example/custom", "ws://stitcher.example/custom",
    "moqt://stitcher.example/moq-test", "https://other.example"
]' "$work/results.json" >/dev/null
echo 'ok: WebSocket twins preserve publish paths, deduplicate URLs, and stay opt-in'

export FAIL_URL=wss://stitcher.example/moq-test
bash "$work/test/smoke/relays.sh" --registry "$work/registry.json" --json "$work/results.json" >"$work/log" 2>&1
jq -e '.endpoints[] | select(.url == env.FAIL_URL) | .ok == false and .required == false' "$work/results.json" >/dev/null
if bash "$work/test/smoke/relays.sh" --registry "$work/registry.json" --required stitcher-moq >"$work/log" 2>&1; then
    echo 'expected the required WebSocket endpoint to fail the run' >&2
    exit 1
fi
grep -qF "$FAIL_URL" "$work/log"
echo 'ok: a failed WebSocket cell is reported and fails only a required relay'

export FAIL_URL=https://other.example
classify() {
    # classify <version the failing endpoint negotiated>: the baseline verdict, as compact JSON.
    FAIL_VERSION="$1" bash "$work/test/smoke/relays.sh" --registry "$work/registry.json" --json "$work/results.json" "${@:2}" >"$work/log" 2>&1
    jq -c '[[.regressions[] | [.url, .pair, .reason]], [.unavailable[] | [.name, .url, .pair, .reason]]]' "$work/results.json"
}
gone='[null,"https://gone.example",null,"no longer registered"]'
[[ $(classify moq-transport-22) == '[[["https://other.example","rust → rust","broken"]],['"$gone"']]' ]]
grep -qF '::error::REGRESSION, green in the last audit: https://other.example rust → rust: broken' "$work/log"
grep -qF '::warning::UNAVAILABLE baseline cells: https://gone.example: no longer registered' "$work/log"
[[ $(classify '') == '[[],[["other","https://other.example",null,"broken"],'"$gone"']]' ]]
if grep -qF '::error::' "$work/log"; then
    echo 'expected an unreachable endpoint not to be a regression' >&2
    exit 1
fi
[[ $(FAIL_STATUS=UNRUN classify '') == '[[],[["other","https://other.example",null,"broken"],'"$gone"']]' ]]
[[ $(FAIL_STATUS=UNRUN classify moq-transport-22) == '[[],[["other","https://other.example","rust → rust","broken"],'"$gone"']]' ]]
jq -e '.endpoints[] | select(.url == env.FAIL_URL) | .ok == false' "$work/results.json" >/dev/null
[[ $(classify '' --only moq-dev-rs) == '[[],[]]' ]]
export FAIL_URL=https://stitcher.example/moq-test
[[ $(classify moq-transport-22) == "[[],[$gone]]" ]]
echo 'ok: a baseline cell regresses on a reachable endpoint, and an unreachable, dropped, or never dialed one is told apart'

jq -e '[.relays[][]] | all(test("^[a-z-]+ → [a-z-]+$"))' "$(dirname "$script")/interop-baseline.json" >/dev/null
echo 'ok: the checked-in baseline names publisher → subscriber pairs'
