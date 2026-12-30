# [S] Replace library is_lite() branches with Version capabilities and delete kio waiter byte budgets

## Goal

Replace all 3 `is_lite()` library calls listed in `sh/rs/version-branch.allow` (`rs/moq-relay/src/cluster/beside.rs:65`, `rs/moq-relay/src/websocket.rs:270`, and `rs/moq-tokio/src/websocket.rs:1048`) with explicit capability predicates on `moq_net::Version` (keeping `pub fn Version::is_lite(&self) -> bool` public and reducing `sh/rs/version-branch.allow` to 0 data rows), and delete both hardcoded byte budgets in `rs/kio/src/waiter/test.rs:41-52` (`WaiterList <= 56` and `Channel<()> <= 200 + mutexes + site`) so `sh/rs/size-of.allow` retains only the 3 permanent foreign C/kernel ABI rows.

Non-goals:
- Removing or deprecating `pub fn moq_net::Version::is_lite(&self)` (kept public in `0.24`).
- Deleting the `sh/rs/version-branch.allow` file itself (`sh/rs/scan.py` reads the file directly, so keeping it header-only with 0 data rows keeps the ratchet fail-closed).
- Touching the 3 permanent foreign ABI entries in `sh/rs/size-of.allow` (`rs/kuic-sock/src/udp/fuzz.rs`, `rs/moq-video/src/device/v4l2/jetson/nvbuf.rs`, `rs/moq-video/src/device/v4l2/jetson/sys.rs`).

## Plan

Decided 2026-12-30 (maintainer, [#15032](https://github.com/moq-dev/moq/issues/15032)):
- ✅ Keep `pub fn moq_net::Version::is_lite(&self)` public while adding capability predicates in `0.24` (rejected: removing `is_lite()` in `0.23`).
- ✅ Delete both hardcoded byte budgets in `rs/kio/src/waiter/test.rs:41-52` (`WaiterList <= 56` and `Channel<()> <= 200 + mutexes + site`) rather than keeping `kio` waiter `size_of` assertions in `sh/rs/size-of.allow` (rejected: keeping them as a permanent `size-of.allow` entry).

### 1. Burn `sh/rs/version-branch.allow` to 0 data rows (3 files / 3 hits -> 0)

Verify where `moq_net::Version` is defined on `main` after [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) (either `rs/moq-net/src/version.rs` or re-exported from `rs/moq-wire`):

1. **QMux Record-layer capability (`rs/moq-relay/src/websocket.rs:270` and `rs/moq-tokio/src/websocket.rs:1048`)**:
   - Add an exhaustive capability predicate on `moq_net::Version` (e.g. `pub fn needs_records(&self) -> bool`, paralleling `qmux::Version::uses_records()` and `Version::has_request_path()`): match every `Draft` variant explicitly (`Draft::Lite(_) => false`, `Draft::Ietf(_) => true`) with no wildcard catch-all, so any newly added protocol version must declare its truth-table entry at compile time.
   - Update `supported_subprotocols` in `rs/moq-relay/src/websocket.rs:267-286` and `rs/moq-tokio/src/websocket.rs:1042-1062` (plus the unit test at `rs/moq-tokio/src/websocket.rs:1587`) to query `version.needs_records()` (keeping `kixel_net::ALPN` requiring QMux records alongside it).
2. **Relay-to-relay handoff capability (`rs/moq-relay/src/cluster/beside.rs:63-68`)**:
   - Inspect what capability the predecessor/successor handoff link in `rs/moq-relay/src/cluster/beside.rs` requires on `main` (currently filtering `moq_net::Versions::default()` to `moq-lite` drafts so both relay generations negotiate bidirectional relay peering across rolling releases without offering IETF edge drafts).
   - Add the matching capability predicate on `moq_net::Version` (with an exhaustive `Draft` match covering the newest and previous `moq-lite` relay releases per `AGENTS.md`, and false for IETF drafts) and replace the manual `.iter().filter(|version| version.is_lite())` in `beside.rs:63-68` with `moq_net::Versions::default().supporting(...)`, handling an empty result cleanly.
3. **Sync & tests**:
   - Keep `pub fn Version::is_lite(&self) -> bool` intact and public.
   - Check whether `@moq/net` (`js/net`) mirrors `Version` capability predicates (`rs/moq-net/src/version/tests.rs:19`) and keep capability names mirrored if applicable.
   - Add truth-table unit tests in `moq-net`'s `version` tests covering every entry of `Version::ALL` (including opt-in drafts) for each new predicate.
   - Add/extend mixed-version and QMux/non-QMux WebSocket subprotocol tests in `rs/moq-relay/src/websocket.rs` and `rs/moq-tokio/src/websocket.rs` (verifying `qmux-00` is offered only for versions where `!needs_records()`, while `qmux-01`/`qmux-02` cover both and links always require records), plus handoff version-selection coverage in `rs/moq-relay/src/cluster/beside/test.rs`.
   - Run `python3 sh/rs/scan.py --write` and verify `sh/rs/version-branch.allow` has **0 data rows** (header comments kept intact).

### 2. Burn `sh/rs/size-of.allow` debt to 0 (4 files / 16 hits -> 3 files / 15 hits)

- Delete `the_list_stays_small` in `rs/kio/src/waiter/test.rs:34-53`, removing both hardcoded byte budgets (`WaiterList <= 56` at line 44 and the uncounted `Channel<()> <= 200 + mutexes + site` at line 52).
- Leave all behavioral waiter/channel tests in `rs/kio/src/waiter/test.rs` and `rs/kio/src/lib.rs` (`arc_heap_matches_layout`) untouched.
- Run `python3 sh/rs/scan.py --write` and confirm `sh/rs/size-of.allow` lists only the 3 foreign ABI files (`rs/kuic-sock/src/udp/fuzz.rs` 1, `rs/moq-video/src/device/v4l2/jetson/nvbuf.rs` 10, `rs/moq-video/src/device/v4l2/jetson/sys.rs` 4).

### Verification

- `python3 sh/rs/scan.py` and `python3 -m unittest sh/rs/scan.test.py`
- `just rs fast kio`, `just rs fast moq-net`, `just rs fast moq-tokio`, `just rs fast moq-relay`
- `just ci` (verifying additive compatibility via `just api-diff` when `version.json` is in `additive` phase)

Public API: additive capability predicate method(s) on `moq_net::Version` (`pub fn Version::is_lite()` stays public). Wire: none.

## Related

- [#15032](https://github.com/moq-dev/moq/issues/15032) - parent tracking issue (closed by the epic `README.md`)
- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - may relocate `Version` into `rs/moq-wire` re-exported by `rs/moq-net`
