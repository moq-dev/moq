# [XS] Switch public demo references from bbb.hang to tos.hang

## Goal

Update public quickstart docs and live demo snippets in `moq-dev/moq` to point at `https://cdn.moq.dev/demo` `tos.hang` (Tears of Steel) instead of `bbb.hang` once `demo/tos.hang` is live on `cdn.moq.dev`, so copy-pasteable examples keep working when `demo/bbb.hang` is retired.

Non-goals: rewriting local-dev recipes that publish `bbb.hang` locally, changing catalog-format unit tests or codec fixtures, or modifying archival audio-quality trace docs and recording fixtures.

## Plan

Once `demo/tos.hang` is live on `cdn.moq.dev`, update the public demo references below without running a blind repo-wide replace:

- **Update**:
  - `README.md:25` (`<moq-watch url="https://cdn.moq.dev/demo" name="bbb.hang" muted>` -> `tos.hang`), `README.md:30` (`"That is Big Buck Bunny, live from a public relay."` -> Tears of Steel), `README.md:36` (`https://moq.dev/watch?project=demo&name=bbb.hang` -> `tos.hang`), and `README.md:49` (`moq --connect https://cdn.moq.dev/demo --broadcast bbb.hang play --render terminal` -> `tos.hang`).
  - `doc/lib/js/index.md:40` (`<moq-watch url="https://cdn.moq.dev/demo" name="bbb.hang" muted>` -> `tos.hang`).
  - `doc/bin/gstreamer.md:19` (`moqsrc name=s url=https://cdn.moq.dev/demo broadcast=bbb.hang \` -> `tos.hang`).
  - `rs/moq-gst/README.md:49` (`moqsrc name=s url=https://cdn.moq.dev/demo broadcast=bbb.hang \` -> `tos.hang`); keep the separate static `https://vid.moq.dev/bbb.mp4` local-publish example at `rs/moq-gst/README.md:54-60` untouched.
  - `quest/0.23.x/web-latency-lab-and-compose.md:25` (if still present and pointing at `bbb.hang` from `https://cdn.moq.dev/demo`).
- **Keep untouched**:
  - Local-dev recipes (`demo/justfile:59`, `sh/demo/run.sh:21-23`, `doc/setup/index.md:47`, `doc/setup/dev.md:22`, `doc/bin/demo.md:13`, `doc/bin/inspect.md:32-34`, `doc/bin/relay/http.md:22`, `quest/0.23.x/try-watch-archive-rewind.md:18-28`).
  - Unit tests and catalog-format examples (`js/hang/src/catalog/format.ts:4`, `rs/moq-mux/src/catalog/format.rs:4,61-62`, `rs/moq-ffi/src/test/mod.rs:374,380`).
  - Archival audio-quality fixtures and docs (`test/audio-quality/record.sh:83-84`, `test/audio-quality/README.md:368`, `test/justfile:213`, `test/audio-quality/clients/js/record.ts:8`, `test/audio-quality/clients/js/src/recorder.ts:12`); do not rewrite archival trace docs or blindly global-replace.
- **Verification**: verify `curl -fsS https://cdn.moq.dev/fetch/demo/tos.hang/catalog.json | jq` returns HTTP 200 with both video and audio tracks (and spot-check `tos.hang` playback on the updated CLI/GStreamer/watch paths where available), then run `just check`.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq.dev: `demo/tos.hang` goes live on `cdn.moq.dev` ([moq-dev/moq.dev#428](https://github.com/moq-dev/moq.dev/issues/428)). Verify by running `curl -fsS https://cdn.moq.dev/fetch/demo/tos.hang/catalog.json | jq` and confirming HTTP 200 with both video and audio tracks (currently HTTP 404 while `demo/bbb.hang` returns 200).

## Related

- [moq-dev/moq.dev#428](https://github.com/moq-dev/moq.dev/issues/428) - downstream cutover of public demo references to `demo/tos.hang`

## Closes

- [#14905](https://github.com/moq-dev/moq/issues/14905)
