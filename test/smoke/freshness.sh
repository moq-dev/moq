#!/usr/bin/env bash
# Guard the "always test the latest published packages" policy:
#   1. no committed PACKAGE lock files (go.sum, bun.lock, Cargo.lock, ...), so
#      every run re-resolves the moq packages to their latest. flake.lock is
#      fine: it pins the dev toolchain, not the moq packages, and the moq "nix"
#      channel references the moq flake ad-hoc so the moq version is never locked;
#   2. the moq packages under test are requested as "latest", never pinned;
#   3. the one unavoidable pin (npm `playwright`, which must match the toolchain's
#      Chromium build) equals what the toolchain ships, so a toolchain bump can't
#      quietly leave it stale;
#   4. the apt/brew channels install the renamed `moq` package (never the frozen
#      `moq-cli`), and the installed version is the latest the repository serves.
#
# Run standalone (`just freshness`) or as the opening step of smoke.sh.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")"
PKG=clients/js/package.json
fail=0
note() { printf '  %-5s %s\n' "$1" "$2"; }
json_dep() { grep -oE "\"$1\"[[:space:]]*:[[:space:]]*\"[^\"]*\"" "$PKG" | sed -E 's/.*"([^"]*)"$/\1/'; }

echo "== no committed package lock files =="
# flake.lock is intentionally excluded: it locks the toolchain, not moq packages.
# Only this directory: the rest of the monorepo builds from source and locks.
locks=$(git ls-files -- . 2>/dev/null | grep -E '(^|/)(go\.sum|bun\.lock|bun\.lockb|Cargo\.lock|uv\.lock|package-lock\.json|yarn\.lock|pnpm-lock\.yaml|poetry\.lock|Pipfile\.lock|Package\.resolved|gradle\.lockfile)$' || true)
if [[ -n "$locks" ]]; then
    note FAIL "package lock files are checked in (delete them and add to .gitignore):"
    printf '        %s\n' "${locks//$'\n'/$'\n'        }"
    fail=1
else
    note ok "none tracked"
fi

echo "== moq packages requested at latest =="
for dep in @moq/watch @moq/publish; do
    ver=$(json_dep "$dep")
    if [[ "$ver" == "latest" ]]; then note ok "$dep -> \"$ver\""; else
        note FAIL "$dep pinned to \"$ver\" (want \"latest\")"
        fail=1
    fi
done
# The native-JS client (@moq/net + @moq/hang + @moq/web-transport) must also be latest.
for dep in @moq/net @moq/hang @moq/web-transport; do
    ver=$(grep -oE "\"$dep\"[[:space:]]*:[[:space:]]*\"[^\"]*\"" clients/js-native/package.json | sed -E 's/.*"([^"]*)"$/\1/')
    if [[ "$ver" == "latest" ]]; then note ok "$dep -> \"$ver\""; else
        note FAIL "$dep pinned to \"$ver\" (want \"latest\")"
        fail=1
    fi
done
# The token client (@moq/auth, driven by token.sh under node and bun) must be latest.
ver=$(grep -oE "\"@moq/auth\"[[:space:]]*:[[:space:]]*\"[^\"]*\"" clients/token/js/package.json | sed -E 's/.*"([^"]*)"$/\1/')
if [[ "$ver" == "latest" ]]; then note ok "@moq/auth -> \"$ver\""; else
    note FAIL "@moq/auth pinned to \"$ver\" (want \"latest\")"
    fail=1
fi
# The token Docker image must be the unpinned (:latest) tag, pulled fresh each run.
# shellcheck disable=SC2016  # grepping for these literal strings in token.sh; the $vars must NOT expand here
if grep -qF 'DOCKER_TOKEN_IMAGE:-moqdev/moq}' token.sh && grep -qF '"$DOCKER" pull "$DOCKER_TOKEN_IMAGE"' token.sh; then
    note ok "moqdev/moq (token cell) -> :latest (pulled each run)"
else
    note FAIL "token.sh no longer pulls an unpinned moqdev/moq :latest"
    fail=1
fi
# The media Docker channel (relay + cli wrappers) must use the unpinned (:latest)
# images, and CI must pull them fresh.
if grep -qF 'moqdev/moq-relay}' clients/docker/moq-relay && grep -qF 'moqdev/moq}' clients/docker/moq &&
    grep -qF 'docker pull moqdev/moq-relay' ../../.github/workflows/smoke.yml; then
    note ok "moqdev/moq-relay + moqdev/moq -> :latest (pulled each run)"
else
    note FAIL "the moqdev relay/cli Docker images are no longer unpinned :latest + pulled fresh"
    fail=1
fi
# The jsDelivr CDN variant must not pin @version, so it serves the latest release.
if grep -qE 'cdn\.jsdelivr\.net/npm/@moq/[a-z-]+@[0-9]' clients/js/jsdelivr/index.html; then
    note FAIL "jsdelivr/index.html pins a @moq version (drop @x.y.z so the CDN serves latest)"
    fail=1
else
    note ok "jsdelivr @moq/* -> unpinned (latest)"
fi
# shellcheck disable=SC2016  # grepping for this literal line in smoke.sh; $PY must NOT expand here
if grep -q 'uv pip install --quiet --python "$PY" moq-rs' smoke.sh; then
    note ok "moq-rs -> uv pip install (unpinned)"
else
    note FAIL "smoke.sh no longer installs moq-rs unpinned"
    fail=1
fi
if grep -q 'go get "moq.dev/moq@latest"' smoke.sh; then
    note ok "moq.dev/moq -> go get @latest"
else
    note FAIL "smoke.sh no longer go-gets moq.dev/moq @latest"
    fail=1
fi
# Both relays and the local integrity client deliberately follow a branch head:
# moq-dev/moq's default branch, and cloudflare/moq-rs's draft-18 branch, since its
# default speaks only moq-transport-16. A rev or tag would silently turn this into
# a stale snapshot rather than a Git-head smoke test.
# shellcheck disable=SC2016  # the greps match literal variable references
builds_head() {
    # builds_head <script> <repo variable>: the script builds that repo through
    # its build_git with no branch argument, whose shallow clone then takes the
    # default branch.
    grep -qE "build_git \"\\\$$2\" [^ ]+ [^ ]+( >|$)" "$1" &&
        grep -qE 'git clone --quiet --depth 1 (\$\{branch:\+--branch "\$branch"\} )?"\$repo" "\$dir"' "$1"
}
# shellcheck disable=SC2016  # the greps match literal variable references
if grep -q 'git = "https://github.com/cloudflare/moq-rs", branch = "draft-18-dev"' clients/cloudflare/Cargo.toml &&
    ! grep -qE '(^|[,{[:space:]])(rev|tag)[[:space:]]*=' clients/cloudflare/Cargo.toml &&
    grep -qF 'build_git "$CLOUDFLARE_MOQ_REPO" moq-relay-ietf "$TMP/cloudflare-moq" "$CLOUDFLARE_MOQ_BRANCH"' cloudflare.sh &&
    grep -qF 'CLOUDFLARE_MOQ_BRANCH="draft-18-dev"' cloudflare.sh; then
    note ok "cloudflare/moq-rs -> unpinned draft-18-dev head"
else
    note FAIL "cloudflare/moq-rs is no longer resolved from the unpinned draft-18-dev head"
    fail=1
fi
if builds_head cloudflare.sh MOQ_REPO; then
    note ok "moq-dev/moq relay -> unpinned Git default branch"
else
    note FAIL "moq-dev/moq relay is no longer resolved from the unpinned Git default branch"
    fail=1
fi
# Moxygen publishes its source-head interop client as an amd64 image. Keep the
# moving tag and pull it on every run; the wire draft is pinned separately for
# deliberate protocol compatibility.
# shellcheck disable=SC2016  # the grep checks for literal variable references in moxygen.sh
if grep -qF 'ghcr.io/facebookexperimental/moxygen-interop-client:latest-amd64}' moxygen.sh &&
    grep -qF '"$DOCKER" pull --platform linux/amd64 "$MOXYGEN_IMAGE"' moxygen.sh; then
    note ok "facebookexperimental/moxygen interop client -> latest-amd64 (pulled each run)"
else
    note FAIL "moxygen.sh no longer pulls the latest source-head interop client image"
    fail=1
fi
# shellcheck disable=SC2016  # the grep checks for the literal variable reference in moxygen.sh
if builds_head moxygen.sh MOQ_REPO; then
    note ok "moxygen lane moq-dev/moq relay -> unpinned Git default branch"
else
    note FAIL "moxygen lane no longer resolves moq-dev/moq from the unpinned Git default branch"
    fail=1
fi
# Swift: `from: "x"` floats to the newest compatible; an `.exact(` pin would not.
if grep -q '\.exact(' clients/swift/Package.swift; then
    note FAIL "moq-swift pinned with .exact( (want from:, which floats to latest)"
    fail=1
else
    note ok "moq-swift -> from: (floats to latest)"
fi
# Kotlin: smoke.sh resolves the release the newest moq-ffi-v* tag published.
# shellcheck disable=SC2016  # match the literal helper invocation
if grep -qF '"$SMOKE_DIR/release.sh" moq-ffi-v' smoke.sh; then
    note ok "dev.moq:moq -> latest moq-ffi release"
else
    note FAIL "smoke.sh no longer resolves the latest moq-ffi-v* release"
    fail=1
fi
# C: smoke.sh resolves the newest libmoq-v* release, never a fixed version.
# shellcheck disable=SC2016  # match the literal helper invocation
if grep -qF '"$SMOKE_DIR/release.sh" libmoq-v' smoke.sh; then
    note ok "libmoq -> latest release"
else
    note FAIL "smoke.sh no longer resolves the latest libmoq-v* release"
    fail=1
fi
# GStreamer: smoke.sh resolves the newest moq-gst-v* release, never a fixed version.
# shellcheck disable=SC2016  # match the literal helper invocation
if grep -qF '"$SMOKE_DIR/release.sh" moq-gst-v' smoke.sh; then
    note ok "moq-gst -> latest release"
else
    note FAIL "smoke.sh no longer resolves the latest moq-gst-v* release"
    fail=1
fi

echo "== system packages are the renamed moq, at the latest release =="
# The CLI ships as the `moq` apt package and brew formula; `moq-cli` is the frozen
# pre-rename name (a transitional apt package, a migrated formula) and only the
# crates.io crate keeps it. Installing it would test a stale or redirected package.
# `brew list` resolves the tap's moq-cli -> moq rename, so the frozen-formula check
# looks for a real moq-cli rack in the Cellar instead.
# Join backslash continuations first so a split install line can't slip past.
if sed -e ':a' -e '/\\$/{N;s/\\\n[[:space:]]*/ /;ba}' ../../.github/workflows/smoke.yml |
    grep -qE '(apt-get install|brew install)[^#]*moq-cli'; then
    note FAIL "smoke.yml installs moq-cli from apt/brew (install moq: the package was renamed)"
    fail=1
else
    note ok "smoke.yml installs moq, not moq-cli, from apt/brew"
fi
# SMOKE_CHANNEL names the channel CI just installed from; unset (a local run)
# there is nothing installed to compare.
# shellcheck disable=SC2016  # the dpkg-query format is its own ${Version} syntax
case "${SMOKE_CHANNEL:-}" in
    apt)
        installed=$(dpkg-query -W -f='${Version}' moq 2>/dev/null || true)
        candidate=$(apt-cache policy moq | sed -n 's/^  Candidate: //p')
        if [[ -z "$installed" ]]; then
            note FAIL "apt channel has no moq package installed"
            fail=1
        elif [[ "$installed" != "$candidate" ]]; then
            note FAIL "apt moq $installed is not the repository's latest ($candidate)"
            fail=1
        elif dpkg-query -W -f='${Status}' moq-cli 2>/dev/null | grep -q 'install ok installed'; then
            note FAIL "apt channel still has the frozen moq-cli package installed"
            fail=1
        elif [[ "$(moq --version | awk 'NR==1 {print $NF}')" != "$installed" ]]; then
            note FAIL "moq --version does not report the installed apt version $installed"
            fail=1
        else
            note ok "apt moq $installed is the latest and moq --version agrees"
        fi
        ;;
    brew)
        installed=$(brew list --versions moq 2>/dev/null | awk '{print $2}' || true)
        latest=$(brew info --json=v2 moq-dev/tap/moq | jq -r '.formulae[0].versions.stable')
        if [[ -z "$installed" ]]; then
            note FAIL "brew channel has no moq formula installed"
            fail=1
        elif [[ "${installed%%_*}" != "$latest" ]]; then
            note FAIL "brew moq $installed is not the tap's latest ($latest)"
            fail=1
        elif [[ -d "$(brew --cellar)/moq-cli" ]]; then
            note FAIL "brew channel still has the frozen moq-cli formula installed"
            fail=1
        elif [[ "$(moq --version | awk 'NR==1 {print $NF}')" != "${installed%%_*}" ]]; then
            note FAIL "moq --version does not report the installed brew version ${installed%%_*}"
            fail=1
        else
            note ok "brew moq $installed is the latest and moq --version agrees"
        fi
        ;;
    *) note ok "no apt/brew package installed to compare (SMOKE_CHANNEL=${SMOKE_CHANNEL:-unset})" ;;
esac

echo "== forced pin (npm playwright) tracks the toolchain =="
pin=$(json_dep playwright)
if [[ "$pin" == ^* || "$pin" == "~"* || "$pin" == "latest" || "$pin" == *"x" || "$pin" == *"*"* ]]; then
    note FAIL "playwright must be an exact version matching the toolchain's Chromium, got \"$pin\""
    fail=1
elif [[ -n "${PLAYWRIGHT_VERSION:-}" ]]; then
    if [[ "$pin" == "$PLAYWRIGHT_VERSION" ]]; then
        note ok "playwright $pin == toolchain $PLAYWRIGHT_VERSION"
    else
        note FAIL "playwright pinned to $pin but the toolchain ships $PLAYWRIGHT_VERSION; run just update-toolchain, then re-enter the smoke shell"
        fail=1
    fi
else
    note warn "PLAYWRIGHT_VERSION unset (not a nix shell); can't confirm \"$pin\" matches the Chromium in use"
fi

if [[ "$fail" -eq 0 ]]; then
    echo "freshness: ok"
else
    echo "freshness: FAILURES detected" >&2
    exit 1
fi
