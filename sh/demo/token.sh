#!/usr/bin/env bash
# Sign the local development tokens (demo-web.jwt, demo-cli.jwt) with root.jwk
# in the current directory, replacing any from an earlier run.
#
# They last a day; run this again for fresh ones.
#
# Usage: sh/demo/token.sh, from demo/relay.
set -euo pipefail
umask 077

cargo run --quiet --bin moq -- auth sign --key root.jwk --ttl 1d \
    --root demo --subscribe '' --publish 'me' \
    >demo-web.jwt

cargo run --quiet --bin moq -- auth sign --key root.jwk --ttl 1d \
    --root demo --publish '' \
    >demo-cli.jwt
