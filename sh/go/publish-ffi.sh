#!/usr/bin/env bash
set -euo pipefail

# Publish the staged moq.dev/moq-ffi module and its per-platform lib modules to
# the go.moq.dev module proxy as v${BUILD_VERSION}, lockstep with the moq-ffi
# crate: build their GOPROXY files, upload them to the go-moq-dev bucket, then
# download the version through moq.dev's vanity tag, which also has
# sum.golang.org record their hashes.
#
# Required environment:
#   BUILD_VERSION  - version string (e.g. 0.4.27)
#   R2_ACCESS_KEY_ID, R2_SECRET_ACCESS_KEY - unless --dry-run; see infra/go/r2.sh
#
# Flags:
#   --dry-run  Build the GOPROXY files and print their go.sum lines, uploading
#              nothing.
#
# Expects the staged Go module tarball under `go-out/`, produced by
# package-ffi.sh as `moq-ffi-${BUILD_VERSION}-go.tar.gz`. The version's time is
# the checked-out commit's, so a rerun rebuilds an identical .info and .mod,
# which the upload skips. A module version whose .zip is already in the bucket was
# uploaded by an earlier run, whose native build may differ by a byte, or by
# infra/go/backfill.sh, whose .info has the mirror commit's time, so its files
# stay: a rerun uploads only whichever of .mod and .info the bucket lacks,
# then relists and verifies it.

DRY_RUN=false
while [[ $# -gt 0 ]]; do
    case $1 in
        --dry-run)
            DRY_RUN=true
            shift
            ;;
        -h | --help)
            grep '^#' "$0" | sed 's/^# \{0,1\}//'
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            exit 1
            ;;
    esac
done

: "${BUILD_VERSION:?BUILD_VERSION is required}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INFRA_DIR="$(cd "$SCRIPT_DIR/../../infra/go" && pwd)"
VERSION="v${BUILD_VERSION}"

TARBALL="$PWD/go-out/moq-ffi-${BUILD_VERSION}-go.tar.gz"
[[ -f "$TARBALL" ]] || {
    echo "Error: missing $TARBALL" >&2
    exit 1
}

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

tar -xzf "$TARBALL" -C "$WORK"
STAGED="$WORK/moq-ffi-${BUILD_VERSION}-go"
[[ -d "$STAGED" ]] || {
    echo "Error: tarball did not contain $STAGED" >&2
    exit 1
}

# The module and its nested lib/<goos>_<goarch> modules publish as one version.
# A module whose .zip is already in the bucket keeps its files (see above), so
# only the modules this run uploads are checked against what resolves.
TIME=$(git -C "$SCRIPT_DIR" log -1 --format=%cI)
WANT=()
held_all=""
if [[ "$DRY_RUN" != true ]]; then
    # shellcheck source=infra/go/r2.sh
    source "$INFRA_DIR/r2.sh"
    # Recursive from the bucket root, so a module with no versions yet lists empty.
    held_all=$(rclone lsf -R --files-only --include "/moq.dev/moq-ffi/**/$VERSION.*" "$BUCKET")
fi
for dir in "$STAGED" "$STAGED"/lib/*/; do
    dir="${dir%/}"
    if [[ "$dir" != "$STAGED" && ! -f "$dir/libmoq_ffi.a" && ! -f "$dir/moq_ffi.lib" ]]; then
        echo "Error: $dir has no native library; every platform must ship" >&2
        exit 1
    fi
    sums=$(GOWORK=off go -C "$SCRIPT_DIR/modzip" run . \
        -dir "$dir" -version "$VERSION" -time "$TIME" -out "$WORK/proxy")
    echo "$sums"
    module="${sums%% *}"
    held=$(grep -F "$module/@v/" <<<"$held_all" | sed 's|.*/||' || true)
    if grep -qxF "$VERSION.zip" <<<"$held"; then
        echo "$module@$VERSION's zip is already in the bucket: completing, relisting, and verifying it instead of uploading this build."
        for name in $held; do
            rm -f "$WORK/proxy/$module/@v/$name"
        done
    else
        WANT+=("$(head -1 <<<"$sums")")
    fi
done
find "$WORK/proxy" -type f | sort

if [[ "$DRY_RUN" == true ]]; then
    echo "Dry-run: not uploading."
    exit 0
fi

"$INFRA_DIR/upload.sh" "$WORK/proxy"

# The path a `GOPROXY=direct` user takes, and the first fetch of each module
# through proxy.golang.org, which sum.golang.org then pins.
GOT=$("$INFRA_DIR/verify.sh" --proxy direct "$VERSION")
for want in ${WANT[@]+"${WANT[@]}"}; do
    if ! grep -qxF "$want" <<<"$GOT"; then
        echo "Error: moq.dev/moq-ffi@$VERSION resolves to different modules than were uploaded:" >&2
        echo "  uploaded: $want" >&2
        printf '  resolved: %s\n' "$GOT" >&2
        exit 1
    fi
done
echo "Published moq.dev/moq-ffi@$VERSION to go.moq.dev:"
echo "$GOT"
