# [XS] Nightly's kio TSan lane runs where ThreadSanitizer works

## Goal

`Tests (rs tsan)` passes on a scheduled Nightly on `main`, running kio's library suite under ThreadSanitizer as `sh/rs/tsan.sh` intends.

## Plan

Found by the Nightly triage of 2026-11-29. The lane arrived with [moq-dev/moq#9770](https://github.com/moq-dev/moq/pull/9770) (kio back in `rs/kio`). It has failed on both of its Nightlies, 11-28 and 11-29. Both times the test binary hit SIGSEGV about 0.1 s after launch, before printing any test output, on `ubuntu-24.04-arm`. The same script passes all 254 tests on x86_64 with a nightly toolchain. kio's own TSan lane always ran on x86 `ubuntu-24.04`. The likely cause is TSan's shadow memory layout clashing with the ARM runner's address space or ASLR (`vm.mmap_rnd_bits`), not a kio race.

Recommended: give the `rs tsan` matrix entry in `.github/workflows/nightly.yml` its own runner, `ubuntu-24.04` (x86). The Tests job currently runs every recipe on `ubuntu-24.04-arm`. Alternatively, lower `vm.mmap_rnd_bits` or run under `setarch -R` on ARM, if that is confirmed on an ARM runner first. Confirm on the next scheduled Nightly; don't dispatch Nightly to check.
