# [L] Switch moq's bindings to rust2's exporter

## Goal

moq's bindings (Kotlin, Swift, Python, Go, C++, and C) come from
[rust2's exporter](https://github.com/kixel-ai/rust2/blob/main/ffi/README.md)
(`rust2-ffi`), which exports moq's crates' `pub` API as a C ABI with no
attributes. moq-ffi shrinks to the remainder that is genuinely new API.
`rs/uniffi-bindgen`, the per-generator pins, and the
UniFFI dependency are deleted, and the remaining `kixelated/uniffi-*` generator
forks are archived. The switch is a breaking release of every binding
(decided 2026-11-16): the hand-written parts of each wrapper keep their API
except where a decision below says so, and the generated names the wrappers
re-export may change. Nightly compiles each target once for every binding,
with no second moq-ffi build for the Python wheels.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10164](https://github.com/moq-dev/moq/issues/10164)): ✅ Nightly's duplicate moq-ffi compiles wait for this switch, which builds each target once for every binding (rejected: an interim fix now, assembling the Python wheels from the shared build's libraries, building its Linux legs at manylinux_2_28, and generating Dart's bindings from its x86_64 Linux library). The interim would be deleted when the exporter lands, and lowering the Linux glibc floor first reruns the [C and C++ four-host gates](/.github/ffi.md). Measured in Nightly [46499174170](https://github.com/moq-dev/moq/actions/runs/46499174170): `Release Py FFI` runs maturin on the shared build's four desktop targets with the same `openh264` feature, plus an sdist wheel, about 55 runner-minutes (16 on macOS); `Release Dart / Check package` and `Release FFI / Release Dart FFI / Check pub package` each compile a debug x86_64 Linux library for `just dart generate`, about 4 minutes each. Every release candidate pays the same through [moq's release checks](/quest/0.22.0/ci/release-checks.md).

Decided 2026-11-02 (maintainer, /quest-unblock): moq skips rust2's UniFFI fork and switches straight to the
exporter. rust2 decided on 2026-10-25, from
[kixel-ai/rust2#41](https://github.com/kixel-ai/rust2/pull/41), that the exporter
replaces the fork, [since deleted](https://github.com/kixel-ai/rust2/pull/690). Publishing `rust2-uniffi` to
crates.io would commit permanent names to code already slated for
retirement, and switching moq to it would be churn on the way to the
exporter. Until the switch, moq keeps building from its pinned
`kixelated/uniffi-*` forks, checked each release cycle by
[the vendor sync](/quest/0.24/vendor-sync/README.md).
Not chosen: publish the fork and switch to it first; decide later.

The bullets below carried over from the fork plan; each still applies to the
exporter's generators and needs re-checking against its design. The fork-era
choices (UniFFI as the base, a hard fork in rust2 published as the
`rust2-uniffi*` crates) no longer apply: the fork is not published, and
moq-ffi builds on the exporter's pinned revision with no `[patch]` and no git
dependency, so crates.io moq-ffi still builds: rust2-ffi is a build tool from
rust2's flake, and the crate it generates depends only on crates.io packages
and the facade.

The exporter is ready (checked 2026-11-22): rust2's exporter epic finished with
[kixel-ai/rust2#955](https://github.com/kixel-ai/rust2/pull/955), which added
the flake package moq pins, `github:kixel-ai/rust2/<rev>#ffi`, and
[kixel-ai/rust2#956](https://github.com/kixel-ai/rust2/pull/956), its last
child. rust2's README lists every generator moq ships. The package wraps
rust2-ffi with rust2's std sysroot, so moq's stable cargo runs it.

- **Kotlin object lifetime** ([kixelated/uniffi-rs#2](https://github.com/kixelated/uniffi-rs/pull/2),
  [GHSA-mrxp-mvfr-53r7](https://github.com/mozilla/uniffi-rs/security/advisories/GHSA-mrxp-mvfr-53r7)).
  Neither GC nor concurrent close may free a handle while Rust borrows or
  clones it. Recheck temporary, optional and nested arguments on the JVM
  and Android, including API 26–27. The [exporter runtime](https://github.com/kixel-ai/rust2/blob/a0b3712048c57116d5e166dd9cb4c34f1ea00d23/ffi/kt/runtime/rt.kt#L233-L284)
  holds encoded handles through the call and releases them in `finally`.
  Its `__Keep.fence` uses a monitor below API 28 for borrowed memory.
- **API diff across every language**: Kotlin package names, library symbol
  prefixes, and the hand-written wrapper surfaces keep their API except where
  the decisions below say so; generated names the wrappers re-export may change
  (see the 2026-11-16 decision below). Diff the regenerated bindings for every
  language against `main`'s, and run each wrapper's check plus
  `just test interop --all`.
- **Curated facade** (maintainer, 2026-11-29): the exporter exports every
  `pub` item of the crates it is pointed at, so pointing it at moq's crates
  wholesale would ship, and freeze as binding API, everything `pub` in
  `moq-net`, `moq-mux` and the rest. Export a curated facade instead: only
  what a wrapper uses or a binding user needs. That keeps the binding surface
  reviewable, and lets the linker drop the rest of each native library.
  Settled 2026-12-22 (maintainer): ✅ an unpublished crate that re-exports
  chosen items, built ahead of this switch by
  [ffi-facade](/quest/0.22.x/ffi-facade/README.md) (rejected: a path
  allow-list). Report the per-target library size before and after.
- **C names** (maintainer, 2026-10-24 and 2026-10-25): rust2's C generator
  names in GLib style
  ([kixel-ai/rust2#66](https://github.com/kixel-ai/rust2/pull/66)).
  Types are CamelCase with the namespace prefix (`MoqError`, `MoqStringList`,
  enum tags `<Enum>Tag`, async callbacks `<Function>Callback`), functions and
  enum constants keep their names, and any remaining clash fails generation
  with both items named. `c/moq` (its probe, `shutdown.c`, and docs) moves to
  the new type names. moq-ffi's record `MoqAudioEncoderFinished` returns to
  `MoqAudioEncoderFinish`, its name before
  [moq-dev/moq#6052](https://github.com/moq-dev/moq/pull/6052) worked around
  the old clash with `moq_audio_encoder_finish`; every wrapper's
  `EncoderFinish` alias follows.
- **Generated C async failure contract** (folded from the retired C async
  failure contract quest, decided 2026-10-28 and 2026-11-02;
  reference [kixel-ai/rust2#169](https://github.com/kixel-ai/rust2/pull/169)):
  every generated async call returns a task (never NULL), and its callback runs
  exactly once on the dispatcher (`moq_set_dispatcher`), carrying `bool cancelled`
  right after `user_data` (when set, `error` is NULL and `value` is empty; a
  Rust panic aborts). `c/moq/test/probe.c`'s callbacks take `cancelled` and
  release `user_data`.
- Decided 2026-12-14 (afk, /quest-afk): include the generated C binding crate
  in Nightly's `just rs tsan media` when the exporter replaces `rs/libmoq`.
  Exercise callback delivery and teardown across the generated boundary.
- **Route identity name**: the Identity rename
  ([moq-dev/moq#9720](https://github.com/moq-dev/moq/pull/9720)) renamed
  `Route::instance()` to `Route::identity()`, which also avoids the old C++
  private `uint64_t instance` clash that forced `MoqRoute.instanceId()`.
- Verify rust2's C backend accepts `Duration` (used by moq-ffi's audio configs).
- **Handle lifetime rules moq-ffi adds over Rust's.** The exported facade must keep both rather than expose Rust's drop rules directly: a broadcast stays announced while any publishing handle is alive ([ffi-route-ownership](/quest/0.23/ffi-route-ownership.md)), and in Go a call after or racing `Close` returns `ErrClosed` instead of panicking.
- **One pin**: rust2 becomes a flake input, its `ffi` package the exporter, and `flake.nix`, the release
  workflows, `rs/moq-ffi/build.sh`, and `sh/` read the generators from it.
  Delete `rs/uniffi-bindgen` and the "five places" comments in `flake.nix`.
  The `sh/{kt,swift,cpp}` packaging scripts stay, except the Swift FFI ones
  the release template below replaces.
- **Python and Swift FFI releases** (maintainer, 2026-11-17, from
  [kixel-ai/rust2#852](https://github.com/kixel-ai/rust2/pull/852), which added
  rust2's [release template](https://github.com/kixel-ai/rust2/blob/main/ffi/release/README.md)):
  moq-ffi's wheels and XCFramework come from rust2's shared `bindings.yml`
  builder, published by the `release.yml` that
  `package.py init --manifest-path rs/moq-ffi/Cargo.toml --swift-mirror moq-dev/moq-swift-ffi --maven-group dev.moq`
  writes at the rust2 commit moq pins, plus `features: openh264` (with Kotlin
  routed to `maven.moq.dev` rather than Maven Central as below, without hand
  edits that a `package.py init` re-init would overwrite). It publishes
  on the `moq-ffi-v*` tags moq already cuts. Register it as `moq-ffi`'s PyPI
  trusted publisher in place of `release-py-ffi.yml`, then delete
  `release-py-ffi.yml`, `release-swift-ffi.yml`,
  `sh/swift/{package,verify,publish}-ffi.sh`, and the maturin section of
  `pyproject.toml`. `release-swift-lib.yml`, `release-py.yml`, and
  `sh/swift/{package,verify,publish}.sh` keep packaging the hand-written
  wrappers, against the new FFI package.
  - ✅ Keep the Python 3.11 floor set by the
    [maintainer decision](https://github.com/moq-dev/moq/pull/11817#issuecomment-7714900395)
    (the stable ABI's first with the buffer protocol). Raise the floors to
    macOS 13 and Swift 6.2, with iOS 16 unchanged. moq-ffi
    ships no sdist, since a source build needs the nightly exporter
    (rejected: keep Python 3.10; keep macOS 12.3 by gating `Swift.Duration`
    APIs; a pre-exported sdist).
  - ✅ Delete the Swift FFI packaging scripts the template replaces (rejected:
    keep them), so one path packages the FFI.
  - ✅ Accept the exporter's names: the Python import stays `moq_ffi`, the
    Swift module becomes `MoqFfi` and the asset `MoqFfiFFI.xcframework.zip`
    (today both `MoqFFI`), listed in `MIGRATE.md` (rejected: keep `MoqFFI`,
    which needs a rename the exporter has no way to express).
  - ✅ A new `swift-mirror` environment holds moq-bot's App credentials,
    deployable only from `moq-ffi-v*` tags, so moq's `release.yml` stays
    exactly what `package.py init` writes and a rust2 pin bump is a re-init
    (rejected: hand-editing moq's copy to the existing `bot` environment;
    renaming the template's environment in rust2 to moq's name).
- **Shared API baseline (`api.json`)**: the first exporter release has no API
  history: rust2's builder loads `api.json` from the newest earlier `moq-ffi-v*`
  release, even across a breaking bump, and stops when it is missing, and no
  UniFFI-era release attached one. Before the first exporter release, attach to
  the latest UniFFI-era `moq-ffi-v*` release the `api.json` an export of that
  tag writes, so later releases keep the baseline check (found re-reviewing
  [moq-dev/moq#9456](https://github.com/moq-dev/moq/pull/9456)).
- **No Dart target** (decided 2026-12-10, `/quest-plan` feature audit): Dart
  bindings are deleted in [moq-dev/moq#11332](https://github.com/moq-dev/moq/pull/11332), so
  `rust2`'s exporter does not configure or publish a Dart package here.
- **Kotlin FFI release and Android debug symbols** (from
  [kixel-ai/rust2#1104](https://github.com/kixel-ai/rust2/pull/1104), folded
  here 2026-11-29): `rust2`'s `bindings.yml` strips DWARF from Android AARs
  (shrinking `moq-ffi`'s AAR from 152.7 MB to 45.9 MB) and emits an
  `android-symbols` output plus a `<name>-android-symbols` artifact
  (`<crate>-<version>-android-symbols.zip`, with matching GNU build IDs).
  `package.py init`'s `release.yml` template (generated with
  `--maven-group dev.moq`, which enables `bindings.yml`'s `maven` and
  `android-symbols` outputs) downloads that ZIP when
  `android-symbols == 'true'`, attests it (provenance and Kotlin SBOM), and
  uploads it to the GitHub Release, with Maven publishing waiting on
  `github-release` so the stripped AAR ships only once its symbols are public.
  - **Android API 26 floor:** `rust2`'s Kotlin/Android builder currently links
    and generates the AAR manifest for API 24, whereas `moq-ffi`'s enabled
    MediaCodec path (`rs/moq-video`) calls API 26 entry points such as
    `AMediaCodec_setParameters`, matching `minSdk = 26` in
    `kt/moq-ffi/build.gradle.kts` and `kt/moq/build.gradle.kts`. Preserve
    Android API 26 for both the native NDK link and the AAR manifest (carrying
    the API 26 floor into `rust2`'s Android builder).
  - Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ fold `kixel-ai/rust2#1104`
    here rather than adding a separate `release.yml` sync quest, since `moq`
    has no `release.yml` or `rust2` pin until this switch lands and
    `package.py init` at a post-`#1104` commit generates the `android-symbols`
    download, attestation, and upload lines directly (rejected: separate quest;
    Drop).
  - Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ keep publishing Kotlin
    (`dev.moq:moq-ffi` and `dev.moq:moq`) to self-hosted `maven.moq.dev`
    ([moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905); moves from
    Backblaze B2 to Cloudflare R2 in
    [retire-infra-nix](/quest/0.22.0/ci/retire-infra-nix.md)),
    waiting on `github-release` so `android-symbols.zip` is public before the
    stripped AAR publishes (rejected: returning to Maven Central via `rust2`'s
    template, which still exceeds Central's 78 MB monthly quota past one
    release a month even at 45.9 MB; deferring the choice).
  - **Routing Kotlin publication to `maven.moq.dev`:** pass
    `--maven-group dev.moq` to `package.py init` so `bindings.yml` builds
    `<crate>-maven` and `<crate>-android-symbols`. Do not hand-edit the
    generated `release.yml` to swap out Central (a later `rust2` pin bump
    re-running `package.py init` would restore the Central job and drop
    `maven.moq.dev`):
    instead, add an R2/custom Maven publish mode to `rust2`'s `package.py init`
    template (or make reapplying the `maven.moq.dev` signing and R2 upload jobs
    an automated part of regeneration) so every `package.py init` run keeps
    Central off and preserves the self-hosted R2 `maven.moq.dev` publisher.
    Because `rust2`'s `<crate>-maven` artifact carries checksums
    without detached `.asc` PGP signatures and `infra/maven/upload.py` rejects
    unsigned files (and refuses mismatched signatures on retry), sign and stage
    `<crate>-maven` once into a signed staging artifact before the R2 upload
    job, and have the upload job wait on `github-release` so retries reuse the
    same signed files and the stripped AAR publishes only once
    `android-symbols.zip` is live.
- Zero-default durations (Decided 2026-11-03 (maintainer, follow-up planning after the 2026-11-03 /quest-afk and /quest-complete runs), from
  [moq-dev/moq#7697](https://github.com/moq-dev/moq/pull/7697)): the
  exporter gives generated duration fields a zero default, so a bare C++
  `moq::Subscription{}` or generated C `moq_subscription_default()` means a
  max delay of 0, as every hand-written binding's does. Until then those
  two leave both bounds unset, and their docs say to start from
  `subscription_defaults()` (accepted docs-only on #7697). It lands in
  this quest.
- Negative durations (2026-10-25, maintainer): the Go
  generator stops panicking on a negative `time.Duration` (the Go wrapper
  guards it today; delete the guard in the PR that pins a generator with the
  fix, with a test passing a negative duration through the Go binding).
- Python running-loop preference (2026-10-31, from
  [moq-dev/moq#7461](https://github.com/moq-dev/moq/pull/7461)):
  [kixelated/uniffi-rs#1](https://github.com/kixelated/uniffi-rs/pull/1)
  carries Python's running-loop preference (`f903c36c`).
  [kixel-ai/rust2#364](https://github.com/kixel-ai/rust2/pull/364) mirrors it
  into the maintenance fork. The exporter's Python generator must retain this
  behavior too, rechecking against its design before the switch.
- Python after `fork` (2026-12-21, from
  [moq-dev/moq#12940](https://github.com/moq-dev/moq/issues/12940)): in a child
  forked after the runtime started, every new call raises `RuntimeError`,
  releasing an inherited handle does nothing, and the exit hook is skipped, so
  the child exits. A call already awaiting at the fork is not covered. A child
  forked earlier works normally. `moq_ffi/__init__.py` does this by replacing
  the generated `_UniffiLib`, asking `moq_ffi_started`; the exporter's Python package must keep the behavior, and
  `py/moq-ffi/tests/test_fork.py` must pass unchanged but for generated names.
- Update the quests that name a `kixelated/uniffi-*` fork
  ([Generated C bindings](/quest/0.23/c/README.md)) to point at rust2, then
  archive the three forks.
- Cancelled Go results (2026-10-31, from
  [moq-dev/moq#7397](https://github.com/moq-dev/moq/pull/7397)):
  uniffi-bindgen-go `v0.10.0-kixelated.2` destroys a result whose context was
  cancelled as the call completed, and completes a future cancelled while
  pending as `context.Canceled`; the exporter's Go bindings must do both. The
  Go generator's fix that destroys a cancelled async call's result lives on
  `kixelated/uniffi-bindgen-go`'s `cancelled-result` branch and tag
  `v0.10.0-kixelated.2+v0.32.0`, not on the fork's `main`, like the earlier
  fork tags. The exporter's Go generator must destroy that result too: port
  the fork's `destroy` fixture tests to it before archiving the fork. It
  should also destroy the error value of a cancelled call that completed
  with an error, which the fork still leaks (moq-ffi's errors hold no
  handles today).

Deferred 2026-11-15 (maintainer, /quest-complete): the `Waiting` decision on
the generated binding renames stays open, kept out of that run's m0 to m2
scope, since the binding API changes anyway in the rust2 migration expected
around 2026-12-15.

Decided 2026-11-16 (maintainer, /quest-plan of the pre-cut audit), settling
that `Waiting` item: ✅ accept two breaks. 0.22 ships the bindings on
UniFFI, and the switch is a second breaking binding release (rejected:
announcing the binding packages as a preview that freezes at the switch;
holding the binding packages off the shared minor until the switch; counting
only the hand-written wrappers as public API, the old option B).

Option B's premise does not hold, which is why it was not offered again: the
generated layer is public API in most languages, counted 2026-11-16.

- Kotlin: 187 `typealias` lines under `kt/moq/src/jvmAndAndroidMain` onto
  `uniffi.moq.*` classes, handles included (104 in `Aliases.kt`), and a test
  requires one for every generated record and handle
  (`SmokeTest.kt:224`).
- Swift wraps handles but has 102 `typealias` lines under
  `swift/Sources/Moq` (46 in `Aliases.swift`), among them `MoqError`,
  `ProtocolKind`, `AnnounceEvent`, and `ConnectionPhase`.
- C++ and the generated C are generated entirely.

So "wrapper APIs do not change" in the bullets above, carried over from the
abandoned fork plan, is a property to measure, not assume: the switch's PR diffs each
language's public API (`sh/api-diff`) and its Impact section lists every
rename for the packages' `MIGRATE.md`. `sh/api-diff/ffi.sh` itself needs
migrating in the switch PR: it extracts `libmoq_ffi.so` from the latest
release and runs `uniffi-bindgen-cpp` on both sides, and the switch deletes
moq-ffi's UniFFI metadata.
The switch diffs once against the last UniFFI binding surfaces, and later
releases diff the exporter's API records (found re-reviewing
[moq-dev/moq#9456](https://github.com/moq-dev/moq/pull/9456)). Reshapes that outlive the generator
land before the cut instead: the open-set rule in `rs/moq-ffi/AGENTS.md`
(selector objects, `Unknown` variants, and a null `max_age` for no limit) and
the group rename; the switch keeps those shapes. The audit's other binding findings were not picked: the `Moq`
facade Kotlin starts from stays, and `MoqError`'s variants stay as
they are.

Public API: breaking in every binding. moq-ffi's dependency names change,
generated C type names become CamelCase, every generated C async callback gains
`bool cancelled`, the generated record
`MoqAudioEncoderFinished` becomes `MoqAudioEncoderFinish` in every language,
the FFI Swift module
becomes `MoqFfi`, moq-ffi's floors rise to macOS 13 and Swift
6.2 with no sdist, and any other generated name the wrappers
re-export may change, each listed in the PR.
Wire: none.

## Required

- [The bindings' shipping API as an unpublished facade crate](/quest/0.22.x/ffi-facade/README.md) - the crate this switch exports and ships
