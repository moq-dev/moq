# [S] Cargo feature review before the cut: delta pass

## Goal

Every Cargo feature added or changed since the first pass (2026-11-14) has
been judged before the release ships, by the same rules: defaults build
nothing expensive or system-dependent; each feature that remains is a vendor
integration or a system dependency and lives in the crate that owns that
integration, forwarded by dependents under the same name; a feature that only
trims compile time is removed in favor of always-compiled code. The scope
covers the defaults and `full` sets of shipped binaries, and the feature lists
the bindings and packaging builds pass. Each change the maintainer approves is
filed by kind for the first cut whose phase permits it to land (deferring wire
or combined API+wire changes found during an optional mid-cycle API cut to the
wire/cycle cut unless the maintainer converts that cut). A feature that matches
a reason the Plan's Kept list records (the poll-first `async` design, a test or
harness hook, an optional `serde`, or a layering split) also stays.

## Plan

Recurs once per API or wire cut (decided 2026-10-26; per breaking cut
2026-11-09). The [release cut](/quest/m3/release/cut.md) re-creates this quest
when the maintainer names the next API or wire cut, so the PR finishing this
run adds no successor. Record what this run learned in the cut's PR notes or a
follow-up quest. Only `/quest-delete` ends the recurrence.

Decided 2026-11-12 (maintainer, /quest-audit): a first pass on `main` as it
stood, then this delta pass, interim now and re-checked after m2. Like the [API shape
review](/quest/m3/release/api-review.md), it changes no code: it proposes
each change with a recommendation and files each approved change as a quest
(in m2 before the `0.22.0` cut; after `0.22.0`, filed by kind in m1 internal,
m2 additive public API, or m3 breaking API/wire per
[quest/README.md](/quest/README.md)) targeting the first cut whose phase
permits it to land (so during an optional mid-cycle API cut, a wire-changing or
combined API+wire change defers to the wire/cycle cut unless the maintainer
converts that cut). Reserve `Required` links on a cut for follow-ups in the
same or an earlier milestone (as [quest/README.md](/quest/README.md) requires);
for an on-demand `m1` API cut whose approved API breaks sit in `m3`, record a
`## Waiting` / readiness check on the active review or `/quest/m1/release/cut.md`
verifying those named `m3` follow-ups have landed before cutting, never an
`m1 -> m3` `Required` link.

What the first pass ([moq-dev/moq#8765](https://github.com/moq-dev/moq/pull/8765))
judged, so this pass reads only the difference:

- Method: list every `[features]` table (`git ls-files '*Cargo.toml'`), every
  internal dependency's `features =` and `default-features`, every
  `--features` in `.github/`, `nix/`, `.cargo/config.toml`, `bench/run.sh`,
  `rs/justfile`, the binding build hooks (`dart/`, `py/`, `pyproject.toml`,
  `cpp/`), and count `cfg(feature = ...)` sites per crate. Measure a
  feature's cost with `cargo tree -e normal --prefix none` with and without
  it, inside the shipped binary rather than the crate alone: most features
  that look heavy on their crate add one or two crates to moq-relay or moq-cli.
  Diff this pass's inventory against the first pass's to find what has been added.
- Filed: network stack (landed in
  [moq-dev/moq#8852](https://github.com/moq-dev/moq/pull/8852)), qlog (landed
  in [moq-dev/moq#8853](https://github.com/moq-dev/moq/pull/8853)), and the
  media and gateway trims
  ([moq-dev/moq#8851](https://github.com/moq-dev/moq/pull/8851)).
- Kept, with the reason a new feature has to match:
  - `async` in moq-net, hang, moq-json, moq-mux, moq-stats, moq-hls,
    moq-e2ee, and moq-auth: the poll-first design (decided 2026-11-05 in
    [moq-dev/moq#7607](https://github.com/moq-dev/moq/pull/7607)), checked
    by `just rs coroutines`.
  - Vendor or system: moq-video's `nvidia`, `vaapi`, `mediacodec`, `v4l2`,
    `openh264` (a vendored C++ build), `vpx` (system libvpx), `pipewire`
    (libpipewire), and `render` (wgpu); moq-audio's `capture`, `playback`,
    `pipewire`, and `pulseaudio` (libasound through cpal); `jemalloc` (a C
    build); moq-cli's `s3`, `gcs`, and `azure`.
  - Large HTTP stacks a library embedder owns: moq-auth's `client`
    (reqwest) and `serve` (axum), moq-hls's and moq-webrtc's `server` (axum).
  - moq-crypto's `endpoint`, `cpu`, and `provider`: they keep moq-net out
    of kuic's graph, a layering need rather than a trim. Corrected
    2026-11-16: `sign` left in
    [moq-dev/moq#8855](https://github.com/moq-dev/moq/pull/8855), and `e2ee`
    left with the crate move
    ([moq-dev/moq#8947](https://github.com/moq-dev/moq/pull/8947)).
  - `serde` in moq-crypto: an optional dependency, by
    ecosystem convention.
  - moq-video's `capture`: device I/O the bindings deliberately leave to the
    language wrappers, and its platform frameworks would bloat mobile builds.
  - moq-cli's `capture`, `play`, and `transcode`: [Ship capture and
    playback](/quest/m3/cli-packaging.md) owns them and the `full` set.
  - Test and harness hooks, off by default and never in a shipped build:
    `fuzz` (moq-net, moq-mux, kuic, kuic-sock, moq-uring),
    `sim` (kuic, moq-tokio), `test-support` (moq-relay, moq-rtsp),
    `testing` (moq-ffi), `test` (moq-shaper), `bench` (moq-json, moq-stats),
    `_manual` and `_probe` (moq-uring), and uniffi-bindgen's `cli`. Cross-crate
    tests and fuzz crates are separate packages, so a dev-dependency cannot
    replace them.
- Corrected premise: storage features belong in moq-cli, not moq-archive.
  moq-archive is generic over any `ObjectStore`; moq-cli's `open_store` is the
  code that integrates S3, GCS, and Azure.

What to check first in this pass:

- New `[features]` entries and new `default-features = false` consumers since
  the first pass, especially in crates m2's routes and cluster work touched
  (moq-net, moq-relay, moq-tokio).
- Whether [ALSA without a load-time
  link](/quest/m3/capture-alsa-link.md) landed: if libasound loads at run time,
  moq-audio's `capture` and `playback` no longer need a system library to
  build, and their premise needs re-judging.

Decided 2026-12-02 (maintainer, /quest-run): ✅ this review no longer waits on m2: it runs now as an interim delta pass over what has landed, so findings surface while the lite-07 proofs (cache-gap-soundness (finished in [moq-dev/moq#10446](https://github.com/moq-dev/moq/pull/10446)), range-accounting (settled in [moq-dev/moq#10447](https://github.com/moq-dev/moq/pull/10447))) still gate the freeze. Its PR stays draft with a `## Waiting` item on m2 and the cut's other code-changing Required quests finishing, then re-checks everything in scope that landed after this pass (the interim `main` SHA recorded in its PR), whichever milestone it is in, before the cut (rejected: waiting for all of m2 before starting; dropping the post-m2 re-check).

The interim review covers `main` through
[480f1cb712](https://github.com/moq-dev/moq/commit/480f1cb712b7dfef5811ae0f783a9b89fcca3433)
(first pass at [eb929f283b](https://github.com/moq-dev/moq/commit/eb929f283b5061855c1fd82f7a6f47b75c9c16b5),
then a delta). The [draft PR](https://github.com/moq-dev/moq/pull/10381) records
the findings and the remaining re-check. Both [approved](https://github.com/moq-dev/moq/pull/10381#issuecomment-7366278171)
changes landed: V4L2 in the Linux UniFFI and C artifacts
([moq-dev/moq#10434](https://github.com/moq-dev/moq/pull/10434)) and the private
`_relay` feature in moq-net and moq-tokio
([moq-dev/moq#10428](https://github.com/moq-dev/moq/pull/10428)). A third
interim delta through
[b0205e40a2](https://github.com/moq-dev/moq/commit/b0205e40a20cc13829bcb27f2934605775f4fd5c)
(2026-12-04) found no feature change: the kodecs bumps add no crate, and the
new `wgc` recipe uses existing features. The final delta through
[ee835bbcde](https://github.com/moq-dev/moq/commit/ee835bbcde) (2026-12-05,
including [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616))
found none either: moq-archive's new `fuzz` is a harness hook, moq-loc folded
into moq-mux with no feature, and moq-tokio dropped its `kongest/lab`
dev-dependency. What remains is re-checking the landings after ee835bbcde
through the release candidate, including what
[moq-dev/moq#10682](https://github.com/moq-dev/moq/pull/10682) lands as.

## Related

- [Cost audit](/quest/m3/audit-cost.md) - owns per-crate build cost and which
  dependencies exist
