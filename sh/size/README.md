# Nightly artifact sizes

`just gh size-collect OUTPUT [RUN]` measures what a workflow run's release jobs
uploaded, plus the builds no release job makes: real browser consumer bundles
(raw, gzip and Brotli). `just gh size-report
OUTPUT [--history HISTORY]` compares the report with its previous report (5%
growth) and the newest report at least 30 days old (10% growth).

The summary names the measured commit and, for each regression, the baseline's
date and commit. Download those runs' `nightly-size-history` artifacts for
`sizes.json` and JS metafiles before rebuilding: the release sizes are actual
uploaded archives, and a local build on another platform is not a replacement.

Nightly's `sizes` suite needs the release dry runs that build them, so a failed
one skips it. It reads its own run, so the sizes are the shipping artifacts for every
release target, Linux `x86_64` and `aarch64` included, without rebuilding them. Any
retained run works locally too. Each release job's `Build` step durations are
recorded and summarized but never compared, since hosted build time is noisy.
The report tracks the static libraries bundled in the Go FFI module.
`sh/go/modzip` enforces Go's module zip limits. Each target's moq-ffi shared library is also
tracked deflated, as the jar, AAR and wheel store it, so one target's growth
shows apart from the packages that bundle several; `just rs ffi-size [TARGET...]`
reports the same numbers for a local build, before and after a change.

Keys name the artifact (which carries the target) and the filename without its
release version, so a version bump keeps the history comparable. Duplicate keys
and missing release artifacts are refused. A new artifact starts its own series,
named in the summary and compared from its next report, while the existing
series keep their history. A retained artifact that goes missing, including by
rename, is refused: review the change, then start a fresh history by reporting
without one.

A threshold failure **does write history** before returning failure. Shipping sizes
uploads that history even when the check fails, then the next run uses it as
its daily baseline. An intended jump therefore fails the **daily comparison**
once against the previous point, rather than every night against the last
passing point.

The thirty-day comparison still applies. A step over 10% can keep Shipping sizes red
until a post-jump point becomes the anchor, thirty days after that point was
recorded. Recording acceptance does not waive this comparison. To accept a
measured daily step, record the causing commits, before/after byte counts, and
reason in the implementation PR, and let the next scheduled run compare against
the retained point. Keep the thresholds unchanged. If the thirty-day comparison
still fails, reduction or further acceptance work remains; daily advancement
alone does not resolve it. Confirm every applicable comparison, the measured
revision, and its baselines before declaring the regression resolved.

A report refused for invalid input or missing artifacts writes no history, so
Shipping sizes keeps loading the retained one. Only a reviewed restart of **all**
artifact series calls for a fresh history. Reporting locally without `--history`
creates one; the existing full reset deletes every retained history
artifact (including diagnostic metafiles), and does not belong in routine growth
acceptance:

```sh
gh api --paginate 'repos/{owner}/{repo}/actions/artifacts?name=nightly-size-history' \
    --jq '.artifacts[].id' | xargs -I{} gh api -X DELETE 'repos/{owner}/{repo}/actions/artifacts/{}'
```

A regression fails Shipping sizes and opens the suite's incident. The job
summary carries the byte counts, build times and FFI crate attribution, the
latter from the symbol-preserving `profiling` profile. The latest available byte counts each week
also join the [benchmark table](https://git.moq.dev/bench/), whose history
outlives the 45-day artifacts.
