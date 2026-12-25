# [M] Polish package registry metadata, READMEs, and GitHub release/issue surfaces

## Goal

Fix broken images, broken relative links, missing crate READMEs, missing npm discovery metadata, incomplete `docs.rs` feature configuration, missing GitHub issue templates, and sub-component `Latest` release hijacking across all published packages in `moq-dev/moq`, and enforce registry hygiene mechanically in CI so regressions cannot land.

Non-goals: fixing items already owned by [docs-links-and-cleanup](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) (`rs/hang/README.md:19` typo, `js/net/README.md` `@fails-components/webtransport`, `doc/lib/js/net.md:48`), or GitHub web-UI-only repo settings (tracked separately in [github-repo-settings](/quest/0.22.x/adoption/github-repo-settings.md) so this quest has no waiting blockers).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` adoption audit): ✅ include full npm/crates.io/docs.rs/SDK metadata polish + CI lint gate + GitHub issue templates + `make_latest: false` on FFI/plugin releases (`moq-ffi`, `libmoq`, `moq-gst`) so `moq-cli`/`moq-relay` stays GitHub's `Latest` release (rejected: keeping all component workflows marking Latest).

Steps:

1. **npm (`js/*/package.json` and `js/*/README.md`)**:
   - Add targeted `keywords`, package-specific `homepage` (`https://doc.moq.dev/lib/js/<pkg>`), and `bugs` (`https://github.com/moq-dev/moq/issues`) to all 12 published packages (`@moq/{auth,clock,hang,json,libav,msf,net,publish,qmux,room,signals,watch}`); sharpen generic descriptions on `@moq/watch`, `@moq/publish`, and `@moq/signals`.
   - Replace broken GitHub `/blob/` logo URLs (`https://github.com/moq-dev/moq/blob/main/.github/logo.svg`) in all `js/*/README.md` with `https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg` (or `https://doc.moq.dev/logo.svg`) so the hero image renders on `npmjs.com`.
   - Replace all relative markdown links (`../hang`, `../net`, `../../LICENSE-*`, `examples/*.ts`, `../../doc/...`, `../../demo/...`, `INTEGERS.md`, `./package.nix`) in published `js/*/README.md` with absolute `https://doc.moq.dev/...`, `https://www.npmjs.com/package/...`, or `https://github.com/moq-dev/moq/blob/main/...` URLs.
2. **crates.io & docs.rs (`rs/*/Cargo.toml` and `rs/*/README.md`)**:
   - Replace the identical `"Media over QUIC"` `description` on `rs/hang/Cargo.toml`, `rs/moq-relay/Cargo.toml`, and `rs/moq-cli/Cargo.toml` with distinct search-friendly descriptions; add `"moq"` to core crate keywords, expand `kuic` keywords, and add `"command-line-utilities"` to `moq-cli`.
   - Set `homepage` on all published crates (workspace default `https://moq.dev` or crate-specific `https://doc.moq.dev/...`).
   - Add concise `README.md` files (with badges, install/usage snippet, and `doc.moq.dev` link) for the 6 published crates missing one: `moq-audio`, `moq-hls`, `moq-json`, `moq-stats`, `moq-watch`, and `moq-webrtc`. Add badges and `doc.moq.dev` links to `rs/moq-relay/README.md` and `rs/moq-cli/README.md`.
   - Replace all relative markdown links in published `rs/*/README.md` (`hang`, `moq-tokio`, `moq-rtmp`, `moq-srt`, `moq-rtsp`, `moq-transcode`, `moq-uring`, `kixel-net`, `kongest`, `kuic-sock`, `kuic`, `kio`, `libmoq`) with absolute URLs so links work on `crates.io`.
   - Configure `[package.metadata.docs.rs]` on published crates with feature-gated public APIs (`moq-hls`, `moq-webrtc`, `moq-auth`, `moq-audio`, `moq-video`, `moq-watch`, `moq-transcode`, `moq-srt`, `moq-tokio`, `moq-uring`, `qmux`, `kuic`, `moq-relay`) using only features that build cleanly on docs.rs Linux without system C libs, and verify `cargo doc --no-deps` with warnings denied.
3. **Other published SDKs**:
   - Add `Documentation = "https://doc.moq.dev/lib/py/"` and `Issues` to `[project.urls]` in `py/moq-rs/pyproject.toml` and root `pyproject.toml`; point `kt/moq/build.gradle.kts` POM `url` at `https://doc.moq.dev/lib/kt/`.
   - Replace relative links in `swift/README.md`, `kt/README.md`, `go/wrapper/README.md`, `cpp/moq/README.md`, and `c/moq/README.md` with absolute URLs.
4. **GitHub templates & `Latest` release hygiene**:
   - Add `.github/ISSUE_TEMPLATE/bug_report.yml`, `feature_request.yml`, and `config.yml`.
   - Update `sh/gh/release.sh` (`create_release`) so non-binary component tags (`moq-ffi-v*`, `libmoq-v*`, `moq-gst-v*`, `c-v*`, `cpp-v*`, `swift-ffi-v*`) pass `--latest=false` to `gh release create`, keeping `moq-cli` / `moq-relay` as the repository's `Latest` release (add a test in `sh/gh/release.test.sh`).
5. **Mechanical CI enforcement**:
   - In `js/common/package.ts`, fail packaging if a public package lacks non-empty `keywords`, `homepage`, `bugs`, or `README.md`, or if `README.md` contains relative links or `github.com/.../blob/...` `<img>` `src` URLs.
   - Add a fast Python check (with unit test registered in `sh/gh/test.txt` and `quest.toml`) verifying every `publish != false` Rust crate has `README.md`, non-generic `description`, `homepage`, `keywords`, and zero relative markdown links or `/blob/` image URLs in published crate/SDK READMEs.
   - Verify with `just ci` and `just js check`.

Public API: none. Wire: none.

## Related

- [github-repo-settings](/quest/0.22.x/adoption/github-repo-settings.md) - GitHub repo topics and Open Graph image
- [docs-links-and-cleanup](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - complementary `doc/` and governance link checker
