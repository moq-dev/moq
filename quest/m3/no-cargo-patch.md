# [S] No Cargo patches: kodecs-rtmp takes the caller's time

## Goal

Every build of this repository resolves the crates crates.io users get. The
root `Cargo.toml` loses `[patch.crates-io] kio`, and `just check` fails on any
`[patch` table in a tracked `Cargo.toml` and on `[patch]` or `paths` in
`.cargo/config.toml`. `kodecs-rtmp` reads no clock of its own: `moq-rtmp`
passes it kio's time, so simulated time still drives the timestamps its
sessions originate, with one `kio` in the lock. `rs/AGENTS.md` states the
cross-repository rule: a change spanning kodecs and this repository lands in
kodecs first, then this repository bumps to the published version.

Non-goals: changing `kodecs-rtmp`'s wire behaviour; any temporary `[patch]`
override during development.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10165](https://github.com/moq-dev/moq/issues/10165)): ✅ pass `now` into
`kodecs-rtmp` so it drops its `kio` dependency, remove the kio patch, and ban
tracked `[patch]` in `just check` (rejected: removing the patch without a
ban; workspace crates consuming published `kio` from crates.io, the issue's
first option; moving `rs/kio` back to its own repository so both consume it
published; keeping the patch). Why: a git or path consumer of this repository
never inherits `[patch]` and `cargo publish` ignores it, so the published
`moq-rtmp` resolves crates.io's `kio` and the one-clock guarantee is untested
as shipped; and once `rs/kio` moves to 0.8, the patch silently stops matching
`kodecs-rtmp`'s `kio = "0.7.0"` and the clock splits again.
[moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770) moved `kio` back
here because this repository is its only real consumer, and every other
kodecs crate is sans-io (`kodecs-srt` takes `now` as input), so
`kodecs-rtmp` should be too.

Decided 2026-12-01 (maintainer, /quest-import of
[#10163](https://github.com/moq-dev/moq/issues/10163)): ✅ the `rs/AGENTS.md`
rule from closed [moq-dev/moq#10128](https://github.com/moq-dev/moq/pull/10128)
lands here without its `[patch.crates-io]` half (rejected: a temporary
override while developing, which this ban forbids).

- The kodecs half (cross-repository, waited on below): `kodecs-rtmp`'s
  sessions take the caller's time where they stamp a message they originate.
  Today they read `kio::clock::Instant` in `sessions/client/mod.rs` and
  `sessions/server/mod.rs`, and its `clippy.toml` bans
  `std::time::Instant::now`.
- Bump `kodecs-rtmp` and pass kio's time at each session call in `moq-rtmp`.
  Delete the root `[patch.crates-io]` table and its comment; `cargo tree -i
  kio` then shows only `rs/kio`.
- `moq_rtmp::tests::sessions_stamp_kio_time` guarded the split clock, which
  can't happen once `kodecs-rtmp` holds no clock. Keep a test only for what
  `moq-rtmp`'s call sites decide (monotonic kio time, the 2^32 ms wrap, a
  wall step leaving stamps alone), or delete it if the new API leaves nothing
  to decide.
- The ban: a `module` in `sh/dispatch.sh`, like `opus_license`, selected by
  any `Cargo.toml` or `.cargo/config.toml` change, failing and naming the file
  on a `[patch` table in a tracked `Cargo.toml` (`git ls-files`) or on
  `[patch` or `paths` in `.cargo/config.toml`. The kio patch is the only one
  on `main` today. Show it fails on a scratch manifest that adds one.
- `rs/AGENTS.md`: the cross-repository rule from the Goal, and that the check
  bans tracked `[patch]`.
- Fix the stale root `[patch.crates-io]` mention in
  `rs/moq-video/DESIGN-native-codecs.md` (cros-libva).

Public API: none here (the `kodecs-rtmp` change is kodecs's). Wire: none.

## Waiting

- moq-dev/kodecs: `kodecs-rtmp` takes the caller's time and no longer
  depends on `kio`, published. Check that `cargo info kodecs-rtmp` shows a
  version past 0.1.0 whose dependencies omit `kio`.

## Closes

- [#10165](https://github.com/moq-dev/moq/issues/10165)

## Related

- [kodecs](https://github.com/moq-dev/moq/blob/326b407b560d8cbdfafae1b7416aadc0ddf24f41/quest/m2/kodecs/README.md) - the crate moves whose cross-repository rule this writes down
