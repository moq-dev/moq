#!/usr/bin/env bash
#
# Create (or refresh) a demo worker's virtualenv.
#
# Python 3.12: Pipecat supports it and CARLA 0.9.16 ships wheels up to cp312.
#
# moq comes from this checkout's py/ rather than PyPI, so the worker always
# runs the bindings of the tree it ships in: moq-ffi built by maturin from
# rs/moq-ffi, and the pure-Python moq-rs wrapper installed editable over it.
set -euo pipefail

demo="$(cd "$1" && pwd)"
repo="$(cd "$(dirname "$0")/../.." && pwd)"
venv="$demo/.venv"

# The devshell exports a PYTHONPATH into its own Python's site-packages. A venv
# does not override it, so a 3.12 interpreter would import packages built for
# another version and fail somewhere unrelated. python.sh does the same.
export PYTHONPATH=

# The dev shell limits uv to its own Python, which is newer than 3.12.
UV_PYTHON_PREFERENCE=managed uv venv --allow-existing --python 3.12 "$venv"

# Install the worker and its dependencies.
uv pip install --python "$venv/bin/python" --quiet -e "$demo"

# maturin comes from the root workspace's locked dev tools, the same one
# `just py` builds with, but installs into this venv: VIRTUAL_ENV picks the
# target. Release, since this is the runtime the worker publishes through.
uv sync --project "$repo" --locked --no-install-workspace --quiet
(
    cd "$repo"
    VIRTUAL_ENV="$venv" "$repo/.venv/bin/maturin" develop --locked --release --uv
)

# --no-deps: moq-rs depends on moq-ffi, which maturin just installed from this
# tree; resolving it again would fetch a release from PyPI over it.
uv pip install --python "$venv/bin/python" --quiet --no-deps -e "$repo/py/moq-rs"

echo "venv: ready at $venv" >&2
