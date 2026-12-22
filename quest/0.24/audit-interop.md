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
  on other implementations' repos. Asking upstream for anything else needs the
  maintainer.

Update our runner clients first when they trail the published packages, and
audit against those builds.

Both reports run published packages, so verify a fix from `main`: for our
clients through a third-party relay, `CLI_BIN=<absolute path to moq> just relays
--only <key> --publishers rust --subscribers rust` from `test/smoke`; for a
third-party client through our relay, its published runner image
(`RELAY_URL`, `TLS_DISABLE_VERIFY=1`, `TESTCASE`) against a `moq-relay` built
from `main`; for the runner's own cases, its `moq-dev-rs` or `moq-dev-js`
client built against the checkout. Give each client its own relay and network:
the runner's clients all publish under `moq-test/interop`, so sharing one
relay fails cases that pass alone. podman-compose loses the client's exit code
and reports a pass with an empty log, so run the images directly. Read each
cell's log before classifying, and group cells only when their logs share a
cause. A runner merge under `builds/` rebuilds its images automatically; check
the GHCR tag before trusting the next nightly.

Previous runs: [moq-dev/moq#6538](https://github.com/moq-dev/moq/pull/6538),
[moq-dev/moq#7050](https://github.com/moq-dev/moq/pull/7050),
[moq-dev/moq#7104](https://github.com/moq-dev/moq/pull/7104), and
[moq-dev/moq#12883](https://github.com/moq-dev/moq/pull/12883), whose body
classifies every red cell of the 2026-12-21 runner nightly and the
2026-12-22T02:46Z relays page.

### Check first

- Ours, waiting on a merge: `cdn.moq.dev` WebTransport to `js-bun` (the
  required cell) turns green once `@moq/web-transport` 0.2.0 is on npm
  ([moq-dev/web-transport#700](https://github.com/moq-dev/web-transport/pull/700));
  0.1.4 to 0.1.6 fail to dial it by hostname. moq-dev-js against moq-wasm,
  imquic `announce-subscribe`, and xquic, plus moqtopus and moq-mbt against
  our relay over `moqt://`, turn green once
  [englishm/moq-interop-runner#231](https://github.com/englishm/moq-interop-runner/pull/231)
  merges. Their `https://` rows stay red: both clients speak only raw QUIC.
- Reported upstream, open as of 2026-12-21:
  - Late subscribers miss held content:
    [moqtail/moqtail#515](https://github.com/moqtail/moqtail/issues/515)
    (`js-web` publisher),
    [Quicr/libquicr#1112](https://github.com/Quicr/libquicr/issues/1112)
    (`js-web -> rust`), and
    [cloudflare/moq-rs#281](https://github.com/cloudflare/moq-rs/issues/281).
  - Clients rejecting the `END_OF_TRACK` our relay sends one group past the
    last, which draft-22 section 11.1.1 allows:
    [cloudflare/moq-rs#282](https://github.com/cloudflare/moq-rs/issues/282),
    [endel/quic-zig#51](https://github.com/endel/quic-zig/issues/51),
    [alibaba/xquic#1405](https://github.com/alibaba/xquic/issues/1405), and
    [OJII3/moq-mbt#193](https://github.com/OJII3/moq-mbt/issues/193).
  - quiche-moq ends a finished track with `GOING_AWAY`, so moq-dev-js
    `data-subgroup-basic` fails and moq-dev-rs passes only by timing:
    [google/quiche#162](https://github.com/google/quiche/issues/162).
- Ascending range FETCH is served from `main` but not by the published 0.22
  relay ([moq-dev/moq#12725](https://github.com/moq-dev/moq/pull/12725)).
- Unattributed: `moq-rs-draft-18` WebTransport `js-web -> js-bun` timed out
  once and passed 21 retries.
- Unsupported or down, not worth rechecking unless something changes:
  anything past the frozen moq-transport scope `doc/concept/standard.md`
  states, including PUBLISH and SUBSCRIBE_TRACKS cases, descending FETCH
  ranges, fills counting groups back, several publishers on one path, and a
  SUBSCRIBE that asks us to wait for a publisher; `fetch-error-recovery`, which
  wants `INVALID_RANGE` where we answer `DOES_NOT_EXIST`; quic-zig
  `data-forward-zero`, whose publisher expects a paused subscription to keep
  reading (other `FORWARD=0` and ascending range FETCH failures are ours to
  investigate); relays without namespace discovery;
  peers speaking only moq-transport drafts 14 to 17 or draft 23
  (`moqt-nr-draft-23`); raw-QUIC-only relays from JS; `oracle-relay` (answers
  the catalog SUBSCRIBE with `NOT_SUPPORTED`); moq-wasm's public relay (needs
  an app token); and `quiche-moq` and `red5-moq-relay` on the relays page (no
  answer).
- Runner entries that aren't ours, so a PR needs the maintainer: moqlivemock
  serves WebTransport only at `/moq`, which its registry URL omits (moq-dev-js
  passes there), and moq-net-media-ts counts TSDuck's new-version notice as a
  continuity error.

## Role

- advice

## Scheduled

- 2026-12-28 - one week after the previous run

## Required

- [Cycle cut](/quest/0.24/cycle-cut.md) - next cycle

## Related

- [Runner teardown](/quest/parked/interop-runner-approval.md) - the runner's moq.dev clients move to the withdrawing `close()` once it ships
