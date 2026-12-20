# [M] Interop audit

## Goal

Our moq.dev entries in [englishm/moq-interop-runner](https://github.com/englishm/moq-interop-runner)
match what we ship: the client builds on the latest published moq-tokio and
`@moq/net`, the declared draft versions, and the relay endpoints. Every red
cell with a moq.dev side on <https://git.moq.dev/relays/> and on the
runner's report is classified from its logs and either fixed (ours),
reported upstream (theirs), noted as down, or noted as unsupported (a
feature outside the moq-net API).

## Plan

Recurs per [Recurring audits](/quest/README.md), keeping each run's results in
its own PR body and Check first rewritten for the next run. Fixes land in that
PR; only maintainer decisions (public API, scope) and changes too large to
review alongside become follow-ups.

Decided with the maintainer on 2026-10-21:

- Scope: the relays page (our published Rust, browser, and Bun clients
  through every registered public relay), plus every runner cell with a
  moq.dev side: our clients, our docker relay, or `cdn.moq.dev`, including
  third-party clients against our relay. Smoke's runner job fails only on our
  clients against our relay, so this audit catches every other red cell.
- Sync new registry entries: check that new clients and docker-only relays
  show up in the runner's [report](https://git.moq.dev/interop-runner/), and
  give new relays their per-relay config (`publish_path`, `WEBSOCKET_KEYS` in
  `test/smoke/relays.sh`).
- Standing approval to open PRs on englishm/moq-interop-runner that touch only
  the `moq-dev-*` builds and registry entries, and to file reproducer issues
  on other implementations' repos. Asking upstream for anything else, such as
  restoring the commented-out image rebuild schedule, needs the maintainer.

Both reports run published packages, so verify a fix from `main`: for our
clients through a third-party relay, `CLI_BIN=<absolute path to moq> just relays
--only <key> --publishers rust --subscribers rust` from `test/smoke`; for a
third-party client through our relay, its published runner image
(`RELAY_URL`, `TLS_DISABLE_VERIFY=1`, `TESTCASE`) on the host network against
a `moq-relay` built from `main`; for the runner's own cases, its `moq-dev-rs`
or `moq-dev-js` client built against the checkout, which needs small ports to
`main`'s API. Read each cell's log before classifying, and
group cells only when their logs share a cause. A merged runner bump reaches
the nightly only after someone dispatches an image rebuild; check its GHCR
tag.

Previous runs: [moq-dev/moq#6538](https://github.com/moq-dev/moq/pull/6538),
[moq-dev/moq#7050](https://github.com/moq-dev/moq/pull/7050), and
[moq-dev/moq#7104](https://github.com/moq-dev/moq/pull/7104).

### Check first

Live reports checked 2026-12-20T22:31Z (`relays/results.json`, [run 50687828000](https://github.com/moq-dev/moq/actions/runs/50687828000)) and 2026-12-20T22:36Z (runner nightly, target draft-18). The runner freshness check found `moq-tokio = 0.19.28` and `@moq/net = 0.4.7`, while the current registries expose `moq-tokio = 0.22.4` and `@moq/net = 0.22.2`. The published GHCR tags therefore do not satisfy this quest's latest-package requirement.

- Relays page: all moq-dev relay endpoints are green except `https://cdn.moq.dev/anon`, where Rust → Bun and JS-Web → Bun fail during the WebTransport handshake. Raw QUIC and WebSocket remain green. Raw QUIC and WebSocket passing does not explain a Bun WebTransport failure. The cell remains unresolved until reproduced with current packages and classified as ours, upstream, or down.
- Runner cells with a moq.dev side are green for the moq-dev clients against `moq-dev-rs`, and for `moq-go`, `moq-net-media-ts`, `moq-playa`, `moq-wasm`, `moqx`, and `moxygen` against our relay. The remaining failures classify as follows.
  - `moq-dev-js → moq-wasm` raw QUIC fails at H3 CONNECT while WebTransport passes. The moq-wasm remote relay is marked inactive and needs an auth token. Unsupported/inactive.
  - `moq-dev-js → moqlivemock` fails in `subscribe-error`, with no moq.dev-side error in the log. Upstream report needed.
  - `moq-dev-js → xquic-relay` raw QUIC fails in `subscribe-error` while WebTransport passes. Upstream xquic report needed.
  - `moq-dev-js → imquic` has 7/8 passing cases. The lone failure is `announce-subscribe` with a timeout. The relay log reports unsupported parameters and no moq.dev-side failure. Upstream report needed.
  - `moqtopus → moq-dev-rs` and `moq-mbt → moq-dev-rs` reject the runner's WebTransport relay URL because those clients require `moqt://` raw QUIC. Unsupported transport coverage.
  - `moq-rs-draft-18`, `aiomoqt`, `quic-zig`, and `xquic-client` against `moq-dev-rs` have partial matrices with failures in cases outside the frozen moq-net scope. Their logs contain no moq.dev-side failure.
- Other relay failures are outside this audit's actionable scope. `oracle-relay` returns SUBSCRIBE `not_supported` for `catalog.json`, `moqtail` drops headless groups for JS-Web, `moqt-nokiaresearch` returns HTTP 500 or QUIC protocol errors, `red5-moq-relay` is down/refusing connections, `quiche-moq` is down or times out, and `moq-wasm` is unauthorized. Keep these classified as upstream, down, or unsupported without changing moq.dev.
- No registry entry or `test/smoke/relays.sh` configuration changed. The live registry already includes `oracle-relay` and `red5-moq-relay`; `WEBSOCKET_KEYS` correctly contains only `moq-dev-rs` and `stitcher-moq`.

The current run is incomplete. The required latest-package rebuild and three external reports are blocked by the explicit AFK instruction not to post outside `moq-dev`, `kixel-ai`, or `kixelated`. The CDN Bun handshake remains unclassified. Keep this PR draft until those gates clear.

## Waiting

- moq-dev/moq: the runner client bump must publish `moq-tokio 0.22.4` and `@moq/net 0.22.2`, rebuild both GHCR images, and rerun the report before this audit can classify current-package cells.
- Maintainer (action): external reports for `moqlivemock`, `xquic-relay`, and `imquic` remain ready to post once the task permits posts outside the approved organizations.

## Required

- [Runner client bump](/quest/0.22.0/release/runner-client-bump.md) - update the published runner clients and verify the rebuilt GHCR tags.

## Unsupported or down

Anything past the frozen moq-transport scope in `doc/concept/standard.md`, including PUBLISH and SUBSCRIBE_TRACKS cases, multi-group FETCH requests to our publishers, relays without namespace discovery, peers speaking only drafts 14 to 17, raw-QUIC-only relays from JS, quiche-moq, and xquic's docker relay remains unsupported or down unless its status changes.

## Related

- [Runner teardown](/quest/parked/interop-runner-approval.md) - the runner's moq.dev clients move to the withdrawing `close()` once it ships
- [Cloudflare moq-rs #281](https://github.com/cloudflare/moq-rs/issues/281) and [#282](https://github.com/cloudflare/moq-rs/issues/282) remain open upstream reports from earlier runs.
