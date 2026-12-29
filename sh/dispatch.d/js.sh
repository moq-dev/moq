# shellcheck shell=bash disable=SC2154
# The Bun workspace, and the media tests that run on Bun.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# Dependency setup uses sh/js/install.py (locked) across every entry point,
# and fix already sets limit=1, so read-only JS/Bun checks run in parallel.
# Biome lints every file type below; it also reads Markdown, but with its
# formatter off (biome.jsonc) finds nothing there, so a doc diff skips it. YAML
# stays for its parse errors. Its type-aware rules (noFloatingPromises,
# useExhaustiveSwitchCases) and noImportCycles read across files, so a change
# to a script, a GritQL rule, or what resolves imports checks the whole
# repository, while data and docs check alone. It registers before js so that
# fix runs it first, since Biome can fix sources that the package build
# rejects, such as a type-only export. `just biome` also holds js/common/*.allow, the
# shrinking lint lists, so editing one selects it without widening Biome's own run.
module biome '\.([mc]?[jt]sx?|vue|svelte|astro|grit|jsonc?|css|html|graphql|gql|ya?ml)$|(^|/)\.gitignore$|^sh/js/biome\.sh$|^js/common/[^/]*\.allow$|^flake\.(nix|lock)$|^nix/biome-cli\.nix$' \
    tools='bun uv' fix \
    full='\.grit$|(^|/)(tsconfig[^/]*\.json|package\.json|bun\.lockb?|biome\.jsonc|\.gitignore)$|^sh/js/biome\.sh$|^(flake\.(nix|lock)|nix/biome-cli\.nix)$'
# The JS tests also read shared JSON vectors; sh/js/workspace.py
# fails a check that reads a cross-tree input this pattern misses.
# Root Nix inputs own the browser version every npm Playwright pin matches.
# JS package builds replace js/*/dist/, which fallow resolves js/*/test-dts/*.ts
# imports against, so `just js dead-code` takes the dist lock.
module js '^(LICENSE-(APACHE|MIT)$|vectors/|js/|bench/browser/|demo/web/|test/(audio-quality/|interop/clients/js(-native)?/|receive-credit/|stream-credit/|video/|lib/|qmux/)|doc/concept/audio-jitter/|rs/[^/]+/.*\.json$|sh/js/|package\.json$|bun\.lock(b)?$|biome\.jsonc$|flake\.(nix|lock)$)' \
    tools='bun python3 uv' lane=js_dist fix
module js_static '^(sh/rs/stats-docs\.py$|rs/moq-ffi/)' \
    tools='bun python3 uv' lane=js_dist
# Documentation and non-package harnesses are site inputs. Keep them out of the
# package check and test task keys while retaining one cached site task.
module js_doc '^(doc/|drafts/|skills/|test/)' \
    tools='bun python3 uv' lane=js_dist
# Type-check the root README's fences without the package builds and tests js runs, which
# checks them too when a diff selects it.
module js_snippets '^README\.md$' \
    tools='bun python3 uv' lane=js_dist
module js_test '^(LICENSE-(APACHE|MIT)$|vectors/|js/|bench/browser/|demo/web/|test/(audio-quality/|interop/clients/js(-native)?/|receive-credit/|stream-credit/|video/|lib/|qmux/)|doc/concept/audio-jitter/|rs/[^/]+/.*\.json$|sh/js/|package\.json$|bun\.lock(b)?$|biome\.jsonc$|flake\.(nix|lock)$)' \
    tools='bun python3 uv' lane=js_test
# fallow over the whole workspace: removing the last use of an export in one
# package leaves it dead in the package that defines it, which a run scoped to
# the changed packages would never analyze.
module dead_code '(\.([mc]?[jt]sx?|vue)|(^|/)package\.json|^bun\.lock|^\.fallowrc\.jsonc)$' \
    tools='bun uv' strict
# The recorded-trace replays play through the player's container consumer and
# ring on a simulated clock: deterministic, seconds long, and only Bun (plus uv
# for the install step), so they gate every diff that can move a row. It shares
# its own install lock so it can run beside js.
module audio_quality '^(js/(hang|watch|net|signals|clock)/|test/audio-quality/|test/lib/|test/justfile$)' \
    tools='bun uv'
# Compare generated arrivals, PCM and stretch decisions in both receivers.
module audio_properties '^(js/hang/src/container/jitter\.ts$|js/watch/src/audio/|rs/moq-audio/|rs/moq-mux/src/estimate\.rs$|test/audio-properties\.ts$)' \
    tools='bun uv cargo' compiles=check lane=rust
# The video-quality pop metric and grade, on rows built by hand: the scoring itself
# needs the corpus and minutes of CPU, so it runs nightly.
module video_quality '^test/video-quality/' \
    tools='python3'
# Workers with lockfiles outside the Bun workspace.
module workers '^(infra/|demo/pub/|sh/js/workers\.sh$)' \
    tools='bun'

check_biome() {
    # Strict CI keeps the full cross-file scan. Local checks stay on changed
    # files unless a config or allow-list change makes the module whole.
    if [[ -n "${CI_STRICT:-}" && ("${NEXTEST_PROFILE:-}" == ci || -n "${GITHUB_ACTIONS:-}") ]]; then
        run just biome
    else
        files biome
        [[ ! -s "$listed" ]] || run just biome --files="$listed"
    fi
}
fix_biome() {
    files biome
    [[ ! -s "$listed" ]] || run just biome-fix --files="$listed"
}
check_js_static() {
    # The uncached full JS workspace check already includes the repo-wide static
    # checks. Avoid running that same scan again when both modules are selected.
    if ! cached && [[ " ${selected[*]} " == *" js "* ]] &&
        { [[ "$js_list" == --all ]] || [[ -s "$js_list" ]]; }; then
        return 0
    fi
    if cached; then task --only js-static; else run python3 sh/js/workspace.py static --all; fi
}
check_js() {
    if cached; then
        TMPDIR="$logs" task --only js-static
        # Give the site only this dispatch's completed package builds. Quest passes
        # TMPDIR through without making its unique path part of the task cache key.
        : >"$logs/moq-js-built"
        TMPDIR="$logs" task --only js-check
        if [[ -n "$all" ]]; then MOQ_DOC_FULL_BUILD=1 TMPDIR="$logs" task --only js-doc; else TMPDIR="$logs" task --only js-doc; fi
    else
        if [[ -n "$all" ]]; then MOQ_DOC_FULL_BUILD=1 run just js check-changed "$js_list"; else run just js check-changed "$js_list"; fi
        run python3 doc/lib/snippets/check.py ts
    fi
}
check_js_doc() {
    # A package change already runs the site task in check_js.
    [[ " ${selected[*]} " == *" js "* ]] && return 0
    if cached; then
        task --only js-static
        task --only js-doc
    else
        run python3 sh/js/workspace.py static --all
        run python3 doc/lib/snippets/check.py ts
        run python3 sh/js/workspace.py check --units moq-doc
        run python3 sh/js/workspace.py test --units moq-doc
    fi
}
check_js_snippets() {
    run just js install frozen
    run python3 doc/lib/snippets/check.py ts
}
fix_js() { run just js fix-changed "$js_list"; }
test_js_test() { if cached; then task --only js-test; else run just js test-changed "$js_list"; fi; }
check_dead_code() { if cached; then task --only dead_code; else run just js dead-code; fi; }
check_audio_quality() { run just test audio-quality --replays --enforce; }
check_audio_properties() {
    if [[ ${IN_MOQ_NARROW_SHELL:-} == js ]]; then
        run nix develop .#rs -c just test audio-properties
    else
        run just test audio-properties
    fi
}
check_video_quality() { run python3 test/video-quality/analyze.test.py; }
check_workers() { run just js workers; }
