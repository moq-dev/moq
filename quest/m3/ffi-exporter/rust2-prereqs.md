# [M] Land and verify upstream rust2 exporter prerequisites for moq-ffi

## Goal

Every upstream `kixel-ai/rust2` prerequisite needed by `moq-ffi` is settled, landed, and verified at a pinned `rust2` revision before switching `moq`'s bindings, so the in-repo switch PR has zero unresolved upstream design choices or missing generator fixes.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split upstream `kixel-ai/rust2` prerequisites out of the monolithic `ffi-exporter` switch into this first child quest.

Verify and settle in `kixel-ai/rust2` (filing or tracking upstream PRs/issues there, never writing quests in `rust2` from here):
1. **Curated facade mechanism (decided 2026-11-29):** settle with `rust2-ffi` whether `moq` exports a curated binding surface via a path allow-list or a thin re-export facade crate so the linker drops unused `moq-net`/`moq-mux` symbols.
2. **Android API 26 floor:** carry `minSdk = 26` (MediaCodec `AMediaCodec_setParameters`, matching `kt/moq-ffi/build.gradle.kts` and `dart/moq_ffi/hook/build.dart`) into `rust2`'s Kotlin/Android and Dart builders and hook (currently API 24).
3. **iOS 16.0 floor:** carry `IPHONEOS_DEPLOYMENT_TARGET = 16.0` (avoiding `___chkstk_darwin` link errors) into `rust2`'s Dart pub builder and hook (keep macOS 10.15 and Dart SDK 3.10).
4. **B2 / custom Maven publish mode in `package.py init`:** add a custom/B2 Maven publish mode (keeping Maven Central off on `package.py init` re-runs) plus single-pass `.asc` PGP signing/staging before B2 upload waiting on `github-release` (so stripped AARs ship only once `android-symbols.zip` is public, per [kixel-ai/rust2#1104](https://github.com/kixel-ai/rust2/pull/1104) and [moq-dev/moq#9905](https://github.com/moq-dev/moq/pull/9905)).
5. **Generator contract parity checks:** verify `rust2-ffi` supports:
   - C backend `Duration` fields and zero-default durations (`moq::Subscription{}` / `moq_subscription_default()` mean max delay 0, per [moq-dev/moq#7697](https://github.com/moq-dev/moq/pull/7697));
   - C async failure contract (non-NULL task, callback runs once on dispatcher with `bool cancelled` right after `user_data`, per [kixel-ai/rust2#169](https://github.com/kixel-ai/rust2/pull/169));
   - Dart negative durations, nested input-scratch cleanup, and disposal status reservation (matching `kixelated/uniffi-dart#7` / `kixel-ai/rust2#364`);
   - Go negative `time.Duration` handling (no panic) and destroying both result and error values of cancelled async calls (porting `kixelated/uniffi-bindgen-go`'s `destroy` fixture tests);
   - Python running-loop preference (matching `kixelated/uniffi-rs#1` / `kixel-ai/rust2#364`).

Record the verified `github:kixel-ai/rust2/<rev>#ffi` revision and settled curated-facade choice in [switch-bindings](/quest/m3/ffi-exporter/switch-bindings.md) when closing this quest.

Public API: none in `moq-dev/moq`. Wire: none.
