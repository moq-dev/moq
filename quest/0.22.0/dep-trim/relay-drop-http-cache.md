# [S] Replace http-cache-reqwest and reqwest-middleware in moq-relay

## Goal

`moq-relay` drops `http-cache-reqwest` (`1.0.0-alpha.11`) and `reqwest-middleware`
(`0.5.2`) and caches `--cluster-api-url` directly on `reqwest::Client` using a small
in-memory single-URL conditional GET cache (`Cache-Control: max-age`, `ETag`,
`Last-Modified`, `304 Not Modified`), removing 17 crates from `moq-relay` (including a
prerelease alpha, `moka`, `postcard`, duplicate `embedded-io`, and one of two
`parking_lot 0.12` edges) with zero public API or behavior regressions.

Non-goals: general multi-URL RFC 9111 HTTP caching or changing `--cluster-api-url`
TLS, redirect, or loopback proxy semantics.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ delete
`http-cache-reqwest` and `reqwest-middleware` from `rs/moq-relay/Cargo.toml:55,75`
and replace the single-URL peer-list cache in `rs/moq-relay/src/http_client.rs` and
`rs/moq-relay/src/cluster.rs:3501-3606` with a <50-line conditional GET cache on
plain `reqwest::Client` (rejected: keeping the alpha middleware stack).

Implementation:

1. In `rs/moq-relay/src/http_client.rs`, return a plain `reqwest::Client` (or a thin
   crate-private `CachedClient` wrapper around `reqwest::Client` holding one cached
   entry: `{ url, body, etag, last_modified, fresh_until }` behind a single mutex or
   owned by `run_connect_api_http` without locking at all).
2. Honor the behavior `cluster.rs` and `cluster/api.rs` rely on:
   - While `fresh_until` (parsed from `Cache-Control: max-age=N`, unless `no-cache`
     or `no-store` is set) has not elapsed, return the cached body without an HTTP
     round-trip.
   - Otherwise issue a GET sending `If-None-Match` (if cached `ETag`) and/or
     `If-Modified-Since` (if cached `Last-Modified`).
   - On `304 Not Modified`, refresh `fresh_until` from the response's `Cache-Control`
     and return the cached body; on `200 OK`, replace the cached entry unless
     `Cache-Control: no-store`.
   - On transport or non-2xx error, return the error (matching `cluster.rs:3516`, which
     already keeps the current peer set on fetch failure; optionally respect
     `stale-if-error` if present).
3. Remove `http-cache-reqwest` and `reqwest-middleware` from `rs/moq-relay/Cargo.toml`,
   regenerate `Cargo.lock`, `rs/workspace-hack/Cargo.toml` (`cargo hakari generate`),
   and `rs/Cargo.nix`, and verify `http-cache`, `http-cache-reqwest`,
   `http-cache-semantics`, `http-serde`, `reqwest-middleware`, `moka`, `postcard`,
   `cobs`, and both `embedded-io` versions drop from `Cargo.lock`.
4. Add unit tests in `rs/moq-relay/src/http_client.rs` covering fresh `max-age` skip,
   `ETag`/`304` revalidation, `Last-Modified`/`304`, `no-store`, and preserving
   existing redirect/loopback/mTLS tests. Run `cargo nextest run -p moq-relay` and
   `just ci`.

Public API: none. Wire: none.
