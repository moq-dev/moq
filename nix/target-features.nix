# Each Rust target's baseline target features, as `rustc --print cfg --target
# <target>` lists them for the pinned toolchain. crate2nix resolves `cfg(target_feature)`
# dependencies from these and buildRustCrate hands them to build scripts as
# cargo's CARGO_CFG_TARGET_FEATURE; without them rind picks its slow portable
# backend. The `rust-target-features` flake check fails when this drifts from rustc.
{
  "x86_64-unknown-linux-gnu" = [
    "fxsr"
    "sse"
    "sse2"
  ];
  "x86_64-unknown-linux-musl" = [
    "crt-static"
    "fxsr"
    "sse"
    "sse2"
  ];
  "aarch64-unknown-linux-gnu" = [ "neon" ];
  "aarch64-unknown-linux-musl" = [
    "crt-static"
    "neon"
  ];
  "x86_64-apple-darwin" = [
    "cmpxchg16b"
    "fxsr"
    "sse"
    "sse2"
    "sse3"
    "sse4.1"
    "ssse3"
  ];
  "aarch64-apple-darwin" = [
    "aes"
    "crc"
    "dit"
    "dotprod"
    "dpb"
    "dpb2"
    "fcma"
    "fhm"
    "flagm"
    "fp16"
    "frintts"
    "jsconv"
    "lor"
    "lse"
    "neon"
    "paca"
    "pacg"
    "pan"
    "pmuv3"
    "ras"
    "rcpc"
    "rcpc2"
    "rdm"
    "sb"
    "sha2"
    "sha3"
    "ssbs"
    "vh"
  ];
}
