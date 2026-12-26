# IETF relay conformance

Run `nix develop --command just test ietf-conformance` on Linux. The harness
builds the Moxygen revision and matching Meta dependencies pinned in
[`nix/moxygen-sources.nix`](../../nix/moxygen-sources.nix), then runs its
`conformance_test.sh` through this checkout's relay. This is separate from the
published-package smoke matrix.

Sections 1-7 and 9 run on draft 18, the one draft both support, through one relay
and through a two-relay cluster joined by native lite-07. Each cell
runs 24 upstream SUBSCRIBE cases and 6 FETCH cases. A direct-origin control runs the
same cases once, separating suite or pin failures from relay behavior.
Section 8 uses PUBLISH and section 10 joins reaching before the joined group; the
relay supports neither. Cases using forwarding modes 1 or 2 send
nonzero subgroups and are explicitly excluded. Mode 3 is also excluded: its five
cases require multi-object datagram groups, opaque object properties, or a terminal
stream cursor shared with datagrams. The relay's datagram model has one object-ID-zero
payload per group, an optional timestamp, and a separate lifetime from its stream half.
The 24 mode-0 cases retain all stream payload, property, and terminal checks.
First-party datagram delivery is covered by the interop matrix.

The FETCH cases are section 9's ranges ending below the track's last group: one group,
then two with either already cached, on a track without end of group markers and on one
with them. The other 7 mode-0 FETCH cases end with the last group and are excluded by
name in [`prepare.py`](prepare.py). The origin never ends that group, so it is live, and
the relay refuses a FETCH through a live group's end
([INTEROP.md](../../rs/moq-net/INTEROP.md), "History is served in ranges").

The staged script preserves every selected case's arguments and deadline.
A client that crashes after printing SUCCESS still fails. Selection tests prove
these exclusions and failure sensitivity, and refuse a changed script anchor.

The publisher advertises the `moq-test-00` prefix. The client subscribes to
16-field namespaces below it. Mock-clock integration tests in
[`ietf_conformance.rs`](../../rs/moq-net-tests/tests/integration/ietf_conformance.rs)
prove this routing path on draft 18, through one relay and through two
relays joined with native lite-07. The live harness waits for that prefix at the
relay before starting
cases and rejects upstream publisher reconnects, so a recovered session cannot
hide a failure.

The nightly workflow runs this recipe. `HARNESS_KEEP=1` retains the upstream
reports, client and server logs, relay logs, configs, and endpoints. All children
and port reservations belong to the shared harness and are reaped on exit.
The pinned C++ build is opt-in under `legacyPackages.<system>.moxygen`; ordinary
checks and development shells do not build it. Updating the pins also requires
reviewing the selected cases, rebasing the profile patch, and rerunning the full
matrix. The build recipe adds the client's missing Folly ManualExecutor link
dependency and patches dependency script interpreters for Nix.

## Native JS FETCH ranges

The same run also has Node and Bun read multi-group past ranges directly from the pinned
Moxygen publisher on draft 18. A separate live connection advances the publisher beyond
the requested groups, so the FETCH connection shares none of its cache. Both readers check
the group sequences, every object and its payload, overlapping ranges, missing groups, and
bounded EOF. First-party publishers serve only one group per FETCH and are covered by the
interop tail matrix instead.

Run only this lane with `just test ietf-conformance --fetch`. It also runs in the full
nightly conformance recipe. The fixture pins draft 18 at SETUP because this Moxygen revision's
HTTP/3 listener predates WebTransport subprotocol negotiation.

## Conformance profile

The client runs under a relay conformance profile, applied by
[`nix/moxygen-profile.patch`](../../nix/moxygen-profile.patch). The test origin
alternates priority by group and never ends the track in-band. This relay ranks
egress by the track's priority and keeps END\_OF\_TRACK, as decided in
[the runner decision](https://github.com/moq-dev/moq/blob/5f09861634b793056f840408a589f89a8c464fb0/quest/m1/interop-coverage/runner-cases.md).
The profile requests the exact start of the configured fixture with an absolute
filter. A Next Group filter would exclude the current group when a cold relay
learns its upstream edge, even though the verifier expects that group's objects.
Object and group checks still cover the complete configured fixture.

The profile accepts:

- the track's advertised publisher priority (200) on any group, besides the
  per-group value;
- one END\_OF\_TRACK on the subscription, directly after the last object,
  either inline or opening the next group. That terminal stream skips the
  END\_OF\_GROUP header expectation, since it ends no payload group.

Every other check is upstream's: forwarded object IDs, properties, payloads,
END\_OF\_GROUP status objects and header bits, and FIRST\_OBJECT. Any other
priority, a second END\_OF\_TRACK, or one anywhere else still fails. So does
an END\_OF\_GROUP status past the last group, which the profile adds because
upstream logs that marker's other mismatches without failing the verdict.

Measured on the current pin:

| Draft | Direct origin | One relay | Two relays |
| --- | --- | --- | --- |
| 18 | 30 pass | 30 pass | 30 pass |

A relay asks the origin about a track with TRACK\_STATUS before fetching, and a
cluster's edge does before subscribing. The pinned MoQTestPublisher answers it with what its
SUBSCRIBE\_OK carries, without a GROUP\_ORDER parameter in TRACK\_STATUS\_OK,
using the upstream implementation from
[facebookexperimental/moxygen#264](https://github.com/facebookexperimental/moxygen/pull/264)
instead of a local patch. The profile adds the Largest Object to that answer for a track
nobody subscribes to, since the origin's FETCH already serves the whole track; without
it a relay takes the track for an empty one. The build supplies CMake's dependency revisions from
our source pins because the upstream export omits Meta's revision files.

The pinned Proxygen advertises `WT_ENABLED=1`, so draft 15+ clients such as
`@moq/web-transport` send the CONNECT token `webtransport-h3`, but this pin accepts
only `webtransport`. [`nix/moxygen-proxygen.patch`](../../nix/moxygen-proxygen.patch)
and the profile patch's `MoQServer.cpp` hunk backport
[facebook/proxygen@9a3753c](https://github.com/facebook/proxygen/commit/9a3753c805bb92c4aa0850c693839b207e62cfdc)
and [moxygen@d2b9e54](https://github.com/facebookexperimental/moxygen/commit/d2b9e54b4c151a434601c04d8388fb99cb6f76b0);
drop both once the pins include them.

## Known verifier flake

One early run of the direct draft-18 control failed upstream's "Large scale:
Many groups and objects" with `Group Mismatch: Actual=1 Expected=0`, without
any relay. It has not recurred since. The verifier keeps one cursor per
subscription and expects groups in order, although each group arrives on its
own stream; its own comment calls that a spurious failure. If it recurs in
nightly, fix the verifier in the profile patch with per-group cursors rather
than retrying.
