# [S] Report video engine utilization under Intel's xe driver

## Goal

Report Intel `xe` GPU video engine utilization (`Utilization::shared`, populating both `encoder` and `decoder`) from `moq_video::gpu::Monitor` in `rs/moq-video/src/gpu/xe.rs`, returning `None` cleanly whenever the kernel, GuC firmware (< 1.14.1), or process permissions do not expose the counters, and verified on real `xe` hardware with `just rs gpu`.

Non-goals: GPU memory usage or encoder/decoder session counts; SR-IOV virtual functions.

## Plan

Imported 2026-12-23 from [moq-dev/moq#13394](https://github.com/moq-dev/moq/issues/13394) (follow-up to [moq-dev/moq#13388](https://github.com/moq-dev/moq/pull/13388)).

Decided 2026-12-23 (maintainer, Wave 17):
- ✅ Park in `quest/parked/` because no Linux host running the Intel `xe` driver or consumer needs this today, preserving the verified kernel interface details until an `xe` host is available (rejected: closing the issue and losing the kernel research; implementing untested without `xe` hardware).

### Design

Add `rs/moq-video/src/gpu/xe.rs` beside `rs/moq-video/src/gpu/i915.rs` and dispatch to it from `Monitor::new` in `rs/moq-video/src/gpu.rs` when `kernel.driver == "xe"` (health already covers `xe` via the `WEDGED` uevent):

- **Engine enumeration**: query the render node with `DRM_XE_DEVICE_QUERY_ENGINES` (the `xe` PMU does not list engines in sysfs). Count only `DRM_XE_ENGINE_CLASS_VIDEO_DECODE` (class 2; do not count `DRM_XE_ENGINE_CLASS_VIDEO_ENHANCE` class 3, and there is no separate video encode engine class because Intel VCS engines handle both decode and encode). Take each engine's GT ID directly from the engine query rather than assuming GT 0.
- **GuC and PMU availability**: `xe` PMU engine activity counters require GuC >= 1.14.1 and `/sys/bus/event_source/devices/xe_<pci address>` (with `:` replaced by `_`) exposing `engine-active-ticks` and `engine-total-ticks`. If GuC < 1.14.1, sysfs files are absent, or opening the perf counters fails (for example without `CAP_PERFMON`), return `None` from `xe::Device::open` so `Monitor` reports `Utilization::default()`.
- **Perf group open and group read**: parse the PMU's `type`, `cpumask`, `events/engine-active-ticks`, `events/engine-total-ticks`, and `format/` bit positions to pack each engine's `(gt, engine_class, engine_instance)` into `config`. Open `engine-active-ticks` and `engine-total-ticks` per engine together in one perf group (`group_fd` leader plus member with `PERF_FORMAT_GROUP`), and sample both counters in a single group `read()`.
- **Utilization calculation**: compute each engine's busy ratio as `(delta active_ticks / delta total_ticks).min(1.0)` (returning `None` on zero elapsed ticks or counter regression), average across `VIDEO_DECODE` engines, and report via `Utilization::shared` as `gpu/i915.rs` does.

### Verification

- Unit tests (beside `rs/moq-video/src/gpu/i915/test.rs`):
  - Sysfs `xe_<pci>` parsing and `config` packing across GT IDs, classes, and instances (including non-zero GT and filtering to `VIDEO_DECODE` class 2 while excluding `VIDEO_ENHANCE` class 3).
  - Perf group read decoding and tick ratio calculation (normal ratio, clamping > 1.0, zero elapsed ticks returning `None`, and counter regression returning `None`).
- On a Linux host running the Intel `xe` driver, run `just rs gpu` as root (or with `CAP_PERFMON`) and confirm reported utilization tracks real video encode/decode load before publishing the value.

Public API: none (`Monitor::snapshot` already exposes `Device::utilization`). Wire: none.

## Hosts

- linux - Intel `xe` DRM driver and `perf_event_open` PMU counters

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13388 to merge (ships `moq_video::gpu::Monitor` and `gpu/i915.rs`). Check via `gh pr view -R moq-dev/moq 13388 --json state,mergedAt`.
- Maintainer (PC): provide a Linux host running the Intel `xe` DRM driver (with GuC >= 1.14.1 and `CAP_PERFMON` or root) to verify `just rs gpu`. Check by running `ls -d /sys/bus/event_source/devices/xe_*` on the host.

## Closes

- [#13394](https://github.com/moq-dev/moq/issues/13394)

## Related

- [moq-dev/moq#13388](https://github.com/moq-dev/moq/pull/13388) - introduces `moq_video::gpu::Monitor` and `rs/moq-video/src/gpu/i915.rs`
