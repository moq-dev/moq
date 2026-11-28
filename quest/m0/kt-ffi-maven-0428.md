# [XS] Kotlin moq-ffi 0.4.28 missing from Maven Central

## Goal

`dev.moq:moq-ffi` publishes to Maven Central for every `moq-ffi-v*` tag:
Usage Center shows `dev.moq` publishing limits that cover its release cadence, and
`https://repo1.maven.org/maven2/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom`
returns 200.

## Plan

Cause: the portal rejected deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`
from the `moq-ffi-v0.4.28` run
([45138049265](https://github.com/moq-dev/moq/actions/runs/45138049265)) with
"the namespace 'dev.moq' has reached its monthly release size limit. Grace
period ended 2026-11-15. Usage resets 2026-12-01." Gradle shows it as `Failed
to stop service 'maven-central-build-service'`. A `moq-ffi` release is about
74 MB of native libraries, and 8 to 10 `moq-ffi-v*` tags ship a month, against
default limits near 78 MB and 7 releases a month, so only a raised limit fixes
it (`kt/README.md`, Publishing to Maven Central, step 5).

Republish 0.4.28 once the raised limit shows in Usage Center. If Sonatype has
not answered by the time the 0.22 cut needs 0.4.28, republish it anyway on or
after 2026-12-01: it fits December's reset budget alone, but the cut's own
`moq-ffi` publish would then be refused until the limit is raised.

An agent deletes this quest once 0.4.28 is on Maven Central and Usage Center
shows `dev.moq` limits that cover a month of `moq-ffi` releases (8 to 10 at
about 74 MB each) with room left this month for the next one under every
limit. A 0.4.28 republished under December's reset alone leaves it open, since
the next `moq-ffi` tag would be refused again.

## Waiting

- Maintainer (action): ask Sonatype to raise the Maven Central monthly publishing limits for namespace `dev.moq` (organization `moq`), since only the namespace owner can file it. Email central-support@sonatype.com with: the namespace and organization; that `dev.moq:moq-ffi` is the open-source Kotlin/Android binding of https://github.com/moq-dev/moq; that each release carries seven native libraries (three Android ABIs, Linux x86_64 and aarch64, macOS aarch64, Windows x86_64), about 74 MB; that `moq-ffi` ships 8 to 10 patch releases a month as a sustained pattern; and that 0.4.28 was refused on 2026-11-23 (deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3`). Done when Sonatype confirms and https://central.sonatype.com/publishing/usage?org=moq&namespace=dev.moq shows the raised limits.
- Maintainer (action): republish `dev.moq:moq-ffi` 0.4.28 once Usage Center shows the raised limit (or on or after 2026-12-01 if the 0.22 cut cannot wait), since publishing uses the `publish` Environment's credentials. If https://central.sonatype.com/publishing/deployments still lists deployment `f468fe76-8106-4203-9c19-d06aa8ec71e3` as failed, drop it there first. Then run `gh workflow run release-kt-ffi.yml --repo moq-dev/moq --ref moq-ffi-v0.4.28`, follow the run URL it prints with `gh run watch --repo moq-dev/moq <run-id>`, and check `curl -sI https://repo1.maven.org/maven2/dev/moq/moq-ffi/0.4.28/moq-ffi-0.4.28.pom` returns 200 (Maven Central can take up to 30 minutes to sync). `dev.moq:moq` needs no republish: its 0.5.3 is already published.
