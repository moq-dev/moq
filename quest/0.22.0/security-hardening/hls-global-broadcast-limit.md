# [M] Bound moq-hls server-wide served broadcasts

## Goal

Bound the total resource held by all broadcasts served through one `moq-hls::Server`, while giving every origin root or publisher prefix a fair share and evicting the least-recently-requested idle broadcasts when the shared budget is full. A publisher can no longer fill the server's broadcaster pool or starve another root, and a request that has no evictable capacity gets a bounded HTTP refusal. Preserve the existing broadcast identity, playlist, cache, and takeover semantics with no wire change and no breaking public API.

## Plan

The current pool is `Server::Inner::broadcasts` in `rs/moq-hls/src/server/mod.rs:177-192`. It is keyed by the requested path and keeps an `Arc<Followed>` for every path until `window + IDLE_GRACE` after its last successful use. `Followed` retains the current broadcaster and open predecessor identities, while `Lease` prevents idle cleanup from dropping a path during a request. `Visit::answer` and `Visit::used` are the existing successful-request hooks, so the same monotonic timestamp can drive both idle cleanup and admission LRU.

`moq_net::origin::Consumer` already carries the authorization boundary needed for fair sharing. `Consumer::root()` is the session or publisher root, and `Consumer::allowed()` contains the relative root prefixes that the server can reach. Derive a stable budget bucket from the longest allowed prefix covering the requested path, falling back to the consumer root when the scope is the single empty prefix. Do not use `broadcast::Identity` as an owner key because identities rotate, can be minted, and describe a stream incarnation rather than its publisher. `Config::references` is asserted to have the same root in `Server::new`, so catalog references cannot escape the accounted scope.

Keep the budget internal to the server rather than adding a public knob. Its per-path reservation is the existing `export::limit` upper bound for one root catalog plus its sixteen-catalog include share (`(CATALOGS + 1) * BYTES` from `rs/moq-hls/src/export/limit.rs:8-17`). Set the default to `CATALOGS` active paths and `CATALOGS * (CATALOGS + 1) * BYTES` bytes, which is 16 reservations and 544 MiB. That is sixteen times the single-export default while reusing the existing sixteen-include share instead of inventing a second unit. Document those count and byte ceilings beside the constants. This accounts the catalog and index state that `moq-hls` owns; the existing `Config::export.window`, `segments::MAX_SEGMENTS`, and publisher `max_age` continue to bound media windows. No API or wire version changes are needed.

Implement admission and eviction as one internal accounting path.

1. Add a server-private budget/pool owned by `Inner`, sharing its lock discipline with `broadcasts`. Reserve a count and byte charge before `Broadcaster::start` can retain a new `Followed`, and release the reservation when the last `Followed` reference drops. A replacement that still has leases keeps its old reservation, so predecessor identity tails are counted until they really release. Reusing an already-listed path does not reserve twice.
2. Divide both count and bytes into equal per-root-prefix shares using the same integer-share rule as `export::limit::Cost::share`. A root cannot borrow another root's share. If a scope has one empty prefix, it is one bucket, while separately rooted or separately authorized publisher prefixes receive independent buckets. Keep the calculation deterministic and fail admission loudly if a charge cannot fit.
3. When a new path would exceed either the global or its bucket share, scan only `Followed` entries with zero leases and choose the oldest successful-request timestamp. Remove the selected map entry and drop it outside the pool lock so its follower, catalog watcher, includes, and predecessor identities tear down without a lock cycle. Recheck the map entry by pointer in the existing idle follower before removing it, so an old cleanup task cannot delete a replacement.
4. If no idle entry can be evicted, return an internal `Unserved::Capacity` result. The HTTP router answers a short `503 Service Unavailable` with `Cache-Control: no-store`; `Server::broadcaster` keeps its existing `Option` surface. Never evict a leased request, a caller-held `Broadcaster`, or a path whose successful response is still draining. A refused request must not refresh LRU or idle state.
5. Keep cold resolution bounded. Admission must happen before a newly-created broadcaster starts catalog and media watchers, failed resolutions release their reservation, and concurrent replacement races either reuse the existing listing or account both still-leased `Followed` values. The existing `RESOLVE_TIMEOUT`, catalog retry backoff, and follower shutdown remain unchanged.

Add deterministic tests beside the current server lifecycle tests. Use paused time to cover equal per-root shares, count and byte ceilings, oldest-idle selection, protection for leased and recently successful paths, replacement tails retaining their reservation, refusal when every path is leased, and re-admission after eviction. Exercise the router's `503` and `no-store` response, and keep a pure seeded admission simulation/property test that asserts no bucket or global counter exceeds its bound across inserts, touches, releases, and evictions. Re-run the existing idle cleanup, takeover, named-identity, and include-limit tests to prove the new pool preserves cache correctness and identity URL behavior.

## Closes

- [#14269](https://github.com/moq-dev/moq/issues/14269)

## Related

- [#14259](https://github.com/moq-dev/moq/pull/14259) - supplies the per-catalog, per-include, and playlist ceilings reused by this server-wide reservation
- [/quest/0.22.0/security-hardening/README.md](/quest/0.22.0/security-hardening/README.md) - parent security-hardening milestone
