# moq C++ package

C++17 bindings for [rs/moq-ffi](https://github.com/moq-dev/moq/tree/main/rs/moq-ffi): the sources `uniffi-bindgen-cpp` generates, plus `include/moq/moq.hpp`, a thin layer that adds the executor, shutdown, and `co_await` glue. `uniffi.toml` strips moq-ffi's `Moq` type prefix and `moq_` function prefix, so `MoqClient` is generated as `moq::Client` and `moq_log_level` as `moq::log_level`. Nothing here re-implements a method; a shape problem is fixed in moq-ffi, where every binding benefits. User docs: [doc/lib/cpp](https://doc.moq.dev/lib/cpp/).

## Layout

- `CMakeLists.txt` builds moq-ffi as a staticlib with cargo, or consumes an explicit `MOQ_FFI_DIR` native input, renders the bindings into the build tree, and compiles them as the `moq::cpp` target. Use it with `add_subdirectory`, or install it for `find_package(moq-cpp)` and `moq-cpp.pc`.
- `src/moq.cpp` compiles the generated `moq/ffi/moq.cpp`. It ships as source so it builds with the consumer's standard and flags.
- `cmake/` holds the installed CMake package and pkg-config templates.
- `build.sh` builds the release archive `release-cpp.yml` publishes. `--ffi-dir DIR` selects an extracted default-feature native package; otherwise an `FFI_VERSION` pin fetches the release archive verified against `FFI_SHA256.json`. Both C and C++ packages use this pin (currently `moq-ffi-v0.22.5`). A shared minor cut clears it, so packages build from source until the new downloads pass both consumer suites on all four targets.
- `test/probe.cpp` exercises the installed package over a real QUIC session.

## Checking

`just cpp check` builds and installs the package, builds the probe against it with `find_package` at C++17 and C++23 and, outside Windows, with pkg-config at C++17, runs each, and compiles the doc samples (also outside Windows). It also builds the probe at C++23 over bindings at C++17, to prove the two link. The probe builds with exceptions and RTTI disabled. `just cpp check --archive FILE` runs the same consumer checks against an extracted release archive, without rebuilding the package. Release dry runs check every archive this way.

`just cpp sanitize` (Linux) builds the package and probe with ASan, LSan, and UBSan and runs the probe, then runs the probe's negative controls (a leaked handle, a heap overflow, a signed overflow) to prove each sanitizer still fires. Nightly runs it, and the planned release checks list it as a member. `moq-ffi` itself stays uninstrumented, since the sanitizer runtime intercepts its allocations.

The generator is a fork, [kixelated/uniffi-bindgen-cpp](https://github.com/kixelated/uniffi-bindgen-cpp). It carries LiveKit's async support ported to uniffi 0.32, plus the `error_style = "expected"`, `strip_type_prefix`, and `strip_function_prefix` options `uniffi.toml` turns on. The dev shell provides it. Without Nix:

```bash
cargo install uniffi-bindgen-cpp --locked \
    --git https://github.com/kixelated/uniffi-bindgen-cpp \
    --tag v0.11.0-kixelated.9+v0.32.2
```

`flake.nix` pins the same tag and lists every other place that names it.

## Shape

Every generated type lives in `namespace moq`. Objects are `std::shared_ptr`; records and enums are values.

`session->transport()` returns the negotiated `std::optional<moq::Transport>`.
It is empty while disconnected or after the session closes. A reconnect can change the transport.

- A fallible call returns `moq::expected<T>`, the bundled `tl::expected` at every standard, so bindings built at C++17 link with code built at C++23. With exceptions off, `value()` on an error aborts with a message.
- An async call returns `moq::Future<T>`. Block on it with `get()` or `wait_for()`, attach a continuation with `std::move(future).then(executor, callback)`, which returns a `moq::Continuation`, or `co_await` it on C++20.
- `moq::Error` is a value holding a `std::variant` of its cases, and `to_string()` gives Rust's `Display` message. `kInvalid` is a timestamp of yours that does not fit its track, `kDuplicate` a track name already taken, and `kRefused` a dial that no retry fixes, where `kConnect` may work later. Nothing throws. A Rust panic inside a call aborts with a message on stderr, and so does reading an invalid future (see [Cancellation](#cancellation)). A panic in owned background work reaches the next call on that object as a task error; other objects keep running.
- An object Rust compares, hashes, or prints, such as `moq::Identity`, gets `eq()`, `ne()`, `hash()`, and `to_string()`. `==` on its `std::shared_ptr` compares handles, not values.
- Futures are polled on one process-wide executor thread unless the application installs its own with `moq::set_executor` before the first async call. The executor passed to `then()` dispatches only the continuation. `moq::shutdown()` stops the moq-ffi runtime workers (`moq_ffi_shutdown`), then the executor, before unloading the code a continuation could call into.

## Cancellation

Cancelling a future (`cancel()`, destroying it, destroying the `moq::Continuation` returned by `then`, or destroying a coroutine suspended on it) drops the Rust future. Most async calls run in place, on the thread that polls the future, so cancelling stops the work at once: it never finishes unobserved or takes data the next call is waiting for. The raw video calls are the exception (below). The continuation of a cancelled future never runs.

Closing a broadcast ends its tracks' fill loops normally. `TrackRequests::requested_fill().get()` succeeds with an empty fill pointer. Calling `cancel()` on the requests handle instead fails pending and future calls with `moq::Error::kCancelled`.

Like `std::future`, `valid()` is false once `get()`, `then()`, `cancel()`, or a move took the future's state. Reading an invalid future aborts with "it was consumed or cancelled", so check `valid()` first when a future may have been cancelled, consumed, or moved from.

The abort discards the operation, not the handle it ran on, so the next call on that object works. Where a method keeps partial progress, its doc comment says so. For example, a cancelled `read_frame` leaves the current group for the next read. Every track write in moq-ffi (`write_frame`, `finish`, `abort`) is synchronous, so cancelling a future can never tear a write. Only the async operations (reads, subscribes, connects, accepts, and `reject`) can be cut short. The raw video encoder's and producer's calls run on the runtime instead, so cancelling one abandons only the wait: the call finishes, and a call made before it does fails with `Busy`.
