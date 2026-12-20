#!/usr/bin/env bash
# Shared jq invocation for scripts that need jq's Windows --binary behavior.
# jq 1.7.1 rejects --binary on POSIX, while Windows jq uses it to preserve bytes.
jq_binary_supported=false
command -v jq >/dev/null 2>&1 || {
    echo "jq is required" >&2
    exit 127
}
if command jq --binary -n null >/dev/null 2>&1; then
    jq_binary_supported=true
fi

jq() {
    if [[ "$jq_binary_supported" == true ]]; then
        command jq "$@"
        return
    fi

    local arg
    local -a args=()
    local stripped=false
    for arg in "$@"; do
        if [[ "$arg" == --binary && "$stripped" == false ]]; then
            stripped=true
        else
            args+=("$arg")
        fi
    done
    command jq "${args[@]}"
}
