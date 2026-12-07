#!/usr/bin/env bash
#
# Shared release helpers for GitHub Actions workflows.
# Usage:
#   release.sh parse-version <prefix>          - extract SemVer from GITHUB_REF given a tag prefix
#   release.sh prev-tag <prefix>               - find the tag immediately before the current one
#   release.sh notes <tag> [prev_tag]          - print the release notes for <tag> since [prev_tag]
#   release.sh create <artifacts_dir>          - create or update a GitHub release with artifacts + checksum manifest
#   release.sh git-tag-exists <repo> <tag>     - check whether a tag exists on a remote repo
#   release.sh read-version <pyproject.toml>   - read `version = "x.y.z"` from a manifest
#   release.sh pypi-exists <dist> <version>    - check whether <dist>==<version> is already on PyPI
#   release.sh maven-exists <group> <artifact> <version>
#   release.sh ffi-unreleased <version>
#
# Environment:
#   GITHUB_REF        - set by GitHub Actions (e.g. refs/tags/moq-relay-v1.2.3)
#   GITHUB_OUTPUT     - set by GitHub Actions (for writing step outputs)
#   GH_TOKEN          - required for `create` subcommand
#   RELEASE_CHECKSUMS - manifest filename for `create` (default SHA256SUMS). Set
#                       it when more than one workflow publishes into the same
#                       release, so each writes its own manifest.

set -euo pipefail

# Parse a SemVer version from GITHUB_REF given a tag prefix.
# Writes version=<ver> to $GITHUB_OUTPUT.
#
# Off a tag (the nightly and manual dry-runs of a release workflow), the
# version is whatever the crate is at: rs/<prefix>/Cargo.toml.
parse_version() {
    local prefix="$1"
    local ref="${GITHUB_REF#refs/tags/}"
    local version

    if [[ "$GITHUB_REF" != refs/tags/* ]]; then
        local manifest="rs/${prefix}/Cargo.toml"
        version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$manifest" | head -n1)
        if [[ -z "$version" ]]; then
            echo "Could not read version from $manifest" >&2
            exit 1
        fi
        echo "Using version from $manifest (dry-run): ${version}"
    elif [[ "$ref" =~ ^${prefix}-v([0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?)$ ]]; then
        version="${BASH_REMATCH[1]}"
        echo "Parsed version: ${version}"
    else
        echo "Tag format not recognized: $ref (expected ${prefix}-v<semver>)" >&2
        exit 1
    fi
    echo "version=${version}" >>"$GITHUB_OUTPUT"
}

# Find the tag immediately before the current one (by version sort order).
# Writes tag=<prev> to $GITHUB_OUTPUT.
prev_tag() {
    local prefix="$1"
    local current_tag="${GITHUB_REF#refs/tags/}"

    local prev
    prev=$(git tag --list "${prefix}-v*" --sort=v:refname |
        awk -v cur="$current_tag" '$0 == cur { print prev; found=1; exit } { prev=$0 } END { if (!found) print "" }')

    echo "tag=${prev}" >>"$GITHUB_OUTPUT"
    echo "Previous tag: ${prev:-none}"
}

# Write a checksum manifest for every file in <artifacts_dir>, in
# `sha256sum -c` format. The name comes from $RELEASE_CHECKSUMS so that
# workflows sharing a release each own a manifest: a single shared name would
# make the last uploader's partial manifest replace everyone else's.
# Args: <artifacts_dir>
write_checksums() {
    local artifacts_dir="$1"
    local manifest="${RELEASE_CHECKSUMS:-SHA256SUMS}"
    local names=()
    local path
    for path in "$artifacts_dir"/*; do
        if [[ -f "$path" && "$(basename "$path")" != SHA256SUMS* ]]; then
            names+=("$(basename "$path")")
        fi
    done
    if [[ ${#names[@]} -eq 0 ]]; then
        echo "No artifacts in $artifacts_dir to checksum" >&2
        exit 1
    fi
    (cd "$artifacts_dir" && sha256 "${names[@]}" >"$manifest")
    echo "Wrote $artifacts_dir/$manifest:"
    cat "$artifacts_dir/$manifest"
}

# sha256sum is coreutils; macOS ships shasum instead.
sha256() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

# GitHub's generated notes for <tag> since <prev_tag>, or a link to the full
# diff when they exceed the 125,000 characters a release body may hold, as the
# first release after a shared cut does across thousands of PRs.
# Args: <tag> <prev_tag>
release_notes() {
    local tag="$1"
    local prev_tag="$2"
    local repo="${GITHUB_REPOSITORY:?GITHUB_REPOSITORY must be set}"
    local -a args=(-f "tag_name=$tag")
    if [ -n "$prev_tag" ]; then
        args+=(-f "previous_tag_name=$prev_tag")
    fi
    local body
    body=$(gh api "repos/$repo/releases/generate-notes" "${args[@]}" --jq .body)
    # Below the cap, since the body gains a trailing newline.
    if ((${#body} < 125000)); then
        printf '%s\n' "$body"
    elif [ -n "$prev_tag" ]; then
        printf '**Full Changelog**: https://github.com/%s/compare/%s...%s\n' "$repo" "$prev_tag" "$tag"
    else
        printf '**Full Changelog**: https://github.com/%s/commits/%s\n' "$repo" "$tag"
    fi
}

# Create or update a GitHub release with artifacts and their checksum manifest.
# Args: <artifacts_dir>
# Reads tag/title/prev_tag from environment or step outputs.
create_release() {
    local artifacts_dir="$1"
    local tag="${RELEASE_TAG:?RELEASE_TAG must be set}"
    local title="${RELEASE_TITLE:?RELEASE_TITLE must be set}"
    local prev_tag="${RELEASE_PREV_TAG:-}"

    write_checksums "$artifacts_dir"

    # Several language workflows fire on the same moq-ffi-v* tag and publish
    # into one release, so this can run concurrently with itself. Losing the
    # create race is expected: fall back to uploading this job's assets.
    if ! gh release view "$tag" >/dev/null 2>&1; then
        echo "Creating new release..."
        local notes="$artifacts_dir.notes.md"
        release_notes "$tag" "$prev_tag" >"$notes"
        if gh release create "$tag" \
            --title "$title" \
            --notes-file "$notes" \
            "$artifacts_dir"/*; then
            return
        fi
        if ! gh release view "$tag" >/dev/null 2>&1; then
            echo "Create failed and no other job created $tag" >&2
            exit 1
        fi
        echo "Create failed; another job won the race." >&2
    fi

    echo "Release exists, updating assets and metadata..."
    gh release upload "$tag" "$artifacts_dir"/* --clobber
    gh release edit "$tag" --title "$title"
}

# Check whether a bare-semver tag already exists on a remote repo. This is the
# release gate for the independently-versioned Swift wrapper (like release-plz
# checking the registry): the mirror's git tag is the source of truth, so a
# version that's already published is a no-op. Writes exists=true|false to
# $GITHUB_OUTPUT. A connection failure is fatal rather than silently
# re-publishing.
git_tag_exists() {
    local repo="$1"
    local tag="$2"
    local url="https://github.com/${repo}"

    local out
    out=$(git ls-remote --tags "$url" "refs/tags/${tag}") || {
        echo "Failed to query tags on $url" >&2
        exit 1
    }

    local exists
    if [[ -n "$out" ]]; then exists=true; else exists=false; fi

    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "exists=${exists}" >>"$GITHUB_OUTPUT"
    fi
    echo "Tag ${repo}@${tag}: exists=${exists}"
}

# Read the static `version = "x.y.z"` from the [project] table of a
# pyproject.toml. Scoped to [project] so a `version` key in another table
# (e.g. a [tool.*] section) can't be picked up by mistake. Writes
# version=<ver> to $GITHUB_OUTPUT and stdout.
read_version() {
    local manifest="$1"
    local version
    version=$(sed -n '/^\[project\]/,/^\[/{
        s/^[[:space:]]*version[[:space:]]*=[[:space:]]*"\([^"]*\)".*/\1/p
    }' "$manifest" | head -n1)
    if [[ -z "$version" ]]; then
        echo "Could not read version from [project] in $manifest" >&2
        exit 1
    fi
    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "version=${version}" >>"$GITHUB_OUTPUT"
    fi
    echo "$version"
}

# Check whether a distribution+version is already published on PyPI. This is the
# release gate (like release-plz checking the registry): the git tag is just a
# record, the registry is the source of truth. Writes exists=true|false to
# $GITHUB_OUTPUT. A non-200/404 response is treated as fatal rather than
# silently re-publishing.
pypi_exists() {
    local dist="$1"
    local version="$2"
    local url="https://pypi.org/pypi/${dist}/${version}/json"

    # Retry transient failures so a network blip doesn't fail the release gate.
    local code
    code=$(curl -s -o /dev/null -w '%{http_code}' --max-time 10 --retry 3 --retry-connrefused "$url" 2>/dev/null || true)

    local exists
    case "$code" in
        200) exists=true ;;
        404) exists=false ;;
        *)
            echo "Unexpected status $code querying $url" >&2
            exit 1
            ;;
    esac

    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "exists=${exists}" >>"$GITHUB_OUTPUT"
    fi
    echo "PyPI ${dist}==${version}: exists=${exists}"
}

# Check whether maven.moq.dev publishes an artifact version: its
# maven-metadata.xml lists it, which infra/maven/upload.py writes only after
# every file. Writes exists=true|false to $GITHUB_OUTPUT. A 404 means the
# artifact has no versions; any other non-200 status is fatal so an outage does
# not look like a fresh version.
maven_exists() {
    local group="$1"
    local artifact="$2"
    local version="$3"
    local url="https://maven.moq.dev/${group//.//}/${artifact}/maven-metadata.xml"

    local body code
    body=$(mktemp)
    # A transfer that dies mid-body exits nonzero even after a 200, and a
    # truncated listing must not read as a missing version.
    if ! code=$(curl -sS -o "$body" -w '%{http_code}' --max-time 10 --retry 3 --retry-connrefused "$url"); then
        rm -f "$body"
        echo "Failed to fetch $url" >&2
        exit 1
    fi

    local exists
    case "$code" in
        200) if grep -qF "<version>${version}</version>" "$body"; then exists=true; else exists=false; fi ;;
        404) exists=false ;;
        *)
            rm -f "$body"
            echo "Unexpected status $code querying $url" >&2
            exit 1
            ;;
    esac
    rm -f "$body"

    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "exists=${exists}" >>"$GITHUB_OUTPUT"
    fi
    echo "Maven ${group}:${artifact}:${version}: exists=${exists}"
}

# Check whether rs/moq-ffi changed since its moq-ffi-v<version> tag. The
# wrappers build against bindings generated from this checkout but depend on
# the published moq-ffi, so releasing one while this is true can ship calls to
# FFI API that no published moq-ffi has. Callers defer instead: release-plz
# bumps and tags moq-ffi, and each language's FFI release then publishes its
# wrapper (Kotlin's beside its bindings, in release-kt-ffi.yml). A
# tag missing from the checkout (which needs fetch-depth: 0) means that release
# is mid-flight, so it counts too.
# Writes unreleased=true|false to $GITHUB_OUTPUT.
ffi_unreleased() {
    local version="$1"
    local tag="moq-ffi-v${version}"

    local unreleased=false
    if ! git rev-parse --verify --quiet "refs/tags/${tag}" >/dev/null; then
        echo "::warning::${tag} is not tagged yet; deferring the wrapper release to the FFI release chain."
        unreleased=true
    elif ! git diff --quiet "$tag" HEAD -- rs/moq-ffi; then
        echo "::warning::rs/moq-ffi changed since ${tag}; deferring the wrapper release to the FFI release chain."
        git diff --stat "$tag" HEAD -- rs/moq-ffi
        unreleased=true
    fi

    if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
        echo "unreleased=${unreleased}" >>"$GITHUB_OUTPUT"
    fi
    echo "moq-ffi ${version}: unreleased=${unreleased}"
}

# Dispatch subcommands
case "${1:-}" in
    parse-version) parse_version "$2" ;;
    prev-tag) prev_tag "$2" ;;
    notes) release_notes "$2" "${3:-}" ;;
    create) create_release "$2" ;;
    git-tag-exists) git_tag_exists "$2" "$3" ;;
    read-version) read_version "$2" ;;
    pypi-exists) pypi_exists "$2" "$3" ;;
    maven-exists) maven_exists "$2" "$3" "$4" ;;
    ffi-unreleased) ffi_unreleased "$2" ;;
    *)
        echo "Usage: $0 {parse-version|prev-tag|notes|create|git-tag-exists|read-version|pypi-exists|maven-exists|ffi-unreleased} <args>" >&2
        exit 1
        ;;
esac
