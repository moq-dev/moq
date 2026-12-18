# [S] The voice demo manages named worker instances

## Goal

An operator can run several voice demo workers under one user, each a named
systemd user instance with its own environment file, and install, enable,
disable, check and follow the logs of one instance without touching another.
With no instance name, the installer and every `just voice service-*` recipe
behave exactly as today, on `voice-demo.service` and `~/.config/moq/voice.env`.

## Plan

Imported 2026-12-17 from [#12133](https://github.com/moq-dev/moq/issues/12133),
which [#12132](https://github.com/moq-dev/moq/issues/12132) suggested.
`demo/voice/systemd/install-user-service.sh` installs only
`voice-demo.service`, through the installer it shares with CARLA
(`demo/python/systemd/install-user-service.sh`, env file
`<config>/voice.env`). `demo/justfile`'s
`voice-service-{install,enable,disable,status,logs}` recipes name that unit.

- Ship a template `voice-demo@.service` beside `voice-demo.service`. Its
  `EnvironmentFile` is `<config>/voice@%i.env`. The installer computes one
  `$env_file` (`<config>/<name>.env`) for every unit it installs, so
  `@ENV_FILE@` cannot yield it: add an `@ENV_DIR@` placeholder (the
  already-validated `$env_dir`) and write `EnvironmentFile=@ENV_DIR@/voice@%i.env`.
  The same installer installs it.
- Give each `voice-service-*` recipe an optional instance argument. Empty
  targets `voice-demo.service`, and a name targets
  `voice-demo@<name>.service`. Accept only names that need no systemd
  escaping, and have install print the instance's env path.
- Extend `demo/voice/systemd/install-user-service.test.sh`, which uses a fake
  `SYSTEMCTL` and temporary directories. Cover the template's install, and
  check that enabling, disabling and status on one instance address only that
  unit. The default path's output stays unchanged, and CARLA's installer test
  still passes.
- Document instances in `demo/voice/README.md`'s service section.

Decided 2026-12-17 (afk, /quest-afk): systemd template instances behind an
optional recipe argument (rejected: generating a renamed unit file per worker;
a config directory variable per worker with hand-managed units).

Public API: none. Wire: none.

## Closes

- [#12133](https://github.com/moq-dev/moq/issues/12133)

## Related

- [Launch and promote the self-hosted Voice AI demo](/quest/0.22.x/voice-demo-launch.md) - deploys the default single worker
