---
title: C++
description: RAII objects, futures, and moq::expected over the Rust core
---

# C++

[![GitHub release](https://img.shields.io/github/v/release/moq-dev/moq?filter=cpp-v*\&label=cpp)](https://github.com/moq-dev/moq/releases?q=cpp-v)

`<moq/moq.hpp>`: every `moq-ffi` object as a `std::shared_ptr`, every async
call as a cancellable future, and every error as a returned `moq::expected`
value, so it builds with exceptions and RTTI disabled (Unreal's defaults).
C++17 is the floor, and C++20 adds `co_await` on a future. The bindings are
generated from the same [UniFFI](https://mozilla.github.io/uniffi-rs/) crate as
the other wrappers, so
a method means the same thing here as in Python or Go. For a plain C ABI, use
[libmoq](/lib/c/).

## Install

Each [`cpp-v*` release](https://github.com/moq-dev/moq/releases?q=cpp-v) ships
`moq-cpp-<version>-<target>.tar.gz` (`.zip` on Windows) holding the `moq-ffi`
static library, the headers, the generated bindings source, a CMake package,
and `moq-cpp.pc`. Targets: Linux x86\_64 and aarch64, macOS arm64, Windows x64.
No Rust toolchain is needed to consume it.

```cmake ignore
find_package(moq-cpp REQUIRED)   # with CMAKE_PREFIX_PATH at the unpacked archive
target_link_libraries(app PRIVATE moq::cpp)
```

```bash
export PKG_CONFIG_PATH="moq-cpp-$ver-$target/lib/pkgconfig"
c++ -std=c++17 app.cpp $(pkg-config --variable=sources moq-cpp) $(pkg-config --cflags --libs moq-cpp) -o app
```

The Windows archive is built for MSVC, so use the CMake package there.

The generated bindings ship as source (`share/moq-cpp/moq.cpp`) and compile inside
your build, with your compiler and flags. On MSVC, link the release runtime
(`/MD`), which the Rust library uses in every configuration.

From source, `add_subdirectory(cpp/moq)` in a checkout builds `moq-ffi` with
cargo and renders the bindings with the pinned `uniffi-bindgen-cpp` (see
[`cpp/moq`](https://github.com/moq-dev/moq/tree/main/cpp/moq)), then exposes
the same `moq::cpp` target. To build from an explicitly staged default-feature
FFI package instead, set `MOQ_FFI_DIR` to its extracted directory, or pass
`--ffi-dir DIR` to `just cpp package`. This renders bindings from the supplied
metadata library and links its static library without compiling Rust. Without
an explicit directory, a release pin in `cpp/moq/FFI_VERSION` selects the default
input; `just cpp package` fetches it with the checked-in SHA-256 hashes and fails
if it cannot verify it. Direct CMake builds and `just cpp check` build the
current checkout unless given an explicit native directory. The package is
`moq-cpp`. It and the C package, `libmoq`, each link in their own copy of the
Rust core, so a program links one of the two, never both.

## Example

Every fallible call returns `moq::expected`, and nothing throws. The samples
unwrap results with this helper, which stops the program on an error; a real
app branches on the error instead (see [Errors](#errors)).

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
auto client = ok(moq::Client::init({}));   // a moq::ClientConfig; {} takes every default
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

        // Or decode it: pictures come out in presentation order, each with its own timestamp.
        auto decoder = ok(moq::VideoConsumer::subscribe(broadcast, {id, video, {}}).get());
        if (auto read = ok(decoder->next().get())) {   // std::nullopt once the track ends
            if (auto *picture = std::get_if<moq::VideoRead::kFrame>(&read->get_variant())) {
                // Tightly packed, width() * height() * 4 bytes. Release the frame once
                // converted: it holds one of the decoder's buffers.
                auto pixels = ok(picture->frame->pixels(moq::VideoPixelFormat::rgba()));
            }
        }
    }
}
```

A session advertises its implementation in SETUP, which a relay's auth service sees.
The config is generated, so nothing names this package for you: set
`ClientConfig::implementation` (and `ServerConfig::implementation`) to `moq::IMPLEMENTATION`,
after any product tokens of your own, and moq-ffi appends its own.

Call `available()` again to wait for the next publisher identity at that path, such as a
restarted publisher. It returns null once the path goes offline, then the next
broadcast when something serves it again. Drop what was read from the previous identity
on either: its tracks end when its session does.

`MediaTrackConsumer` reads `MediaRead` records in decode order: `kFrame`, `kGap`, or
`kEnd`, like the audio and video decoders. Match the variant before taking its frame, and read
past `kUnknown`, a kind this build cannot name yet that carries no media. Session phases, announce
events, and JSON window events carry a `kUnknown` case for the same reason.
A decoder reads everything the track still holds unless a live player sets `start` to
`moq::DecodeStart::kLatest` in its decoder output, which joins at the group covering the live
edge less the playout delay (plus an audio track's warmup), as far back as the max delay and the
track's max age keep groups, and skips the older cached backlog.
A gap breaks continuity. An encoder end is not stream EOF: following frames before its
endpoint are the old encoder's drain; the first at or past it starts fresh. For arrival-order reads, decode each group
from `TrackConsumer::recv_group` with `moq::MediaGroupConsumer::init(group, rendition)` (the catalog rendition);
frames carry container media time as they land.
Share `moq::MediaTimebase::init(broadcast)` through `ContainerInit` when several imports
use one source timeline; omitting it keeps an independent offset. A timebase belongs to
its broadcast and does not keep it open. `MediaContainerProducer` takes chunks split
anywhere, so a raw byte stream needs no other importer.
`moq::ContainerFormat::fmp4()` splits each fragment into one frame per sample.
Media times are exact `moq::Timestamp{value, scale}` records, `value` units at `scale` units
per second, and read back at the track's timescale, so a 90 kHz tick republishes unchanged.
An untimed track has no time: its frames carry `moq::Timestamp{key, std::nullopt}`, the
frame's group key (a datagram's key), and every write takes one.

```cpp
// Publish encoded frames, or raw pixels with the codec inside the binding.
// session is connected as above; opus_init, packet, and rgba come from your
// encoder or capture source.
moq::RouteOptions options;
options.hidden = true; // fill tracks before anyone finds it; hold the route to stay announced
auto route = ok(session->publish()->route("my-stream.hang", options));
auto broadcast = route->broadcast();
auto audio = ok(moq::MediaTrackProducer::audio(broadcast, moq::MediaTarget::kNamed{}, {moq::AudioFormat::opus(), opus_init}));
ok(audio->write_frame({packet, moq::Timestamp{960, 48'000}}));   // 20 ms

moq::VideoEncoderOutput output{moq::VideoCodec::h264(), std::nullopt, std::nullopt, std::nullopt};
auto catalog = ok(moq::MediaCatalogProducer::init(broadcast));
auto video = ok(moq::VideoProducer::open(catalog, {{moq::VideoPixelFormat::rgba(), 1280, 720, {30000, 1001}}, output, "camera", nullptr}).get());
ok(video->write({{0, 30'000}, rgba}).get());   // one call at a time: a second one in flight is kBusy
ok(route->announce()); // each route mints a fresh identity, route->identity()
ok(broadcast->close()); // keep the producer alive while publishing, then close explicitly
```

Raw video encoders take an exact numerator/denominator frame rate, such as 30000/1001. Their calls are futures, since encoding a frame waits on the codec, and each object runs one at a time: a call made while another is in flight fails with `moq::Error::kBusy` rather than queueing a frame, so a capture callback that outruns the encoder drops frames until the write it is waiting on completes. Producer options hold input, codec settings, track naming, and optional session bandwidth ownership; standalone encoders take only codec settings. For simulcast, give each rendition the next one down as `lower`: it stops encoding, advertised as disabled, while its bandwidth grant cannot fund it, and resumes once the grant recovers. A rung only disables while the session probes for bandwidth, which on native transports takes kuic with BBR3. A pre-encoded video track takes `lower` in its `VideoInit` too, as a `moq::MediaProducer::kTrack` or `kStream`, which only places it one priority below; follow its reservation with `RateControl`, and while it reports disabled, drop the frames, call `set_enabled(false)` after a `discontinuity()`, and `set_enabled(true)` on the keyframe that resumes it. A `MediaTrackStreamProducer` finds its own frames: `set_enabled(false)` drops what is written to it, and after `set_enabled(true)` it resumes at the stream's next keyframe.

## Futures

An async call returns `moq::Future<T>`, which delivers a `moq::expected<T>`:

- **Block** with `get()`, or bound the wait with `wait_for(timeout)`.
- **Continue** with `std::move(future).then(executor, callback)`. The returned
  `moq::Continuation` owns the call: destroying it cancels.
- **Await** with `co_await` on C++20. The coroutine resumes on the thread that
  completed the future. Destroying a coroutine suspended on a future cancels
  the call, and it never resumes.
- **Cancel** by calling `cancel()` or destroying the future. The Rust future is
  dropped at its next await point; the object it ran on stays usable, so the
  next call works. A cancelled future's continuation never runs.
- **Check** `valid()` before reading a future that may be cancelled, consumed, or
  moved from. It is false once `get()`, `then()`, `cancel()`, or a move took the
  future's state, and reading an invalid future aborts.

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

## Runtime

Native I/O and background tasks run on a Tokio worker pool. Futures are still
polled on the [executor](#executor), while `get()` and `wait_for()` block the
calling thread; independent native wake callbacks can run concurrently. The
executor passed to `then()` dispatches only the continuation. Call
`moq::shutdown()` from a host thread before unloading the module; it joins
native workers and then the executor. Never call shutdown from a continuation.

## Executor

Futures are polled on one process-wide executor thread unless you install your
own with `moq::set_executor(executor, shutdown)` before the first async call.
An `Executor` takes a `moq::Task` and
returns true once it has accepted it; `shutdown` stops accepting and returns
once no task can still run. A host with its own threads (a game engine)
installs one that hops onto them. The executor passed to `then()` is separate:
the [OBS plugin](/bin/obs) gives each output and source a thread of its own
there, so one slow continuation never delays another.

Never block the executor. A continuation or resumed coroutine that calls
`get()` on another future waits for a poll that only the executor can run,
which deadlocks. `moq::inline_executor` runs a continuation right where the
future completed, which is the executor thread.

## Disabled renditions

Audio and video convenience decoders reject a catalog configuration with `enabled: false`. Select an enabled rendition from the latest catalog before opening a decoder. Among the video renditions you can decode, prefer the highest `preference`; `0` is the default and `-1` marks a compatibility transcode. Audio and video subscribe setup returns `moq::Error::kUnsupportedConfig` when the decoder refuses the codec, layout, or description; a player can then try its next ranked rendition. Decoder faults and later peer or decode failures do not report that setup refusal.

## Bandwidth estimates

Hold the owned `BandwidthConsumer` returned by `session->recv_bandwidth()` to receive bandwidth estimates. `rate()` reads the current estimate in bits per second and `rate_changed()` waits for a new one. Releasing the last consumer stops PROBE; the session and stats snapshots do not request it. Client consumers survive reconnects and report no estimate while disconnected.

## Viewers

`session->viewers()` divides the receive estimate among the broadcasts you watch, max-min fair by each one's ceiling. `watch(max_bps)` returns a `Viewer` claiming up to a ceiling, the bitrate of the largest rendition you would switch to; its `rate()` reads that viewer's share in bits per second, `std::nullopt` while there is no estimate (keep the current rendition), and `update(max_bps)` changes the ceiling. Holding a viewer requests the estimate like `recv_bandwidth()`, and releasing it releases the claim; `cancel()` releases it at once, however many copies of the handle remain, after which `rate()` reads `std::nullopt` and `update` returns `moq::Error::kCancelled`. The session sends the summed ceilings as its PROBE target; `set_target(bps)` overrides that, `0` sends none, and `std::nullopt` follows the viewers again. `watch`, `update`, and `set_target` return `moq::Error::kOutOfRange` when the ceilings or the target would pass 2^53 - 1 bps, the most a PROBE target carries. Client viewers survive reconnects and read `std::nullopt` while disconnected.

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

## Compressed tracks

`moq::TrackInfo::compression` set to `moq::Compression::deflate()` on a raw track sends each group DEFLATE-compressed to `moq-lite-07` peers; other peers, and every reader here, get the original frames.

## Subscription defaults

Start every subscription from `moq::subscription_defaults()` and change its fields. It holds moq-net's defaults, a zero `delay` that starts at the newest group and skips a superseded one at once, and passing `std::nullopt` for a subscription means the same. A bare `moq::Subscription{}` does not: the generated records carry no duration defaults, so its unset `delay.max` sets no subscriber limit and its unset `delay.min` leaves the target latency unstated. Likewise a bare `moq::TrackInfo{}` leaves `max_age` unset, which sets no publisher limit, while passing `std::nullopt` for the info keeps moq-net's zero, which serves only the live edge; set `max_age` to zero to keep that default in a record.

## Track demand

`demand()->wanted()` is whether anyone subscribes, and `wanted_changed()` waits for it to change. `cancel()` ends every pending and future wait on that watcher. `demand()->refresh()` resolves once a subscriber asks for a new group: the first group of a track with none, or a join judged by `TrackInfo::refresh`. Write a group starting with a keyframe or snapshot, which answers it, then wait again. Set `refresh.ratio` to have a joining subscriber ask once the newest group has grown past that many times its first frame, and `refresh.interval` to have a request wait until the newest group is that old, which caps how often you make groups however many subscribers ask. A subscriber asks with `consumer->refresh()`, which resolves once the request is sent (forwarded upstream, or read by a local publisher); cancelling the future first withdraws it.

Obtain a dynamic track request’s `demand()` before accepting it to watch subscribers through the handoff to its producer. The watch does not keep the track alive and ends when the track closes or the request is rejected.

A producer publishes everything you write, subscribed or not, so a late subscriber can fetch the recent past. Capturing only while `demand()->wanted()` is set is an opt-in that saves the encode but leaves nothing from before the first subscriber.

To end a track nobody wants, release its producer once `wanted_changed()` returns false; a subscriber that joined since reads `Dropped`, unless the producer served a track request and a request handler is live, which the next request for the track then serves, until that request's producer is released too before another subscriber joins.

## Relaying

An origin that relays between sessions, such as one a server takes as both `publish` and `consume`, needs `proxy` set on the `moq::OriginConfig` passed to `moq::OriginProducer::init`. On moq-lite-07 an origin otherwise sends a peer only the broadcasts published on it, not those it learned from its other sessions; older versions forward both either way.

## Authorization

On `moq-lite-07`, the default, `session->grants()` returns a `GrantConsumer`: `grant()` is the `Grant` the relay sent back, empty until it answers and while a client session reconnects, and `changed()` waits for the next one until `cancel()`.

Set `ClientConfig::tokens` instead of putting the credential in the URL. The first is the connection credential, sent in SETUP and, while an offered version can't carry it there (lite before 07), as the URL's `?jwt=`; each other token widens the grant over AUTH. `session->tokens()->set(...)` replaces them before they expire: the next dial presents them, a live AUTH session at once. `answered()` resolves once the relay accepts them, or to an `Error` carrying its refusal code. A server-accepted session's `tokens()` is null. A `?jwt=` already in the URL stays the connection credential, which is how to reach a relay older than this release. For a per-request token, `session->credential(token)` returns a `Credential` that `route->set_auth(credential)` or `claim->set_auth(credential)` names (empty for none); setting a new one renews the announcement in place. Only the session that minted it carries it, a client session across its reconnects; another session announcing the same route uses its own scope. On moq-transport `answered` resolves at once, since only the request carries the token; on moq-lite the token rides AUTH instead (07 only, unsupported before), so `answered` is the peer's verdict and the grant joins the whole session's, not only the named route's. `answered()` resolves to the verdict, and `cancel()` withdraws it unless a route or claim still names it.

## Stats

`session->stats()` reports the transport counters, each a `std::optional` that is empty when the transport does not report it, plus the negotiated protocol in `version`. Connect resolves once the first session is established, and fails with the first dial's error instead, such as a refused credential; it never retries that dial. After that, read `session->state()` and wait with `state_changed(state.revision)` to observe its reconnects; independent watchers keep their own revisions.

## Shutdown

`session->shutdown()` requests a drain immediately; `session->closed().get()` waits up to one second and reports its result. After `session->cancel()`, it reports the cancel's error instead.
moq-lite-05 and newer wait for the peer to receive finished tails; older Lite
versions and IETF wait only for transport ACKs. Finish or close live tracks first.

To end a broadcast cleanly, finish every track, then call `catalog->finish()` on
its `moq::MediaCatalogProducer` to finish the catalog, which ends the content.
The broadcast stays announced and keeps serving the finished tracks, so a
subscriber still catching up can drain them, until `broadcast->close()` takes it
offline. How long to keep it up is yours to decide. A track still open at the
close ends with `Unroutable` (`Internal` over moq-transport, which has no such
code), and one released without a finish ends cleanly while nobody reads it; a
reader still reading reads `Dropped` as below unless a request handler served
the track: then the next request for the track serves the reader while a request
handler is live. That handler must accept it with the info the track was first
accepted with: another info ends the track with `MalformedTrack`. Serve an
encoder's track with `moq::VideoProducer::requested()` or
`moq::AudioProducer::requested()`, given the request and the options the track
was first served with: `MalformedTrack` catches only a changed track info, not
changed codec settings, which its readers decode with. Published upfront, with
no handler, or once the producer serving that request is released too before
another reader joins, the reader reads `Dropped` in process, or `Internal`
across the wire. A media container producer is the exception: finish it, since
releasing it unfinished ends its tracks with `Dropped`. A JSON stream or window
is renewed like any other track, but a next producer would start its records
over, so don't release and recreate one a reader may still want under the same
name: keep its producer while idle, or publish a fresh one under a new name or
broadcast. Readers follow a
publisher's runs by announcement, not by that error: see [identity and
recovery](/concept/identity).

`moq::shutdown()` stops the `moq-ffi` runtime workers, then the executor.
Pending calls resolve `Cancelled`, and every object stays safe to drop. Call
it once before a plugin or engine module unloads, from a thread that is not
running a continuation, so no thread is left calling into unmapped code. A
process that exits normally can skip it.

## Errors

Error cases carrying a diagnostic expose it as `reason`; protocol failures expose `details`.
`moq::Error` holds a `std::variant` of cases (`moq::Error::kCancelled`,
`kUnauthorized`, `kProtocol`, ...); test one with
`std::holds_alternative<moq::Error::kUnauthorized>(error.get_variant())`. Auth
rejections are their own cases, so you don't retry them. `error.to_string()`
gives the message Rust's `Display` does, for logs; branch on the case, not the
text. A Rust panic inside a call, or a misused future (`get()` twice), aborts
with a message on stderr instead of throwing. A panic in owned background work reaches the next call on that object as a task error;
other objects keep running.

A session closed for exceeding the relay's request caps reports the protocol
kind `ProtocolKind::kTooManyRequests`. Reduce
the simultaneous announcements or subscriptions, or ask the relay operator
to adjust the [session limits](/bin/relay/config#session-and-peer), before
reconnecting with the same workload.
A session closed because its credential expired reports `ProtocolKind::kExpired`, and a request refused for an expired token is `moq::Error::kExpired`; refresh the token before retrying. Malformed credentials report `ProtocolKind::kMalformedAuthToken`; correct the token before reconnecting with it.
A catalog that needs a newer moq-hang draft than this build reads is `moq::Error::kUnsupportedCatalog`; upgrade the library to read it.

Check a result before reading it. `moq::expected` is a bundled `tl::expected`
at every standard, with the same members as `std::expected`. With exceptions
off, `value()` on an error aborts with a message, while `*result` on an error
is undefined.

Everything else maps one to one onto the
[shared feature list](/lib/#what-every-binding-can-do): moq-ffi's `MoqFoo` is
`moq::Foo`, and each Rust method keeps its name.
[Layers](/lib/layers) maps each wrapped Rust layer to its `moq::` types. The
header is the reference; every method carries its doc comment.

- Source: [`cpp/moq`](https://github.com/moq-dev/moq/tree/main/cpp/moq); `just cpp check` builds, installs, and tests it locally
