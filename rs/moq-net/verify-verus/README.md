# Verus proofs of moq-net timestamp arithmetic

`../src/model/time.rs` and `../src/lite/group.rs` carry Verus proofs of the timestamp arithmetic, in Verus's attribute syntax like kio's log (see `rs/kio/verify/README.md`). Only this package, which builds moq-net's sources for `just rs verify`, depends on `vstd`. Nightly proves it; locally, `nix develop .#verus --command just rs verify` (Linux only).
