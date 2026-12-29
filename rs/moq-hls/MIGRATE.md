# Migrating moq-hls

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Low-Latency HLS parts have their own URLs ([#14725](https://github.com/moq-dev/moq/pull/14725))

A part is `part/{generation}.{tag}.{segment}.{part}.m4s`, a whole CMAF fragment, instead of a `BYTERANGE` of its segment. Handle `Resource::Part` where you authorize or route by `Resource`, with the same access as `Resource::Segment`, and let a CDN cache `part/` as it does `seg/`.

### A lone frame needs a group end to be listed ([#14725](https://github.com/moq-dev/moq/pull/14725))

Playlists read timing alone for timed audio and avc1/hvc1 video, where a group with one frame and no end past it marks a pause. A publisher sending one frame per group must state its group ends (`finish_at`), or those groups are not listed.

## 0.5 -> 0.22

### `Broadcaster::new` returns a cloneable handle and its `Driver`

`Broadcaster::new(source, config)` no longer awaits or fails, and returns `(Broadcaster, Driver)` instead of `Result<Arc<Broadcaster>>`: drop the `.await?`.
`Broadcaster` is a cheap handle: clone it instead of an `Arc`. `Server::broadcaster` returns `Option<Broadcaster>`.
The export no longer spawns its background work: run the driver wherever you run tasks, for example `tokio::spawn(driver.run())`, or poll it with `Driver::poll`.
Nothing is watched until it runs.
A rendition whose sibling broadcast ends now ends its playlist instead of rebinding to a replacement.

```rust
let (broadcaster, driver) = moq_hls::export::Broadcaster::new(source, config);
tokio::spawn(driver.run());
```

### `Server` takes its own config and per-request options ([#10343](https://github.com/moq-dev/moq/pull/10343))

`Server::new(origin, config)` takes a `server::Config` instead of an `export::Config`: pass `export_config.into()`, or `Default::default()` as before.
`Server::respond(&route, query)` is `Server::respond(&route, server::Request::new(query))`.
`export::Rendition::segment` takes `self: &Arc<Self>`, which the `Arc<Rendition>` that `Broadcaster::rendition` returns already is.

`Server` now stops following a broadcast no request touched for the playlist window plus 30 s, so an idle broadcast stops costing its subscriptions.
A closed identity's URLs keep serving until its path idles, where they used to answer 404 at once, and refusals carry a text body.
A `Broadcaster` from `Server::broadcaster` keeps its path followed while it or a clone lives.

### Rendition URLs name the publisher identity

`Server` follows each identity that takes over a broadcast, and every URL the master playlist and DASH manifest list now sits under that identity's token: `/{broadcast}/@{token}/{kind}/{rendition}/...` instead of `/{broadcast}/{kind}/{rendition}/...`, where the token is `export::token(identity)`.
`server::Route` and `server::Resource` are `export::Route` and `export::Resource`; `Route::parse` refuses the old layout, `Route::broadcast` is a `moq_net::Path`, and `Resource::{Media, Init, Segment}` carry the `token` they name.
`Broadcaster::master_playlist` and `Broadcaster::manifest` render the new layout.
An embedder that answers through `Server::respond` needs no change; one that routes rendition URLs itself must percent-decode the token after splitting the `@{token}` segment from the path.
Token delimiters such as `/`, `?`, `%`, and `#` are percent-encoded, just like rendition names.

### Segment requests carry a timeline reference

`export::Rendition::segment(n)` is `segment(&segments::Id)`, and `Rendition::init()` is `init(hash)`.
Take both from the request: `export::Route::parse` yields `Resource::Segment { segment, .. }` and `Resource::Init { hash, .. }`.
Media playlist segment URIs gain a tag before the number, after any generation prefix: `seg/{n}.m4s` becomes `seg/{tag}.{n}.m4s`, and DASH addresses segments as `seg/{tag}.t{pts}.m4s`.

### Renditions number their media on the join interval

Each rendition reads its media track and numbers its groups into segments on the grid of the catalog's `sync.interval`, from each group's first frame timestamp; a broadcast without the interval gets no playlists.
Every rendition shares the grid's segment numbers while cutting at its own groups, and a grid slot no group starts a segment in is listed as a gap.
`Rendition::track()` names the media track it reads.
A failed media track reports `Error::MediaFailed { track, source }`.
A segment is the smallest whole multiple of the interval that is at least a second long, and `EXT-X-TARGETDURATION` is twice that, rounded up to whole seconds.
Each rendition counts its own discontinuities, which start only where its timestamps go back or at a reconfigure's hand-over, so `Segment::discontinuity` from two renditions' cursors can differ.
The DASH manifest has one period, with `t` and `d` in milliseconds, and no `segmentAlignment`.
Segment URL tags hash each rendition's media track, the interval, and its config, so every URL changes once, and a reconfigured rendition lists its later segments under new URLs.

### Playlists are bounded (#4978)

Every rendition's playlist lists a capped window: `export::Config::window` of media, and never more than 256 segments, for durable timelines too.
`master.m3u8` lists a video rendition only once a segment starts at a sync point, and answers 404 until one can start.

### A rendition waits for the join interval ([#6009](https://github.com/moq-dev/moq/pull/6009))

`export::Broadcaster::rendition` and the `renditions()` cursor's `Event::Added` see a rendition only once the catalog declares `sync.interval`, not as soon as its init is known.
An unhinted publisher measures that interval over its first second or group, so feed media until then instead of waiting for `Added` or `Rendition::init` first.

### HTTP HLS lists includes without starting their media

`Server` follows the root catalog's includes and lists their renditions from their catalogs, on the root catalog's join interval and clock.
Include media starts only when requested and stops once responses finish and it idles for the longer of three target durations and the playlist window plus one target duration.
Their URLs carry both identity tokens:
`@{token}/include/{id}/{kind}/{rendition}/@{include-token}/...`.
`export::Route::include` (an `Option<export::Include { id, token }>`) identifies that include; the `Resource`'s `token` still names the parent broadcast's identity.
Embedders using `Server::respond` need no routing change.
DASH, `Broadcaster::new`, and the recorder cursor continue serving the broadcast's own renditions only.

### A failed timeline fails its listings

`export::Broadcaster::manifest` and `export::Rendition::media_playlist` return `Result<Option<String>>`.
Answer `Err(Error::MediaFailed { .. })` with an uncacheable error instead of serving a playlist: the server router uses 403 for a wrapped authorization denial and 500 otherwise, both with `Cache-Control: no-store`.
`Rendition::playlist` fails the same way.
A failed timeline no longer ends a playlist with `EXT-X-ENDLIST` or turns the DASH manifest `static`; only a clean finish does.
A rendition whose own timeline failed is left out of the manifest and master playlist, while its siblings keep serving.

```rust
match rendition.media_playlist(query) {
	Ok(Some(playlist)) => { /* serve it */ }
	Ok(None) => { /* not ready yet: 404 */ }
	Err(err) if err.is_denied() => { /* a denied reference: 403, no-store */ }
	Err(err) => { /* the export failed: 5xx, no-store */ }
}
```

### A failed catalog fails listings and cursors with `CatalogFailed`

A catalog stream that ends in an error now fails every rendition's playlist, manifest, and recording cursor with `Error::CatalogFailed { source }` instead of the raw `source`.
Before, a recording cursor returned the raw network error (such as an unroutable broadcast) when the catalog failed before the reference timeline did, so a caller could not tell that final failure from a retryable fetch error.
Match `CatalogFailed` wherever you match `MediaFailed`, and look through `source` for the underlying error.

### Denied broadcast references report authorization failure

A rendition whose referenced broadcast is outside the source origin's scope now returns `Error::Mux(moq_mux::Error::Moq(moq_net::Error::Stream(moq_net::StreamError::Unauthorized)))` from playlist, init, and segment reads, and from the segment cursor, instead of behaving like missing media; `Error::is_denied()` tests for it.
`Broadcaster::ready` and `Rendition::playable` settle on that refusal.
Embedders should answer it with an uncacheable 403; the HTTP server does so automatically.
Allowed renditions keep serving, and missing or disconnected media remains 404.

### Recording cursors fail instead of ending short ([#6600](https://github.com/moq-dev/moq/pull/6600))

`export::renditions::Consumer::next` returns `Result<Option<Event>>` instead of `Option<Event>`: write `while let Some(event) = cursor.next().await? { .. }`.
Finalize a recording only after the rendition cursor and every segment cursor return `Ok(None)`; closing or dropping an unfinished broadcaster returns `Error::IncompleteRecording`.
Segment cursors report `Error::IncompleteRecording`, `Error::RecordingLagged`, or `Error::SegmentUnavailable { segment }` instead of completing or skipping lost media: mark the recording truncated on those or on `MediaFailed`.
A fetch or transmux error leaves the cursor in place, so call `next()` again to retry.

### A failed timeline fails the segment cursor

`export::segments::Consumer::next` returns `Err(Error::MediaFailed { .. })` once a failed track's covered segments drain, instead of `Ok(None)`.
`Ok(None)` now means only a clean end, so finalize a recording there, and mark it truncated on the error.

```rust
match cursor.next().await {
	Ok(Some(segment)) => { /* store it */ }
	Ok(None) => { /* complete: finalize the recording */ }
	Err(Error::MediaFailed { .. }) => { /* truncated: every later call fails the same */ }
	Err(err) => { /* a fetch failed: call next() again to retry it */ }
}
```

### The segment cursor yields gaps

`export::segments::Consumer::next` yields a segment the rendition has no media for (an `EXT-X-GAP`) instead of skipping it, so a recorder can tell a declared gap from rows it missed.
`Segment::media` is now `Option<Bytes>`, `None` for a gap. Write a gap entry for `None`, or skip it to keep the old behavior.

### Discontinuities are absolute sequences

`export::segments::Segment::discontinuity` is a `u64` sequence, absolute within one `Broadcaster`, instead of a `bool` or a per-cursor count.
Store the value with each segment and use the first retained one as `EXT-X-DISCONTINUITY-SEQUENCE`.
A new `Broadcaster` starts a new sequence namespace: start a new recording, or map its sequences behind a discontinuity.

### Media indexing counts toward no stats session

A `Broadcaster` subscribes to each rendition's media to index it, and those subscriptions are now unmetered: an origin metered with `with_stats` no longer counts the index's `bytes`, `frames`, `groups`, subscriptions, or viewer refcount.
The catalog subscription and the segments and inits clients fetch still count. No code change is needed.

### HLS import unwraps fMP4 to Legacy (#6250)

`import::Import` now publishes one `Legacy` frame per sample instead of one `Cmaf` frame per fragment.
Set `import::Config::cmaf` to keep publishing CMAF.

### An ended playlist ends the import

`import::Import::run` returns `Ok(())` once every rendition's playlist carries `EXT-X-ENDLIST` and its last segment is imported, instead of polling forever.
A playlist that has already ended (`EXT-X-ENDLIST`) when a rendition first sees it is refused with the new `Error::PlaylistEnded`, from `init` and `run` alike, instead of importing its last three segments.
Call `Import::finish` then, and hold the `Finished` handle it returns, which owns the finished tracks, with `moq_mux::Linger` so subscribers that arrive late still get the tail.

```rust
import.run().await?;
let finished = import.finish()?;
moq_mux::Linger::new([broadcast], finished, moq_mux::Linger::DEFAULT).wait().await;
```

### A timestamp rewind ends the import (#6426)

`import::Import::init` and `run` fail with `Error::Decode { rendition, source }` when a rendition's timestamps go backwards, such as a reset at an `EXT-X-DISCONTINUITY` under the same `EXT-X-MAP`.
`run` used to retry it, then evict the rendition and rejoin it as fresh tracks.
Treat the error as final and import the restarted source as a new broadcast.

### `import::Import::abort` is removed ([#10616](https://github.com/moq-dev/moq/pull/10616))

Drop the `Import` instead of calling `abort(err)`: its tracks and catalog end unfinished, so readers see the publisher go rather than your error.
A rendition that fails to finish makes `Import::finish` fail, dropping every track and the catalog unfinished in the same way.

### `import::Config::client` is removed ([#6374](https://github.com/moq-dev/moq/pull/6374))

The importer builds its own HTTP client, with a redirect policy that keeps every hop on the playlist's origin, so a caller can no longer supply a `reqwest::Client`.
Drop the field. An origin that needs credentials or custom headers is not supported; front it with a proxy on the same origin.

### `Error::Reqwest` is `Error::Http` ([#10687](https://github.com/moq-dev/moq/pull/10687))

`Error::Reqwest(Arc<reqwest::Error>)` is `Error::Http`, which holds an opaque error, and `?` no longer converts a `reqwest::Error` into `moq_hls::Error`.
Read the HTTP status with `Error::status()`, and map your own `reqwest` errors before returning them as a `moq_hls::Error`.

### `moq_hls::axum` is removed ([#8247](https://github.com/moq-dev/moq/pull/8247))

Depend on `axum` directly, at the version moq-hls uses, to name the `Router` that `Server::router` returns.

### The gateways need the `async` feature

The `import` and `export` modules compile only with the new `async` Cargo feature, which the default `server` feature enables.
With `default-features = false`, enable it to keep them: `moq-hls = { version = "...", default-features = false, features = ["async"] }`.
Nothing else changes for a build with `server`.

The export waits have polls for a caller that drives them itself: `Broadcaster::poll_closed` and `poll_ready`, `Rendition::poll_playable`, and `poll_next` on the `renditions::Consumer` and `segments::Consumer` cursors.
A `segments::Consumer::next` dropped mid-fetch leaves that fetch to the next call, which resumes it rather than starting over.
