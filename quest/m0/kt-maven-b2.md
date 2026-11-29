# [M] Kotlin publishes to maven.moq.dev on Backblaze B2

## Goal

Every `moq-ffi-v*` tag publishes `dev.moq:moq-ffi` (JVM jar and Android AAR)
and the matching `dev.moq:moq` wrapper to a static Maven repository: a public
Backblaze B2 bucket served at `https://maven.moq.dev` through Cloudflare.
Consumers add `maven("https://maven.moq.dev")` to their Gradle repositories.
`moq-ffi` 0.4.28 and every newer tag are on it, and a smoke build resolves
`dev.moq:moq` from it.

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

Guidance, the implementer's to settle:

- Gradle's `maven-publish` can write to `s3://` repositories, and B2 speaks
  S3 (`s3.us-east-005.backblazeb2.com`, as `.github/actions/rust-cache`
  uses). Publish straight to the bucket rather than adding an upload script.
- A published version is immutable: refuse to upload a version whose `.pom`
  already exists, and give CI a B2 application key scoped to the bucket that
  can write but not delete. Keep the GPG signatures and checksums Gradle
  writes, since the signing key already exists.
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
  allows fixes), so 0.4.x tags publish now instead of failing at Central, then
  dispatch it for 0.4.28.

Public API: none. Packaging: breaking for Kotlin consumers, who add the
repository line; say so in the PR's Impact.

## Related

- [Shrink moq-ffi's native libraries](/quest/m2/ffi-size.md) - smaller downloads, no longer needed to fit a publishing limit
