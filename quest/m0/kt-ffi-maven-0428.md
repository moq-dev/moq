# [S] Kotlin moq-ffi releases fit Maven Central's publishing limits

## Goal

No `dev.moq:moq-ffi` publish is refused for Maven Central's monthly limits:
Kotlin releases ship at a cadence that fits the limits Usage Center shows for
`dev.moq`, and
`https://repo1.maven.org/maven2/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom`
returns 200.

## Plan

Cause: the portal rejected deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`
from the `moq-ffi-v0.4.28` run
([45138049265](https://github.com/moq-dev/moq/actions/runs/45138049265)) with
"the namespace 'dev.moq' has reached its monthly release size limit. Grace
period ended 2026-11-15. Usage resets 2026-12-01." Gradle shows it as `Failed
to stop service 'maven-central-build-service'`.

Central limits each organization per calendar month; its published 90th
percentiles, likely the defaults, are 78 MB, 7 releases, and 1,167 files. A
`moq-ffi` release is 74 MB (0.4.27: a 40.8 MB JVM jar and a 33.3 MB AAR, seven
native libraries of 9.0 to 10.9 MB compressed), and 6 to 15 `moq-ffi-v*` tags
shipped a month from May to November 2026. Central counts every file it
receives, so per-platform classifiers would not lower the total.

Shrinking the release does not fit that cadence. Two releases a month need
39 MB each, and ten need 7.8 MB. Measured on the `linux-x86-64` release build
of `main` (13.47 MB deflated), with the saving applied to the 0.4.27 release:

| Lever | Library, deflated | Release | Cost |
| --- | --- | --- | --- |
| `strip --strip-all`, ELF only | -5.5% (published 0.4.27) | 71 MB | none at runtime |
| deflate level 9 | -0.7% | 74 MB | none |
| `opt-level = "s"` | -22% | 58 MB | 2.6x CPU per MB at 1 MiB frames |
| `opt-level = "z"` | -26% | 56 MB | 5.3x CPU per MB at 1 MiB frames |
| `"z"` plus ELF strip | -34% | 52 MB | as `"z"` |
| `"z"` with codec crates at 3 | -23% | 58 MB | 6.8x CPU per MB at 1 MiB frames |
| `"z"` on non-codec crates, LTO root at 3 | -12% | 66 MB | not measured |
| `panic = "abort"` | -13% | 65 MB | a caught panic aborts the host app |
| xz-compressed JVM natives | -30%, JVM only | 62 MB | a custom loader |

`profile.release` already has fat LTO, `codegen-units = 1`, and strips
symbols, except on `moq-ffi` itself, whose symbol table UniFFI's bindgen reads.
`panic = "abort"` is out: `moq-ffi` and `moq-tokio` catch panics to turn them
into errors and to isolate a failed task. The dependencies nothing exposes
(`reqwest`, `notify`, `toml`, `tungstenite`, `regex`) hold about 0.6 MB of
22 MB of code; `moq-net` (5.8 MB) and `std` (4.3 MB) dominate.

So a Kotlin release fits about once a month at any size short of 39 MB.
Implement the cadence the maintainer picks in `release-kt-ffi.yml` and
`release-shared-ffi.yml`; the wrapper `dev.moq:moq` floats on a version range,
so it needs no change.

Republish 0.4.28 in December, when the usage resets. It takes December's whole
size budget, so the next `moq-ffi` publish waits for January unless the limits
are raised first.

## Waiting

- Maintainer: how often should `dev.moq:moq-ffi` publish to Maven Central? One release is 74 MB and Central's default limit is about 78 MB a month, so at most one Kotlin release a month fits; `moq-ffi-v*` tags ship 6 to 15 times a month. Shrinking the native libraries cannot change that: the size-tuned builds (`opt-level = "s"` or `"z"`) still need 52 to 58 MB a release and cut 1 MiB frame throughput across the FFI 3 to 7 times.
  - Once a month (Recommended) - a monthly scheduled run publishes the newest `moq-ffi-v*` tag not yet on Central, so Kotlin trails the crate by at most a month and every fix ships within one
  - Only on minor bumps - `moq-ffi-v*.*.0` tags publish and patches do not, the smallest workflow change, but Kotlin waits about two months for fixes and two minor bumps in one month still exceed the limit
  - Every tag, after Sonatype raises the limit - keeps today's cadence, but needs the deferred limit request answered first
- Maintainer (action): deferred by the maintainer on 2026-11-28 in favor of reducing usage; take it only if they revive it. Ask Sonatype to raise the Maven Central monthly publishing limits for namespace `dev.moq` (organization `moq`), since only the namespace owner can file it. Email central-support@sonatype.com with: the namespace and organization; that `dev.moq:moq-ffi` is the open-source Kotlin/Android binding of https://github.com/moq-dev/moq; that each release carries seven native libraries (three Android ABIs, Linux x86_64 and aarch64, macOS aarch64, Windows x86_64), about 74 MB; how often it would publish under the cadence picked above; and that 0.4.28 was refused on 2026-11-23 (deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`). Done when Sonatype confirms and https://central.sonatype.com/publishing/usage?org=moq&namespace=dev.moq shows the raised limits.
- Maintainer (action): deferred by the maintainer on 2026-11-28 until the usage resets on 2026-12-01; publishing uses the `publish` Environment's credentials, which only protected refs reach. Republish `dev.moq:moq-ffi` 0.4.28: first check https://central.sonatype.com/publishing/usage?org=moq&namespace=dev.moq shows at least 75 MB and one release left this month, and drop deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3` at https://central.sonatype.com/publishing/deployments if it is still listed as failed. Then run `gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref moq-ffi-v0.4.28`, follow the run with `gh run watch --repo moq-dev/moq <run-id>`, and check `curl -sI https://repo1.maven.org/maven2/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom` returns 200 (Central can take 30 minutes to sync). `dev.moq:moq` needs no republish: its 0.5.3 is already published.
