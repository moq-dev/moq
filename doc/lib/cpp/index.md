---
title: C++
description: C++17/20 RAII objects, cancellable futures, and moq::expected over the Rust core
---

# C++

[![GitHub release](https://img.shields.io/github/v/release/moq-dev/moq?filter=cpp-v*\&label=cpp)](https://github.com/moq-dev/moq/releases?q=cpp-v)

`<moq/moq.hpp>`: RAII `std::shared_ptr` handles, cancellable `moq::Future<T>` (with C++20 `co_await`), and `moq::expected` error returns (builds cleanly with exceptions and RTTI disabled). For plain C, use [C (`moq-c` / `libmoq`)](/lib/c/).

## Install

Download `moq-cpp-<version>-<target>.tar.gz` (`.zip` on Windows) from [`cpp-v*` releases](https://github.com/moq-dev/moq/releases?q=cpp-v) starting with the `0.23.0` release for Linux (x86_64, aarch64), macOS (arm64), or Windows (x64, MSVC `/MD`). No Rust toolchain needed.

```cmake ignore
find_package(moq-cpp REQUIRED)   # with CMAKE_PREFIX_PATH at the unpacked archive
target_link_libraries(app PRIVATE moq::cpp)
```

```bash
export PKG_CONFIG_PATH="moq-cpp-$ver-$target/lib/pkgconfig"
c++ -std=c++17 app.cpp $(pkg-config --variable=sources moq-cpp) $(pkg-config --cflags --libs moq-cpp) -o app
```

Do not link both `moq-cpp` and `libmoq` into the same binary.

## Example

The C++ convenience helpers provide complete client defaults and require the
server TLS source explicitly. Use `ServerTls::kGenerate` for a local relay or
`ServerTls::kFiles` with paired certificate records for a deployed identity.

```cpp
auto client_config = moq::client_defaults();
client_config.tls = moq::default_client_tls();
client_config.websocket = moq::default_websocket();
auto server_config = moq::server_defaults(moq::ServerTls::kGenerate{{"localhost"}});
```

The samples below use a tiny `ok()` helper; production code should inspect `moq::expected` errors ([Errors and defaults](#errors-and-defaults)).

```cpp ignore
#include <moq/moq.hpp>
#include <cstdio>
#include <cstdlib>

// Unwraps a result, or prints the error and aborts.
template <typename T>
T ok(moq::expected<T> result) {
    if (!result) {
        std::fprintf(stderr, "moq: %s\n", result.error().to_string().c_str());
        std::abort();
    }
    return std::move(*result);
}

void ok(moq::expected<void> result) {
    if (!result) {
        std::fprintf(stderr, "moq: %s\n", result.error().to_string().c_str());
        std::abort();
    }
}
```

```cpp
// Subscribe.
auto client = ok(moq::Client::init(moq::client_defaults()));
auto session = ok(client->connect("https://relay.example.com").get());
auto announced = ok(session->consume()->follow("my-stream.hang", nullptr));
auto broadcast = ok(announced->available().get());   // the first call is never null
// A zero delay reads only the newest catalog; a player that holds each update until its
// media reaches the catalog's `timestamp` passes its playout delay instead.
auto catalogs = ok(moq::MediaCatalogConsumer::subscribe(broadcast, {}).get());
if (auto catalog = ok(catalogs->next().get())) {   // std::nullopt once the catalog ends
    for (const auto &[id, video] : catalog->video) {
        // The rendition carries its own broadcast and track, which the subscribe follows.
        auto media = ok(moq::MediaTrackConsumer::subscribe(broadcast, {moq::Rendition::kVideo{id, video}}).get());
        auto frame = ok(media->next().get());   // std::nullopt once the track ends
    }
}
```

```cpp
// Publish encoded frames, or raw pixels with the codec inside the binding.
// session is connected as above; opus_init, packet, and rgba come from your
// encoder or capture source.
moq::RouteOptions options;
options.hidden = true; // fill tracks before anyone finds it
auto route = ok(session->publish()->route("my-stream.hang", options));
auto broadcast = route->broadcast();
auto audio = ok(moq::MediaTrackProducer::audio(broadcast, moq::MediaTarget::kNamed{}, {moq::AudioFormat::opus(), opus_init}));
ok(audio->write_frame({packet, moq::Timestamp{960, 48'000}}));   // 20 ms

moq::VideoEncoderOutput output{moq::VideoCodec::h264()};
auto catalog = ok(moq::MediaCatalogProducer::init(broadcast));
auto video = ok(moq::VideoProducer::open(catalog, {{moq::VideoPixelFormat::rgba(), 1280, 720, {30000, 1001}}, output, "camera", nullptr}).get());
ok(route->announce());
// Wait for a viewer to request the first video group.
ok(ok(video->demand())->refresh().get());
ok(video->write({{0, 30'000}, rgba}).get());   // one call at a time: a second one in flight is kBusy
ok(audio->finish(std::nullopt));
ok(video->finish(std::nullopt).get());
viewer_done.wait();  // Your app signals when the viewer finishes reading.
ok(broadcast->close());
```

## Futures and executor

Every async call returns `moq::Future<T>` delivering `moq::expected<T>`:

- Block with `.get()` / `.wait_for(timeout)`, attach a callback with `.then(executor, cb)` (destroying the returned `moq::Continuation` cancels), or `co_await` in C++20.
- Destroying or calling `.cancel()` on a future cancels the underlying Rust call while leaving its handle usable.
- Never call `.get()` inside a continuation or `moq::inline_executor` callback (it runs on the executor thread and would deadlock). Install a custom host executor with `moq::set_executor(...)` before the first async call if desired.
- Call `moq::shutdown()` from a host thread before unloading a plugin/DLL.

```cpp
auto reading = media->next();
auto continuation = std::move(reading).then(moq::inline_executor, [](moq::expected<std::optional<moq::MediaRead>> read) {
    // Runs on the executor thread: match the record and hand it off, never block here.
});
```

```cpp ignore
// Inside a coroutine; the result is still a moq::expected.
auto frame = co_await media->next();
```

## Adaptive bitrate (`viewers`)

```cpp
auto viewers = session->viewers();
auto camera = ok(viewers->watch(4'000'000));   // what its largest rendition needs
auto screen = ok(viewers->watch(1'000'000));
if (auto bps = camera->rate()) {
    // Switch to the largest rendition that fits in *bps.
}
ok(camera->update(2'500'000));   // the catalog disabled the top rendition
screen.reset();              // stopped watching: its share returns to camera
```

## Errors and defaults

- Start configs from their default helpers: `moq::client_defaults()`, `moq::server_defaults(tls)`, `moq::quic_defaults()`, `moq::subscription_defaults()`, `moq::default_origins()`, `moq::default_bound()`, `moq::default_client_tls()`, and `moq::default_websocket()` (bare records leave durations unset). Configure redialing via `moq::ReconnectMode`.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: a `moq::TrackInfo` with `max_age` unset on the publisher and `moq::subscription_defaults()` with `ranges` holding one `moq::Range` whose `start` is `moq::Timestamp{0, std::nullopt}` on the subscriber, a range starting at time 0 on any track. Read every frame of each group from `next_group()` for publish order: the track's `read_frame()` returns only a group's first frame, and `recv_group()` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `session->stats()` reports `version`, `rtt`, `estimated_send_rate_bps`, `bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`, and `datagrams_unrouted` (`std::nullopt` when unavailable); `session->transport()` reports the active transport. Use `session->recv_bandwidth()` or `session->viewers()` for receive-rate estimates.
- `moq::Error` wraps a `std::variant` (`kCancelled`, `kUnauthorized`, `kProtocol`, `kBusy`, `kExpired`, `kUnsupportedCatalog`, etc.); branch on the variant rather than `error.to_string()`. Exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKind::kTooManyRequests`.
- Set `ClientConfig::implementation` to `moq::IMPLEMENTATION` so relays can log your client version.

Everything else maps 1:1 to [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers); `<moq/moq.hpp>` carries doc comments on every method. Source: [`cpp/moq`](https://github.com/moq-dev/moq/tree/main/cpp/moq).
