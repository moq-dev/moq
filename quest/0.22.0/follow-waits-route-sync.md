# [S] Hold Rust and JavaScript followers until covering routes sync before resolving a local claim

## Goal

`origin::Consumer::follow` (`rs/moq-net/src/model/follow.rs`, `Following::poll_available`) and JavaScript `Origin.follow` (`js/net/src/origin.ts`) resolve the first identity only once every session covering the path has delivered its initial announcements, as `origin::Consumer::request` does since [moq-dev/moq#11600](https://github.com/moq-dev/moq/pull/11600), so a costly or full local claim replayed as the first `Start` is neither asked nor left to refuse while a cheaper peer route is about to arrive.

Non-goals: delaying later takeovers once synced, or changing `Routes::poll_synced`.

## Plan

- `Following` resolves through `Consumer::routing` with no `discovery`, so the sync gate `Requesting::poll_ok` applies to a request never covers it. Gate its first resolution on `Follow::poll_sources_synced` (added by moq-dev/moq#11600), which `Following` already owns.
- JavaScript followers currently bypass the request wait in `#resolve`. Gate first resolution on covering sessions delivering initial announcements, excluding offline reconnect holds. Keep identity pins immediate in both languages.
- Paused-clock tests in `rs/moq-net` and `js/net`: a costly local claim plus a cheaper peer claim arriving before sync hands out the peer's identity without asking the local claim; a local-only follow resolves once sync lands; an already-synced follow resolves without waiting.
