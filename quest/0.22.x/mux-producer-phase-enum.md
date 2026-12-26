# [S] Hold moq-mux Producer group state in one phase enum

## Goal

`moq_mux::container::Producer` keeps its per-group state in one private lifecycle enum, so state left over from a closed or lost group, a buffer that outlives its group, and a producer both failed and open can't be represented.

Non-goals: any public API or wire change (`just api-diff --deny` passes); the breaking `0.23` `Rendition` split (dropped on 2026-12-25); a phase enum for `Consumer`.

## Plan

Decided 2026-12-25 (maintainer, on the closed spike [moq-dev/moq#13991](https://github.com/moq-dev/moq/pull/13991)):

- ✅ Keep piece 1a, the `Producer` phase enum, as its own additive quest.
- ❌ Dropped piece 1b, the `Consumer` phase enum: 41 fields became 26, but it cost about 94 more code lines, 26 fields still spanned phases, and `Reader` already covers the terminal states.
- ❌ Dropped piece 3, the breaking `0.23` `Rendition` split: `main` already refuses catalog edits on raw producers at compile time (`R: catalog::Published`), so share `reconfigure` through a private helper in `0.22.x` instead (rejected: keeping the breaking split).
- ❌ Dropped piece 4, `ExportSource::new(MediaSpec)`: it removed no bug class, needed `expect`s for impossible cases, and made callers longer.

Port the enum from the spike (`refs/pull/13991/head`, `rs/moq-mux/src/container/producer.rs`) without its `Rendition` split, which shares the commit:

- `enum Phase { Idle, Skipping, Open(Open), Failed }` replaces `failed`, `skipping`, and `group`. `Open` owns what lives only as long as its group: `buffer`, `keyframe`, `tainted`, `moved`, `ceiling`, `source_end`, `end`, `last_duration`, `previous_timestamp`, `presented`, and `reordered`. The spike went from 29 fields to 15.
- State that spans groups stays on `Producer`: `live_edge`, `newest`, `ended`, `start`, `floor`, `cadence`, and `history`.
- Flushing needs `&mut self` and `&mut Open` together, so take the open group out and put it back, and never let that overwrite `Failed` with `Idle`.
- Keep `Open` inline with `#[expect(clippy::large_enum_variant)]`: boxing allocates per group, one per audio frame.
- Share the duplicated video/audio `reconfigure` logic through a private helper while keeping the public `Producer<C, R>` API unchanged.

Verify:

- Existing `moq-mux` producer, import, and export tests pass unchanged. Add regressions for a group lost mid-write, a keyframe dropped with no group open, and writes after a failure.
- Throughput: the spike moved -0.2% to +1.1% over eight import and export benchmarks on aarch64 wall clock, and could not count allocations from the new per-group buffer. Measure both with `swole sim` against `main`, and reuse the buffer across groups if allocations rise per frame.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Related

- [One-step Consumer::subscribe](/quest/0.23/mux-consumer-subscribe.md) - the spike's kept `Consumer` piece
