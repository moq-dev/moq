# [S] Share the Python demo launchers between CARLA and Voice AI

## Goal

`demo/carla/sim/` and `demo/voice/` run one parameterized copy of the venv builder, the `python.sh` loader wrapper, and the rootless systemd installer (each with one test), instead of near-verbatim copies that already drift (only the voice copy sets `SSL_CERT_FILE` and skips the manylinux loader path on macOS).

## Plan

- Hoist `python.sh`, `venv.sh`, and `systemd/install-user-service.sh` into shared scripts under `demo/` taking the demo directory, unit name, and unit list, keeping each demo's `just` recipes unchanged.
- Fold `python.test.sh` and `install-user-service.test.sh` into one test of the shared scripts, asserting behavior rather than help-text wording.

## Related

- [Voice AI launch](/quest/0.22.x/voice-demo-launch.md) - found by the review of moq-dev/moq#11333
