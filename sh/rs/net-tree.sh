#!/usr/bin/env bash
set -euo pipefail

# moq-mux needs Tokio through kio's timers, but neither the muxer nor mp4-atom uses it directly.
direct=$(cargo tree --locked -p moq-mux -e normal --depth 1 --prefix none --format '{p} [{f}]')
if grep -E '^tokio |^mp4-atom .*\[[^]]*tokio' <<<"$direct"; then
    echo "moq-mux must keep Tokio out of its direct dependencies and mp4-atom" >&2
    exit 1
fi

# Workspace builds and the relay's own test fixture enable the standalone server.
# Check the library alone, as an embedder with its own HTTP server would build it.
relay=$(cargo tree --locked -p moq-relay --no-default-features -e normal --prefix none)
if grep -E '^(axum|axum-core|axum-server|matchit|prometheus-client|moq-uring|io-uring|toml) ' <<<"$relay"; then
    echo "moq-relay without default features pulled in a standalone server dependency" >&2
    exit 1
fi
for features in "" metrics toml uring web _kixel; do
    CARGO_BUILD_WARNINGS=deny cargo check --locked -p moq-relay --lib --no-default-features --features "$features"
done
