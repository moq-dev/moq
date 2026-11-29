# [M] Kotlin publishes to maven.moq.dev on Backblaze B2

## Goal

Every `moq-ffi-v*` tag publishes `dev.moq:moq-ffi` (JVM jar and Android AAR)
and the matching `dev.moq:moq` wrapper to a static Maven repository: a public
Backblaze B2 bucket served at `https://maven.moq.dev` through Cloudflare.
Consumers add `maven("https://maven.moq.dev")` to their Gradle repositories.
`moq-ffi` 0.4.28 and every newer tag are on it, and the existing Kotlin smoke
lane resolves the exact version each release just published, only from
`maven.moq.dev`, so it fails when that B2 release is missing or incomplete
instead of passing on an earlier one.

Maven Central publishing stops: the Sonatype portal and signing steps, the
monthly `release-kt.yml` run from
[moq-dev/moq#9881](https://github.com/moq-dev/moq/pull/9881), and its
secrets' uses are removed. Versions already on Central stay there, since Central
never deletes. The README, `doc/lib/kt.md` and the `0.22` migration note give
the repository line.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`):

- ✅ Self-host a static Maven repository (rejected: staying on Maven Central
  and asking Sonatype to raise `dev.moq`'s 78 MB and 7-release monthly
  limits, which refused 0.4.28 and which a 0.22 release, about 84 MB even
  after [ffi-size](/quest/m2/ffi-size.md), would exceed again).
- ✅ Backblaze B2 (rejected: Cloudflare R2, as go.moq.dev uses), since Kixel
  has Backblaze credits, and the mbx and Nix caches already use B2.
- ✅ Stop publishing to Maven Central (rejected: a monthly Central mirror
  beside it, which keeps two pipelines).
- ✅ Publish on every `moq-ffi-v*` tag again (rejected: #9881's monthly
  cadence, whose only reason was Central's limits).
- ✅ Keep shipping the Android x86_64 ABI (rejected: dropping it, which only
  served Central's size limit).
- ✅ ffi-size no longer gates the cut, so it belongs in m3 (rejected: keeping
  it in m2). [moq-dev/moq#9900](https://github.com/moq-dev/moq/pull/9900)
  claims it and deletes it on landing; if that PR hasn't landed by the cut,
  release its claim and `quest mv` it to `quest/m3/`.

Guidance, the implementer's to settle:

- Gradle's `maven-publish` can write to `s3://` repositories, and B2 speaks
  S3 (`s3.us-east-005.backblazeb2.com`, as `.github/actions/rust-cache`
  uses). Prefer it, or the S3 CLI, for the staged upload below over a bespoke
  uploader.
- A published version is immutable, and a failed upload is resumable. Stage
  the whole release first (every publication: the `moq-ffi` root, its JVM and
  Android variants, and the wrapper) into a local Maven directory, then upload
  that bundle: every artifact file first, every `maven-metadata.xml` last. A
  version counts as published only once every publication's metadata lists
  it. Artifact files (jars, AARs, POMs, `.module`, signatures, checksums) are
  immutable: a retry uploads the same staged bundle, and a file already
  present must match its checksum or the run fails. `maven-metadata.xml` is
  the one file rewritten, by merging the new version into the existing list,
  never dropping one, together with its own checksum files. A version that every metadata file already lists is
  refused.
- The `dev.moq:moq` wrapper is versioned by hand, so most `moq-ffi` tags
  carry a wrapper version that's already published. Publish the wrapper only
  when its version is new. It counts as reused when its version is already in
  the wrapper's `maven-metadata.xml`, and is then skipped; reused with
  different bytes fails the run. Give CI a B2
  application key scoped to the bucket that can write but not delete. Keep
  the GPG signatures and checksums Gradle writes, since the signing key
  already exists.
- Serve `maven.moq.dev` through Cloudflare (proxied, so egress is free under
  the Bandwidth Alliance), rewriting paths onto the bucket's
  `/file/<bucket>/` URL. Create the bucket, the scoped key, and the DNS record
  with Kixel's `b2-key-id`/`b2-key` and `cloudflare-admin-token` from `bws`;
  if a credential lacks the permission, that step becomes a
  `Maintainer (action):` item.
- Keep the write key in the `publish` Environment, which only protected refs
  reach, and keep the existing failure alert (`.alert.yml`) on the publish
  workflow.
- `release` still runs the Central workflows until the cut merges `main`
  into it. Backport the new publish workflow to `release` (`RELEASE.md`
  allows fixes), so 0.4.x tags publish now instead of failing at Central.
  Dispatching on a tag runs that tag's own workflow, which still targets
  Central, so the backfill runs the new publisher from a protected ref with
  the tag as an input and builds (or downloads the Release FFI artifacts of)
  that tag; use it for 0.4.28.

Public API: none. Packaging: breaking for Kotlin consumers, who add the
repository line; say so in the PR's Impact.

## Related

- [Shrink moq-ffi's native libraries](/quest/m2/ffi-size.md) - smaller downloads; no longer a cut gate, since this quest removes the publishing limit it served
