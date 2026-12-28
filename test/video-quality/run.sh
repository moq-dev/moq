#!/usr/bin/env bash
# Encode and transcode the corpus, score every frame with VMAF, and grade each row.
set -euo pipefail

if [[ "${GITHUB_ACTIONS:-}" != true && "${LOCAL_SUPERVISED:-}" != 1 ]]; then
    exec bash "$(dirname "$0")/../../sh/local.sh" bash "$0" "$@"
fi
DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORKSPACE=$(cd "$DIR/../.." && pwd)

# Listing the rows, preparing an open clip, probing the private bucket, and setting
# budgets from earlier runs build nothing.
for arg in "$@"; do
    case "$arg" in
        --list | --prepare | --prepare=* | --probe | --measure) exec python3 "$DIR/run.py" "$@" ;;
    esac
done

# shellcheck source-path=SCRIPTDIR source=../lib/harness.sh
source "$DIR/../lib/harness.sh"
harness_begin video-quality "just test video-quality$(harness_argv "$@")"
for tool in cargo ffmpeg vmaf curl; do
    command -v "$tool" >/dev/null || {
        echo "error: $tool is not on PATH; run from the dev shell (nix develop)" >&2
        exit 1
    }
done
# Cargo builds in the workspace, whose .cargo/config.toml applies; run.py stays in the
# caller's directory, as the recipe runs there, so path arguments resolve against it.
# Optimized: a debug OpenH264 and decode take several times as long per frame. Without the
# release profile's fat LTO, which takes minutes after every edit and codes the same pictures.
TARGET=$(
    cd "$WORKSPACE" &&
        cargo build --locked --profile harness \
            --config 'profile.harness.inherits="release"' \
            --config 'profile.harness.lto=false' \
            --config 'profile.harness.codegen-units=16' \
            -p moq-transcode --features openh264,nvidia,v4l2,vaapi --example video-quality >&2 &&
        cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys;print(json.load(sys.stdin)["target_directory"])'
)
harness_stage bin/video-quality "$TARGET/harness/examples/video-quality"
python3 "$DIR/run.py" --run "$HARNESS_RUN" --tool "$HARNESS_RUN/bin/video-quality" "$@"
