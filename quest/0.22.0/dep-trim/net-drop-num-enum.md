# [S] Delete num_enum from moq-net and moq-mux

## Goal

`moq-net`, `moq-mux`, and `moq-net/verify-verus` drop `num_enum 0.7.6` and replace
its 7 small enum derives with plain `TryFrom`/`From` `match` arms (<40 lines total),
removing `num_enum`, `num_enum_derive`, `rustversion`, `proc-macro-crate`, host
`toml_edit`/`toml_parser`/`toml_datetime`/`winnow`, and the sole `syn 2.0.119` edge
from `moq-net` and `moq-mux`.

Non-goals: changing any wire enum values or public trait impls (`From`/`TryFrom`),
or removing the `proc-macro-crate` override in `nix/crates.nix:24-30` (still needed
by `zbus_macros`/`zvariant_derive` under `moq-video`'s `pipewire` feature).

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ delete `num_enum`
from root `Cargo.toml:190`, `rs/moq-net/Cargo.toml:74`, `rs/moq-mux/Cargo.toml:44`,
and `rs/moq-net/verify-verus/Cargo.toml:31` (rejected: keeping a proc-macro + TOML
parser + `syn 2` in `moq-net` for 7 small enums).

Implementation:

1. Replace the 7 derived enums with explicit `From<Enum> for u8/u64` and
   `TryFrom<u8/u64>` / `From<u64>` impls (both `lite` and `ietf` modules in
   `rs/moq-net/src/lib.rs` are crate-private, so none of these enums or their error
   types are part of `moq-net`'s public API):
   - `rs/moq-net/src/lite/announce.rs:827` (`AnnounceStatus`, 3 variants)
   - `rs/moq-net/src/lite/stream.rs:7,43` (`ControlType` 10 variants, `DataType` 3 variants)
   - `rs/moq-net/src/ietf/parameters.rs:14,36` (`ParameterVarInt`, `ParameterBytes` with `Unknown(u64)`)
   - `rs/moq-net/src/ietf/group.rs:43` (`GroupOrder`)
   - `rs/moq-mux/src/codec/h264/split.rs:336` (`Avc3NalType`)
2. Remove `num_enum` from root `Cargo.toml:190`, `rs/moq-net/Cargo.toml:74`,
   `rs/moq-mux/Cargo.toml:44`, and `rs/moq-net/verify-verus/Cargo.toml:31`.
   Regenerate `Cargo.lock`, `rs/moq-net/verify-verus/Cargo.lock`,
   `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`.
3. Keep the `proc-macro-crate` toolchain override in `nix/crates.nix:24-30`, since
   `zbus_macros` and `zvariant_derive` (via `ashpd` under `moq-video/pipewire`)
   still depend on `proc-macro-crate` in `Cargo.lock`.
4. Verify `cargo tree -p moq-net --no-default-features -e normal` and
   `cargo tree -p moq-mux -e normal` contain zero `num_enum*`, `proc-macro-crate`,
   `rustversion`, `toml_edit`, or `winnow` (and zero `syn 2` in `moq-net`). Run
   `cargo nextest run -p moq-net -p moq-mux`, `just api-diff`, and `just ci`.

Public API: none. Wire: none.
