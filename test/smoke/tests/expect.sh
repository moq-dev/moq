#!/usr/bin/env bash
# Exercise the release version check against stub binaries.
set -euo pipefail
script=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)/expect.sh
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# shellcheck disable=SC2016  # the stub expands these when it runs
printf '#!/usr/bin/env bash\n[[ "$*" == --version ]] && printf "%%b\\n" "$REPORTED"\n' >"$work/bin"
chmod +x "$work/bin"

check() {
    # check <exit status> <tag> <what --version prints> [variable naming the binary]
    local want=$1 status=0
    env -u RELAY_BIN -u CLI_BIN "${4:-CLI_BIN}=$work/bin" REPORTED="$3" "$script" "$2" >"$work/out" 2>&1 || status=$?
    [[ "$status" -eq "$want" ]] || {
        echo "expect $2 against '$3': exit $status, want $want" >&2
        cat "$work/out" >&2
        exit 1
    }
}

check 0 moq-cli-v0.22.9 "moq 0.22.9"
check 0 moq-cli-v0.22.9 "moq 0.22.10"
check 0 moq-relay-v0.22.6 "moq-relay 0.22.6" RELAY_BIN
check 0 moq-cli-v0.22.9 'moq 0.22.9\nfeatures: none 0.1.0'
check 1 moq-cli-v0.22.10 "moq 0.22.9"
check 1 moq-relay-v0.22.6 "moq-relay 0.22.5" RELAY_BIN
check 1 moq-cli-v0.22.9 "moq unknown"
check 1 moq-cli-v0.22.9 ""
check 2 moq-ffi-v0.22.9 "moq 0.22.9"
check 2 0.22.9 "moq 0.22.9"
check 2 "" "moq 0.22.9"
echo "expect: ok"
