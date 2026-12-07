# [S] Gate's check py builds on a hosted runner's read-only cache

## Goal

Nightly's `Gate` passes `check py` on `ubuntu-24.04-arm`: maturin's
`uniffi-bindgen` run finds every crate the prebuild in `py/justfile`'s `_develop`
compiled, so it never tries to rewrite an rmeta that mbx linked read-only.
Making the files writable before maturin runs (`chmod`) hides the rebuild and
is not a fix.

## Plan

Failed two scheduled nights in a row: Nightly
[47066307793](https://github.com/moq-dev/moq/actions/runs/47066307793)
(`a23ea8cc17`, noted then as "re-check if it repeats") and
[47365344448](https://github.com/moq-dev/moq/actions/runs/47365344448)
(`01c79c6a8a`), both inside `maturin develop`'s own
`cargo run --bin uniffi-bindgen --features cli generate ... --language python`:

```
error: output file .../target/ffi-testing/debug/deps/libgetrandom-08c78ef6168deb0a.rmeta is not writeable -- check its permissions
```

The prebuild (`cargo build --locked --bin uniffi-bindgen --features cli`, from
[moq-dev/moq#9424](https://github.com/moq-dev/moq/pull/9424)) passed both nights.
Maturin's run, which bypasses mbx, still rebuilt indexmap, winnow, rustix, and
getrandom, and rustc could not overwrite the read-only outputs mbx had stored
there. mbx 2.0.0's release notes describe this error for a plain `cargo` step
after an mbx one in the same target directory. The 12-02 Gate ran on the
self-hosted `moq-queue` runner, where maturin's run found everything fresh in
0.28 s. [moq-dev/moq#9760](https://github.com/moq-dev/moq/pull/9760)
(`9728f17d4e`) moved Gate to the hosted `ubuntu-24.04-arm` runner, which reads
the B2 cache read-only, and that exposed the gap.

Steps:

1. Find what differs between the prebuild's and maturin's `cargo` invocations on
   that runner, for example environment variables (`RUSTFLAGS`, `CARGO_*`,
   `MBX_*`), the profile, or a feature set that resolves differently. Use
   `CARGO_LOG=cargo::core::compiler::fingerprint=info` on both. The fix is to
   make the prebuild match maturin, so maturin finds every crate fresh. Reproduce on the
   runner through `platform.yml`-style dispatch on the branch, or locally with
   the same `MBX_REMOTE_MODE=read-only` setup, never by dispatching Nightly.
2. If maturin's run cannot be made to match, route it through mbx instead, for
   example with the `cargo` shim on `PATH` for maturin's subprocess, so mbx
   serves the four crates.
3. Bumping mbx to 2.x for `MBX_STORE_HARDLINK=0` is a third option, but it is a
   breaking upgrade that touches every job's cache, so ask before taking it.

Scheduled Interop's Python cells failed on the same rmeta error on 12-04 and 12-05
(`python client unavailable: wheel build failed`), so the fix must clear those too.

Dart runs its own `uniffi_bindgen_dart` rather than maturin, but shares the
`moq-ffi` build in `target/ffi-testing`; if the fix changes that shared build
or target directory, recheck `check dart`.

Public API: none. Wire: none.

## Related

- [mbx-doctor-throttled](/quest/m3/ci/mbx-doctor-throttled.md) - the other
  hosted-runner cache failure, B2 throttling at the probe
