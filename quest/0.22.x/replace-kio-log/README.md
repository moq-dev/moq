# Replace kio::log with faster safe group frame storage

## Goal

Benchmark and replace `kio::log` (`rs/kio/src/log.rs`, 3,060 lines of `unsafe` + `crossbeam-epoch` + Verus proof) inside `moq-net::model::group` with a faster, completely safe frame store (inline frame-0 for zero-allocation single-frame groups plus safe multi-frame storage), cutting group-open allocations and CPU without regressing 16-worker fanout contention, and deprecating `kio::log` for deletion in `0.23`.

Non-goals: changing wire protocols or `moq-net` public APIs; deleting the public `kio::log` module while `version.json` `phase = "additive"` (handled in [0.23](/quest/0.23/delete-kio-log.md)).

## Plan

Decided 2026-12-21 (maintainer, `/quest-plan` following [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202)):

- ✅ Spike and replace `kio::log` with inline frame-0 + safe storage (`VecDeque` / `RwLock` / immutable `Arc` chunks, chosen by 16-worker contention + group-open measurements), deprecating `kio::log` in `0.22.x` and deleting `rs/kio/src/log.rs` + `crossbeam-epoch` + `/quest/parked/crossbeam-pin-fence.md` in `0.23` (rejected: deleting `kio::log` blindly without measuring 16-worker fanout contention; keeping `kio::log` for multi-frame groups with only an inline 1-frame wrapper).
- Context: `rs/moq-net/src/model/group.rs` is the sole caller of `kio::log` in the entire workspace, yet LBR profiles on `main` (`a3de133bf2`, and confirmed with open PR [moq-dev/moq#12802](https://github.com/moq-dev/moq/pull/12802)) show `Group::Producer::create` (`kio::log::Writer`) and `kio::log::Writer::evict` (`crossbeam_epoch::Guard::flush`) as the top `malloc` callers on group-open.

## Related

- [Delete deprecated kio::log and crossbeam-epoch](/quest/0.23/delete-kio-log.md) - `0.23` removal of `rs/kio/src/log.rs` and `crossbeam-epoch`
- [Shrink large group-serving and cursor state-machine stack moves](/quest/0.22.x/shrink-group-moves.md) - complementary non-skip group-open overhead
- [Lock-free SPMC fanout ring and live-edge fast path](/quest/0.24/relay-fast-path/spmc-fanout.md) - references `kio::log` in its draft plan; update once `kio::log` is replaced
- [moq-dev/moq#11202](https://github.com/moq-dev/moq/issues/11202) - group-open CPU investigation
