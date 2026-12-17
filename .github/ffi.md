# Shared FFI releases

`release-shared-ffi.yml` (Release FFI) owns the `moq-ffi-v*` tag trigger for
Go, Kotlin, Swift, C and C++. Nightly calls the same coordinator without publisher
secrets. It builds each default-feature target once and uploads
`default-lib-<target>`; binding jobs read the built Linux library with
`just rs package-ffi --bindings-only --library PATH` instead of compiling
moq-ffi again. Package workflows select only their own targets and keep their
own binding names, outputs, publisher steps and credentials. Kotlin's tag run
publishes the bindings and the wrapper to maven.moq.dev (`kt/README.md`). Only manual
dispatches build their own libraries.
Python keeps its own wheel builds. Sharing produces the same native code as per-language
builds ([#5549](https://github.com/moq-dev/moq/pull/5549)).

## Failure isolation

- A target failure must not suppress a package that does not consume it. The
  build and binding matrices do not fail fast; packaging refuses missing
  artifacts.
- Wrapper workflows (`release-go.yml`, `release-swift-lib.yml`) accept only the
  trusted owner/push/tag inputs. Their preflight asks the
  [jobs API](https://docs.github.com/en/rest/actions/workflow-jobs#list-jobs-for-a-workflow-run)
  whether the coordinator's own language publisher succeeded, so another
  language's failure does not block them.
- A publisher counts only if it ran in the triggering attempt. A partial rerun
  copies earlier successes with their original start time, so rerunning one
  language on an old tag cannot re-cut another's wrapper from old sources
  ([#5573](https://github.com/moq-dev/moq/pull/5573)).
- Missing publisher names or an API error fail loudly. No publication is polled.

`sh/size/release.py` reads the shared staticlibs under the existing Go size
history keys and excludes the Android/iOS ones already counted inside their
language packages. It also tracks every target's shared library deflated,
from `default-lib-*`. `just gh test` covers
these rules with local fixtures.

## C and C++

The C and C++ packages keep independent `c-v*` and `cpp-v*` tags. Both
package scripts use `cpp/moq/FFI_VERSION` (currently `0.22.3`) and
`cpp/moq/FFI_SHA256.json` to download and verify the target archive from
the corresponding `moq-ffi-v*` release. A failed download or validation
stops packaging. Direct CMake builds use source by default. An explicit
`MOQ_FFI_DIR` (CMake) or `--ffi-dir DIR` (package scripts) selects an
extracted native input and skips Cargo.

Each package ships the `THIRD-PARTY-NOTICES` of the native input it links: the
archive's own, staged beside the library by `rs/moq-ffi/build.sh`. An archive
of a 0.22.0 to 0.22.4 release, from before it carried one, gets them regenerated
from its `moq-ffi-v*` tag when that tag is the commit its `manifest.json` names as
`source`. This needs `git` (to fetch the tag), `cargo`, and `cargo-about` beside
the packager. Any other archive without them fails.

The coordinator runs `just cpp check --ffi-dir DIR` and `just c check --ffi-dir DIR`
on Linux x86, Linux ARM, macOS ARM and Windows MSVC. Once both suites pass on
all four hosts, a tag can publish `moq-ffi-default-<version>-<target>.tar.gz`
and its `.sha256` sidecar. The publisher never replaces an existing asset.
Nightly packages use the same run's validated `cpp-native-<target>` artifacts.

A shared minor cut clears the pin and hashes, restoring source builds for
standalone packages. To activate a pin, commit the new minor's published
version and all four hashes. Dispatch `release-c.yml` and `release-cpp.yml`
on that branch with default inputs before landing. Both dry runs check
installed consumers of packages built from the actual downloads.
