# [M] Kotlin moq-ffi releases fit Maven Central's publishing limits

## Goal

No `dev.moq:moq-ffi` publish is refused for Maven Central's monthly limits.
Kotlin publishes once a month through `release-kt.yml`, and before the
`0.22.0` cut, Usage Center shows `dev.moq` limits with room for the cut's
Kotlin release in the month it lands.

## Plan

Cause: the portal rejected deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`
from the `moq-ffi-v0.4.28` run
([45138049265](https://github.com/moq-dev/moq/actions/runs/45138049265)) with
"the namespace 'dev.moq' has reached its monthly release size limit. Grace
period ended 2026-11-15. Usage resets 2026-12-01." Gradle shows it as `Failed
to stop service 'maven-central-build-service'`.

Central limits each organization per calendar month; its published 90th
percentiles, likely the defaults, are 78 MB, 7 releases, and 1,167 files. A
`moq-ffi` release from `release` is 74 MB (0.4.27: a 40.8 MB JVM jar and a
33.3 MB AAR), and 6 to 15 `moq-ffi-v*` tags shipped a month from May to
November 2026. Central counts every file it receives, so per-platform
classifiers would not lower the total.

Decided 2026-11-28 (maintainer): ✅ publish Kotlin once a month (rejected:
only on minor bumps; every tag, after Sonatype raises the limit). Each tag's
Release FFI run packages Kotlin without publishing it. On the 1st,
`release-kt.yml` dispatches `release-kt-ffi.yml` on the newest `moq-ffi-v*`
tag unless Maven Central has it. That run publishes the bindings and then
calls `release-kt-lib.yml` for the tag's `dev.moq:moq` wrapper, and fails,
with an alert, if either half does; a manual dispatch of `release-kt.yml`
retries it. The wrapper keeps its own push trigger on `release`: it is 0.3 MB,
versioned by hand, and publishes there only against bindings already on
Central.

Decided 2026-11-28 (maintainer): ✅ keep the monthly run to one bindings
publish followed by its tag's wrapper, with manual recovery (rejected: a daily
check that publishes whatever wrapper is missing, from `release` or an older
published tag, whose fallbacks could skip an eligible wrapper or publish stale
source under a pending version).

Tags take the new workflows when the cut merges `main` into `release`. Until
then, `release`'s per-tag publish keeps running and is refused once a month's
budget is spent, while the monthly run publishes the newest tag with that
tag's own `release-kt-ffi.yml`, which does not call the wrapper: dispatch
`release-kt-lib.yml` on `release` after it.

The cut grows the release: `main`'s Kotlin package is 91.4 MB (Nightly run
46184281161's `kotlin-package`), about 13% from unwinding, which
[#5447](https://github.com/moq-dev/moq/pull/5447) turned on to contain
panics, and the rest from code since 0.4.27. That is above 78 MB, so after
the cut even one Kotlin release a month is refused under the default limits.
Shrinking does not close that gap without a throughput cost (measured on
`main`'s `linux-x86-64` release library, 13.47 MB deflated):

| Lever | Library, deflated | Cost |
| --- | --- | --- |
| strip symbols, ELF and Mach-O | -6% (5.1 MB a release) | none at runtime |
| deflate level 9 | -0.7% | none |
| `opt-level = "s"` | -22% | 2.6x CPU per MB at 1 MiB frames |
| `opt-level = "z"` | -26% | 5.3x CPU per MB at 1 MiB frames |
| `"z"` with codec crates at 3 | -23% | 6.8x CPU per MB at 1 MiB frames |
| `"z"` on non-codec crates, LTO root at 3 | -12% | not measured |
| `panic = "abort"` | -13% | a caught panic aborts the host app |
| xz-compressed JVM natives | -30%, JVM only | a custom loader |

Decided 2026-11-28 (maintainer): ✅ land
[ffi-size](/quest/m2/ffi-size.md)'s reductions, which keep throughput, before
the cut, and ask Sonatype for a higher limit, since a release stays over
78 MB: about 84 MB after them, since the bindings keep `moq-transport`
(rejected: dropping the x86_64 Android ABI, which costs
emulators and x86 Chromebooks the binding).

Decided 2026-11-28 (maintainer), superseding the rejection above: ✅ drop
Android x86_64 in [ffi-size](/quest/m2/ffi-size.md) (rejected: keep one
library with every ABI; a network-only variant; splitting moq-ffi). Its two
AAR entries are 13.4 MB deflated (`libmoq_ffi.so` 12.95 MB and
`libc++_shared.so` 0.48 MB in Nightly run 46201248362's `kotlin-package`),
so with ffi-size's reductions a release projects to about 71 MB, under the
78 MB default with about 7 MB to spare. The higher limit becomes optional:
headroom for growth, or for more than one release a month.

An agent deletes this quest once Usage Center shows room for the cut's Kotlin
release in the month it lands, under every limit.

## Waiting

- Maintainer (action): optional now. With `ffi-size`'s reductions and Android x86_64 dropped, a Kotlin release projects to about 71 MB, under the 78 MB default, so the cut no longer needs this; file it for headroom or to publish more than once a month. Ask Sonatype to raise the Maven Central monthly publishing limits for namespace `dev.moq` (organization `moq`), since only the namespace owner can file it. Email central-support@sonatype.com with: the namespace and organization; that `dev.moq:moq-ffi` is the open-source Kotlin/Android binding of https://github.com/moq-dev/moq; that each release carries six native libraries (Android arm64 and armv7, Linux x86_64 and aarch64, macOS aarch64, Windows x86_64), making each release about 71 MB from the next one on; that it now publishes once a month; and that 0.4.28 was refused on 2026-11-23 (deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`). Done when Sonatype confirms and https://central.sonatype.com/publishing/usage?org=moq&namespace=dev.moq shows the raised limits.
- Maintainer (action): deferred by the maintainer on 2026-11-28 until the usage resets on 2026-12-01; publishing uses the `publish` Environment's credentials, which only protected refs reach. Skip it if `release-kt.yml` is on `main` by then and its December 1st run published the newest `moq-ffi` tag to Maven Central, which supersedes 0.4.28 for every consumer, since the wrapper floats on a version range. Otherwise republish `dev.moq:moq-ffi` 0.4.28: first check https://central.sonatype.com/publishing/usage?org=moq&namespace=dev.moq shows at least 75 MB and one release left this month, and drop deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3` at https://central.sonatype.com/publishing/deployments if it is still listed as failed. Then run `gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref moq-ffi-v0.4.28`, follow the run with `gh run watch --repo moq-dev/moq <run-id>`, and check `curl -sI https://repo1.maven.org/maven2/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom` returns 200 (Central can take 30 minutes to sync).

## Related

- [Shrink moq-ffi's native libraries](/quest/m2/ffi-size.md) - the size reductions that keep throughput
