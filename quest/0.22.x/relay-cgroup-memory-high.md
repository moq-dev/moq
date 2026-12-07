# [S] Respect cgroup v2 memory.high in moq-relay cache governor

## Goal

`moq-relay`'s cache governor reads Linux cgroup v2 `memory.high` alongside `memory.max` (walking ancestors up to `/sys/fs/cgroup`), so `total_memory()` and `available()` evict cache properly inside `MemoryHigh=`-constrained systemd units without a tighter `MemoryMax=`.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10945](https://github.com/moq-dev/moq/issues/10945)):
- ✅ Plan as a patch-safe bug fix in `0.22.x` (rejected: deferring to `0.22.x-later`; closing).

Implementation guidance:
- Currently `rs/moq-relay/src/cache.rs:169-203` relies solely on `sysinfo::cgroup_limits()`, which only checks `memory.max` and returns `None` when `memory.max` is `"max"`, leaving `available()` falling back to host RAM while PSI keeps waking the governor every ~1.5 s under `MemoryHigh=`.
- Reuse `own_cgroup()` (`rs/moq-relay/src/cache/psi.rs:158-162`, reading `/proc/self/cgroup` -> `/sys/fs/cgroup/...`) on Linux to walk from the process cgroup up to `/sys/fs/cgroup`:
  - At each ancestor directory, parse `memory.max` and `memory.high` (ignoring `"max"` / missing files) and compute the tightest effective limit and corresponding available bytes (`limit.saturating_sub(current)`, reading that ancestor's `memory.current`; evaluate whether subtracting reclaimable `inactive_file` from `memory.stat` matches host `MemAvailable` without risking throttle loops, defaulting conservatively to `memory.current` if ambiguous).
  - Take the minimum across ancestors and host `total_memory()` / `available()` so nested slice limits are respected too.
- Add unit tests against synthetic temp cgroup directory trees covering leaf `memory.high` with `memory.max = max`, tighter ancestor `memory.high`, both set (`min(high, max)`), and unparsed/missing files falling back cleanly to host memory.

Public API: none. Wire: none.

## Closes

- [#10945](https://github.com/moq-dev/moq/issues/10945)

## Related

- [Relay PSI cache eviction](/quest/m3/relay-psi-cache-eviction.md) - sibling cache eviction quest that left `memory.high` sizing out of scope
