# [S] Generated C bindings

## Goal

C programs use moq through a C API generated from moq-ffi, shipped as the
`moq-c` package with CMake target `moq::c`, so C replaces the hand-written ABI
and tracks every moq-ffi change the way Go, Swift, Kotlin, Python, and
C++ already do. The C++ package (`cpp/moq`) is out of scope; it already sits
on moq-ffi through the generated C++.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782)): ✅ retire `quest/0.23/ffi-exporter.md`, rebase immediately useful UniFFI-compatible FFI quests onto UniFFI, and gate this generated C bindings epic and exporter-dependent C/coverage quests behind `kixel-ai/rattle2` `snek ffi` v2 (`quest/m18/README.md`) (rejected: blocking every dependent FFI quest on `snek ffi` v2; keeping `rust2`'s `ffi-exporter`). Until `snek ffi` v2 replaces UniFFI, `rs/libmoq` remains the shipping C API (bug fixes only).

Historical design decisions carried forward (superseding the earlier `rust2`'s exporter target):

- The hand-written crate ships at 0.22 as `libmoq` with the binding features moq-ffi gained in m1 and m2 ([moq-dev/moq#8060](https://github.com/moq-dev/moq/pull/8060)). Features `libmoq` never had, such as single-group fetch and group-level consumption, wait for this generated C line once `snek ffi` v2 ships GLib-style C generation.
- Async calls take a completion callback and user data and return a task;
  freeing the task cancels the call. Callbacks run on moq's dispatcher thread
  by default, or on the host's own loop through `moq_set_dispatcher` and
  `moq_work_run`, the C form of `moq::set_executor`. Streams are repeated calls.
- Errors and records mirror the C++ package: calls return `MoqError *`
  (NULL on success) with `moq_error_message()`, results come through
  out-params, and records are owned structs with `moq_<type>_free`. Names
  follow GLib: CamelCase types and snake_case functions.
- The header is C11: errors and data enums are a `tag` plus an anonymous union
  (`err->protocol`). Infallible calls return their value directly, optional
  scalars are `{has_value, value}`, each async function has its own callback
  typedef, and unnamed variant fields are `v1`, as in C++.
- The generated package is the first published `moq-c`, with the `moq::c`
  target, at the shared minor of the cut that ships it (RELEASE.md's
  [Versions](/RELEASE.md#versions),
  [moq-dev/moq#7610](https://github.com/moq-dev/moq/pull/7610)). Amended
  2026-11-16 (maintainer, /quest-plan of the pre-cut audit): the
  hand-written API ships at 0.22 as `libmoq`, not `moq-c`, so the generated package takes
  over no published name and C users rename once, when the API changes.
- Docs change inline: the consumer quest rewrites `doc/lib/c`, and its Impact
  bullet carries the move for the package's `MIGRATE.md`.

The `moq-c` package (`c/moq`, `just c check`) builds the generated header and
its probe in CI, so drift fails loud. moq-ffi's record
`MoqAudioEncoderFinished` was renamed from `MoqAudioEncoderFinish` so moq's
current UniFFI generator emits the header; the `snek ffi` v2 switch reverts
that rename. No `c-v*` tag ships before the generated C cut.

The line owns the pre-publication check: every `doc/lib/c` sample and the C
interop client build and run against the built release archive.
[Published archive proof](/quest/parked/c-publish.md) repeats it after
publication; [old-crate retirement](/quest/parked/c-retire.md) follows.

## Required

- [Migrate moq-ffi off UniFFI to rattle2 snek ffi v2](/quest/parked/snek-ffi-v2.md) - ships the GLib-style C ABI and `bool cancelled` async callbacks that replace UniFFI's generator
