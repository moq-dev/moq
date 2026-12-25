# [S] Replace s3s and s3s-fs dev-dependencies in moq-archive with axum fake

## Goal

`moq-archive` removes `s3s 0.17` and `s3s-fs 0.17` from `[dev-dependencies]` and
drives `rs/moq-archive/src/producer/backends.rs`'s S3 HTTP integration tests against
a minimal `axum` fake S3 endpoint, eliminating 32 exclusive crates from `Cargo.lock`
and `rs/Cargo.nix` (including duplicate `phf 0.14`, duplicate `sha2 0.11`,
`backtrace`/`gimli`/`object`, and `s3s-test`'s `clap` edge) while keeping full
HTTP/URL-encoding/conditional-PUT test coverage through `object_store::aws::AmazonS3`.

Non-goals: implementing a general S3 server or weakening any S3 backend assertion in
`backends.rs`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` dependency audit): ✅ delete `s3s` and
`s3s-fs` from `rs/moq-archive/Cargo.toml:40-41` and replace `Server` in
`rs/moq-archive/src/producer/backends.rs:288-353` with a ~60-line `axum` handler
backed by an in-memory `BTreeMap<String, (Bytes, String /* etag */)>` (rejected:
keeping 32 exclusive dev crates for one test helper).

Implementation:

1. In `rs/moq-archive/src/producer/backends.rs`, replace `S3ServiceBuilder::new(s3s_fs::FileSystem::new(...))`
   inside `Server::new(limited: bool)` with a direct `axum::Router` fallback handler
   backed by `Arc<Mutex<BTreeMap<String, Bytes>>>` (or `TempDir`) implementing only
   what `object_store::aws::AmazonS3` exercises in `backends.rs`:
   - `PUT /archive/{*key}`: enforce `If-None-Match: *` (`501 Not Implemented` when
     `limited`, `412 Precondition Failed` if key exists, else store and return `200`
     with deterministic `ETag`), and record each `Request { method, uri, conditional }`.
   - `GET /archive/{*key}` / `HEAD /archive/{*key}`: return stored bytes (and
     `Content-Length` + `ETag`), or `403 Forbidden` when `limited` else `404 Not Found`.
   - `GET /archive?list-type=2&prefix=...`: return minimal S3 `ListBucketResult` XML
     (`Key`, `Size`, `ETag`, `LastModified`) filtered by decoded `prefix`, preserving
     double-encoded key handling (e.g. `chat%252Ejson` -> `chat%2Ejson`).
2. Remove `s3s` and `s3s-fs` from `rs/moq-archive/Cargo.toml:40-41`, regenerate
   `Cargo.lock`, `rs/workspace-hack/Cargo.toml`, and `rs/Cargo.nix`, and verify all
   32 exclusive crates (`s3s*`, `phf 0.14`, `sha2 0.11`, `addr2line`, `backtrace`,
   `gimli`, `object`, `base64-simd`, `hex-simd`, `const-str*`, etc.) drop from
   `Cargo.lock`.
3. Run `cargo nextest run -p moq-archive` and `just ci`.

Public API: none (dev-only). Wire: none.

## Related

- [Migrate moq-shaper and xtask off clap onto usage-rs](/quest/0.22.0/dep-trim/cli-clap-to-usage.md) - removes the workspace's direct `clap` dependencies alongside `s3s-test`'s transitive `clap` edge
