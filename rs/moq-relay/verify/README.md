# Relay and grant invariants

Run the four `klaw` machines with `just rs test -p moq-relay --features test-support --lib -E 'test(::model::)'`.
They replay each schedule on independent handles with a simulated clock. Each search
uses exact state equality and requires concrete witnesses.

| Contract | Executable check | Boundary |
|---|---|---|
| A pending grant change reaches the relay, or a terminal event supersedes it. The setup role still limits the replacement grant. | `auth::refresh::model` drives the lease producer, gateway, in-band watch and credential projection. | One narrowing or late same-scope renewal, one revocation and one expiry. The next poll must see a change. Both watchers must report expiry even with a fresh deadline queued. Check parked wakeups and another poll after revocation. Revocation consumes the producer. |
| Only the subscription that lost coverage ends with `Unauthorized`. Its route disappears or becomes unavailable. | `just rs test -p moq-relay --test integration -E 'test(in_band_tokens_widen_and_withdraw_live_prefixes)'` observes the grant union, route events and two running subscriptions. | A lite-07 attachment withdrawn by its holder, narrowed or refused by the HTTP decider, or expired on the manual clock. TCP and WebSocket each carry media before and after the change. |
| The supervisor retires the old peer, retains the replacement route until shutdown and drains both sessions. | `cluster::model::handoff` rotates the only token on a simulated peer dial, then observes the server sessions, live route, node registry, supervisor and drain. | One rotation. Shutdown starts with the replacement SETUP unanswered, just after acceptance or after retirement. The unanswered transport must close while the server still holds the handshake. The old session leaves within three steps of the rotation, and the drain ends within one of shutdown. Settling runs ready tasks and advances simulated timers to quiescence. |
| A disconnected peer loses its presence and announcements while retaining its replacement. A scoped reader sees only its own subtree. Shutdown waits through end reporting. | `shutdown::model` uses peer links, their route handles, the node and session registries, and the drain future. | Two dial generations, two tenant roots, one accepted session. The environment supplies transport closure, dial cancellation, end reporting and the deadline. No voluntary client close is required before the deadline. |
| Token and address limits reject duplicate admissions. Closing a session unregisters only its own route and entry. | `cluster::model` signs tokens, admits them with the reference auth server, scopes the relay handles, and compares route listings with live registrations. | Two one-route sessions on one root, one persistent route on a sibling root. All open and close orders. Direct writes to the scoped origin exercise cache accounting, without transport scheduling. |
| A configured ceiling caps the resize target. Increasing pressure cannot grow it. | `nix develop .#verus --command just rs verify` builds the governor's actual `src/cache/budget.rs` as this isolated package. | All unsigned 64-bit samples, with or without a ceiling. Saturation precedes subtraction. The target does not bound resident memory, pinned content or live edges. |
| Delegation, intersection and remounting preserve the two roles. Signed validity is half-open. | `just rs test -p moq-auth --lib -E 'test(claims::algebra::)'` compares against segment vectors and verifies a signed token with both key orders. | A finite tree including escaped separators, hidden names and siblings. The key test advances a simulated clock across both boundaries. Only the signed claims carry a lifetime, the key scope limits paths by role. |
| Joining two quoted characters recovers the second segment after stripping the first. Every other interior cut is rejected. | `just rs kani` includes `rs/moq-auth/verify/path.rs`, which imports the production splitter. | Two graphic ASCII characters, up to five encoded bytes. |

## Shared state counterexample

The token, IP and session limits do not compose into a tenant quota.
`cluster::model` reaches two sessions on one root with each limit set to one
by using different signed tokens and addresses. Each holds one live route and
a 1 KiB group. The pool pins at least 2 KiB with a 1 KiB target. This shows
why admission and eviction need separate accounting. It measures neither
process memory nor eviction fairness under mixed traffic.

`typed_refusals_keep_only_decider_attribution` checks two labels from the decider.
Repeating a label coalesces. A report retires the rows and preserves totals.
The number of distinct labels between reports has no tenant bound. Unverified
request paths cannot pick a label. `private_refusals_stay_bounded` covers the
private registry's single aggregate.

## Other integration boundaries

`a_rechecked_grant_resizes_live_sessions` covers revalidation of the initial
grant, including recovery on a new subscription. `tenant_matrix` covers
cross-root reads, read-only mounts and root changes. The relay tests
`session_handles_apply_grant_hidden_exclusions` and
`only_a_peer_grant_discovers_hidden_routes` distinguish hidden publication
from discovery. `session_limits_follow_the_admitted_grant` and
`announce_bytes_default_and_refuse_unbounded` check peer policy selection and
mandatory path byte budgets. `a_dialed_link_announces_until_the_relays_publishers_leave`
and `a_new_relay_takes_over_while_the_old_one_drains` exercise the peer transport
and Linux socket transfer outside the model.
