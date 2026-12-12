#!/usr/bin/env bash
#
# Run the Voice demo worker's venv interpreter with an environment its wheels
# can load. Every entry point goes through here so the two fixes below live in
# one place.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
venv="$here/.venv"

if [[ ! -x "$venv/bin/python" ]]; then
    echo "python.sh: no venv; run 'just voice venv' first." >&2
    exit 1
fi

# 1. The devshell exports a PYTHONPATH into its own Python's site-packages. A
#    venv does not override it, so a 3.12 interpreter would import packages
#    built for another version and fail somewhere unrelated.
export PYTHONPATH=

# 2. manylinux wheels (Pipecat's loudness/onnxruntime wheels and moq's cdylib)
#    link libstdc++ and libz, which under Nix are in no default loader path.
#    Ask the compiler on PATH where they are rather than hardcoding store hashes
#    that move with every nixpkgs bump. macOS wheels need none of this.
if [[ "$(uname -s)" == Linux ]]; then
    libs=()
    for lib in libstdc++.so.6 libz.so.1; do
        found="$(g++ -print-file-name="$lib")"
        # g++ echoes the bare name back when it cannot place the library.
        [[ "$found" == /* ]] && libs+=("$(dirname "$found")")
    done
    if [[ ${#libs[@]} -eq 0 ]]; then
        echo "python.sh: g++ cannot locate libstdc++ or libz; run inside the devshell." >&2
        exit 1
    fi

    LD_LIBRARY_PATH="$(
        IFS=:
        echo "${libs[*]}"
    )${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export LD_LIBRARY_PATH
fi

# 3. uv's standalone CPython looks for an FHS OpenSSL CA bundle that NixOS
#    does not keep at the compiled-in path, and minimal systemd user units
#    do not inherit SSL_CERT_FILE. Point OpenSSL at the system CA bundle when
#    unset so aiohttp/httpx/websockets verify TLS cleanly everywhere.
if [[ -z "${SSL_CERT_FILE:-}" ]]; then
    for bundle in /etc/ssl/certs/ca-bundle.crt /etc/ssl/certs/ca-certificates.crt; do
        if [[ -r "$bundle" ]]; then
            export SSL_CERT_FILE="$bundle"
            break
        fi
    done
fi

exec "$venv/bin/python" "$@"
