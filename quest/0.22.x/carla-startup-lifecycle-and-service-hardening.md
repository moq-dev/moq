# [S] Harden CARLA startup awaits, bridge lifecycle and ABI checks, and simulator service

## Goal

Bound `demo/carla` worker startup awaits after `world.ready()`, harden `demo/carla/bridge` listener error handling, failed-open/empty-detach lifecycle, and C ABI layout tests, and harden `carla-sim.service` and `server.sh` against orphaned containers, stale NVIDIA CDI driver versions, and unsafe bridge directories.

## Plan

Verified on `origin/main` from [#14349](https://github.com/moq-dev/moq/issues/14349):

1. **Bound worker startup awaits after `world.ready()` (`demo/carla/sim/moq_carla_sim/main.py:236-266`, `bridge.py:218-250`, `watchdog.py:76-101`, `world.py:610-625`)**:
   - `world.ready()` (`main.py:236`) parks the clock while `Clock._run` (`world.py:619`) keeps beating `world.clock.heartbeat`, and `watchdog.loop` stays unarmed until `supervise()` runs `watchdog.pulse()` (`main.py:266`). Between lines 237 and 266, `connect_bridge()` (which awaits `read_event` at `bridge.py:221`), `moq.connect(args.url)` (`main.py:243`), and `bridge.open()` (`main.py:247-249`, awaiting `stream.advertised()`) run with no timeout.
   - Bound `connect_bridge()`, `moq.connect()`, and `bridge.open()` with explicit timeouts (or arm the watchdog / a startup deadline before `world.ready()`) so a hung bridge hello, relay handshake, NVENC `probe()`, or camera detach leaving `waiting = Some(session)` fails fast and unwinds through `world.destroy()` and bridge cleanup.
   - Add unit tests in `demo/carla/sim/tests/test_main.py` / `test_bridge.py` covering stalls in each startup await.

2. **Bridge listener, detach/failed-open lifecycle, and C ABI layout tests (`demo/carla/bridge/src/{server.rs,stream.rs,ffi.rs,ffi/test.rs}`)**:
   - **Accept loop (`demo/carla/bridge/src/server.rs:81-91`)**: `listener.incoming()` retries unconditionally on every `Err`, busy-spinning and flooding logs on repeated accept errors (such as `EMFILE`/`ENFILE` or invalid listener state). Obeying root `AGENTS.md` ("Never match on errors"), do not branch on `io::ErrorKind` or errno values, and do not terminate the listener thread while `carla-sim.service` stays up; instead, log the accept error, back off with a short fixed sleep (e.g. 50-100 ms, checking `shared.closing()`), and retry until `shared.closing()` ends the loop.
   - **Skip `Work::Open` when `state.failed` is already set (`demo/carla/bridge/src/stream.rs:211-225`)**: `Stream::open()` currently queues `Work::Open(session)` before `Work::Fail(key, message)`, running throwaway NVENC `probe()` sessions and emitting `Event::Config` before `Event::Error`. When `state.failed` is `Some(message)`, send only `Work::Fail(key, message)` without queuing `Work::Open`.
   - **Release idle NVENC sessions when all cameras detach (`demo/carla/bridge/src/stream.rs:186-193`)**: When `Stream::detach()` empties `state.sources`, wake the stream thread so active `Encoder` instances (holding NVENC sessions and CUDA contexts) are dropped even while a worker session remains open. Clear `Encoding.encoders` to `None` (like `set_demand(0)`) while keeping `Encoding` intact rather than re-running `open()`, so a later camera re-attach never sends a duplicate `Event::Config` (`BridgeStream.configure()` at `demo/carla/sim/moq_carla_sim/bridge.py:341-342` treats a second `Config` for an already-configured rendition as a fatal `BridgeError`).
   - **C ABI layout and constant assertions (`demo/carla/bridge/src/ffi/test.rs:7-16`, `src/ffi.rs:34-46`, `include/carla_bridge.h:69-118`)**: Add assertions checking `size_of::<CarlaBridgeAcquired>()` and `std::mem::offset_of!` for `slot`, `previous`, `wait`, and `ready` (this is a frozen `#[repr(C)]` C FFI ABI struct that must match `include/carla_bridge.h`, distinct from internal Rust struct byte budgets), and verify `CARLA_BRIDGE_RGBA` (`0u`), `CARLA_BRIDGE_BGRA` (`1u`), `CARLA_BRIDGE_SLOT_FRESH` (`0u`), `CARLA_BRIDGE_SLOT_ENCODED` (`1u`), and `CARLA_BRIDGE_SLOT_SKIPPED` (`2u`) match both Rust and the C header.
   - Add CPU-runnable unit tests in `demo/carla/bridge/src/stream/test.rs`, `server.rs`, and `ffi/test.rs`.

3. **Simulator service and launcher hardening (`demo/carla/sim/systemd/carla-sim.service`, `demo/carla/sim/server.sh`, `demo/carla/sim/server.test.sh`)**:
   - **Orphaned container cleanup (`demo/carla/sim/systemd/carla-sim.service`)**: Add `ExecStopPost` cleanup (`podman stop --ignore` / `podman rm --force --ignore` for the configured container name, prefixed with `-` so normal `--rm` exits never mark stops failed; resolve `CARLA_NAME` via `env.sh` or a shell/helper since systemd does not expand bash `${CARLA_NAME:-carla}` directly) so abnormal stops do not leave a rootless Podman `.scope` container holding VRAM. Keep `demo/carla/sim/systemd/install-user-service.test.sh` passing.
   - **NVIDIA CDI driver-version drift check (`demo/carla/sim/server.sh:55-87`)**: When `/proc/driver/nvidia/version` is readable (allow overriding its path for offline tests), parse the active host NVIDIA driver version and compare only libraries versioned directly with the NVIDIA driver (specifically `libcuda.so.<ver>`, and `libnvidia-ml.so.<ver>` if present) rather than matching wildcard `libnvidia-*.so.<ver>`, because EGL platform libraries such as `libnvidia-egl-gbm.so.1.1.4` and `libnvidia-egl-wayland.so.1.1.24` carry their own package versions and would falsely fail healthy specs. Reject specs whose driver-versioned library paths carry a different version than `/proc/driver/nvidia/version`, catching host driver upgrades while old Nix store paths remain un-GC'd.
   - **Safe `bridge_dir` validation (`demo/carla/sim/server.sh:25,132-133`)**: Before `chmod 700 "$bridge_dir"` (especially when `XDG_RUNTIME_DIR` is unset and `bridge_dir` falls back to `/tmp/carla-bridge`), create with `mkdir -p -m 700` and refuse if `$bridge_dir` is a symlink, not a directory, or not owned by the current user (`$(id -u)`).
   - Add offline regression tests in `demo/carla/sim/server.test.sh` covering CDI driver-version match (including a healthy fixture that lists both `libcuda.so.<driver-ver>` and an independently versioned EGL library like `libnvidia-egl-gbm.so.1.1.4`), driver-version mismatch, missing `/proc/driver/nvidia/version`, symlink `bridge_dir`, and non-directory or wrong-owner `bridge_dir`.

Dropped during triage of [#14349](https://github.com/moq-dev/moq/issues/14349):
- Bounding `Source::drop`'s `pollster::block_on(completion.wait())` at `demo/carla/bridge/src/source.rs:351-358` (item 2c): requires a cross-repo `moq-dev/carla` ABI v2 return value and risks GPU use-after-free on a hung CUDA stream; `carla-sim.service`'s `TimeoutStopSec=45s` already kills a wedged simulator.
- Polling CARLA RPC healthcheck in `carla-sim.service` (item 3a): `AGENTS.md` requires asking before adding a timer/polling loop, and there is no current need beyond the worker watchdog and restart policy.

Public API / wire: none.

## Closes

- [#14349](https://github.com/moq-dev/moq/issues/14349)

## Related

- [Separate CARLA bridge control lane, disconnect before destroy, and shrink frame queue](/quest/0.22.x/carla-bridge-control-lane.md) - also modifies `demo/carla/bridge/src/{server,stream}.rs` and `demo/carla/sim/moq_carla_sim/main.py`
- [A vendor-free CARLA bridge](/quest/parked/carla-bridge.md) - parked multi-vendor encoder work in `demo/carla/bridge`
