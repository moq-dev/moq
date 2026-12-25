# [M] Fix Linux systemd packaging, Let's Encrypt cert access, and non-Nix installer drift

## Goal

External operators installing `moq-relay` and `moq` via `.deb`/`.rpm`, Homebrew, Docker, or `moq.sh` get a working first-hour setup without hitting `DynamicUser=yes` cert/handoff failures, inert capabilities, missing `moq-auth` defaults, or misleading docs.

Non-goals: built-in ACME inside `moq-relay` (tracked in [relay-standalone-acme](/quest/0.22.x/relay-standalone-acme.md)), enabling `capture`/`play`/`transcode` in default `moq-cli` builds (tracked in [cli-terminal-play-and-testsrc](/quest/0.22.x/adoption/cli-terminal-play-and-testsrc.md) and [cli-packaging](/quest/parked/cli-packaging.md)), or changing any public API or wire format.

## Plan

Decided 2026-12-25 (maintainer, self-hosting audit):

- ✅ Switch `packaging/moq-relay/moq-relay.service` (and `nfpm.yaml` packaging) from `DynamicUser=yes` to a static `moq-relay` system user, and drop inert `CAP_NET_ADMIN` while shipping/documenting UDP socket buffer `sysctl` guidance (rejected: keeping `DynamicUser=yes` with `LoadCredential`; keeping `DynamicUser=yes` and only editing `install.md`). Static user ownership lets `/var/lib/moq-relay` work cleanly with Certbot `--deploy-hook`, live file-watcher reloads, and zero-downtime `[handoff]` without manual `useradd` workarounds; `rs/kuic-sock/src/bind.rs:185-195` avoids `SO_RCVBUFFORCE`, so `CAP_NET_ADMIN` granted excess privilege without raising clamped UDP buffers.
- ✅ Change `packaging/moq-relay/nfpm.yaml` `suggests: moq` to `recommends: moq` and add an actionable startup/connect hint when `[auth] url` points at `http://127.0.0.1:4440/` and is unreachable (rejected: hard `depends: moq`; keeping `suggests: moq`). `recommends` installs `moq` (and `moq-auth.service`) by default on `apt`/`dnf` while allowing `--no-install-recommends` on fleets with external auth servers.

Steps:

1. **Systemd unit & `.deb`/`.rpm` packaging (`packaging/moq-relay/`)**:
   - Ship a `sysusers.d` drop-in (and/or nfpm postinstall script) creating the static `moq-relay` system user/group and owning `/var/lib/moq-relay` (`0750 moq-relay:moq-relay`).
   - Update `packaging/moq-relay/moq-relay.service`: replace `DynamicUser=yes` with `User=moq-relay` / `Group=moq-relay`, keep `StateDirectory=moq-relay` + `RuntimeDirectory=moq-relay`, remove `CAP_NET_ADMIN` from `AmbientCapabilities` and `CapabilityBoundingSet` (leaving `CAP_NET_BIND_SERVICE`), and update the inline comments to reflect static user + `sysctl` buffer tuning.
   - Add an example or installed `sysctl.d` snippet (or documented `/etc/sysctl.d/99-moq-relay.conf`) raising `net.core.rmem_max` and `net.core.wmem_max`.
   - Update `packaging/moq-relay/nfpm.yaml`: move `moq` from `suggests` to `recommends` for both `deb` and `rpm`, and install the `sysusers.d` / postinstall files.
   - Update `packaging/moq-relay/relay.toml` comments to match the static `moq-relay` user.
   - In `rs/moq-relay/src/auth.rs`, when the configured auth URL is loopback port `4440` and an auth request fails with connection refused, log a clear hint mentioning `systemctl enable --now moq-auth` (or `moq auth serve`).
2. **Homebrew, `moq.sh`, and demo config fixes**:
   - Fix `.github/workflows/release-brew.yml:133` so the post-install message uses `moq-dev/tap/moq` instead of stale `moq-dev/tap/moq-cli`.
   - Add a `service` block (and starter config install) to `.github/homebrew/Formula/moq-relay.rb.tmpl`.
   - Extend `infra/moq-sh/install.sh` so users can install `moq-relay` (e.g. via flag/env or companion installer) alongside `moq`, keeping default `curl -fsSL https://moq.sh | sh` installing `moq`.
   - Update `demo/relay/localhost.toml:48` from deprecated `[stats] enabled = true` to `mode = "full"`.
3. **Self-hosting documentation fixes (`doc/setup/`)**:
   - `doc/setup/install.md`: replace the broken `sudo mkdir -p /var/lib/moq-relay` + root-owned cert copy instructions with the static `moq-relay` user ownership and a working Certbot `--deploy-hook` example; stop calling glibc 2.34 release tarballs "Static release binaries" (state the glibc 2.34 floor accurately).
   - `doc/setup/prod.md`: update the Let's Encrypt and `[handoff]` sections for the static `moq-relay` user (removing the manual `useradd` workaround) and emphasize that `[web.https]` on TCP 443 is required in production for Safari, iOS, and Firefox `< 153` WebSocket fallback.
   - `doc/setup/hosting.md`: add `--sysctl net.ipv4.ip_unprivileged_port_start=0` (and note rootless Docker/Podman) to the Docker port-443 examples, matching the Kubernetes snippet at lines 107-109.
4. **Verification**:
   - Validate `nfpm` package builds (`.deb` and `.rpm`) and `systemd-analyze verify` on `packaging/moq-relay/moq-relay.service` and `handoff.conf`.
   - Verify `demo/relay/localhost.toml` loads with zero deprecation warnings, and run `just doc build` and `just ci`.

Public API: none. Wire: none.

## Related

- [Fail fast on missing moq-relay auth and let web.https share generated TLS certs](/quest/0.22.0/relay-first-run-auth-and-tls.md) - sibling `0.22.0` relay first-run bug fixes
- [Add WebSocket/TLS support to moq --listen and a built-in moq-relay healthcheck](/quest/0.22.x/cli-listen-ws-and-relay-healthcheck.md) - additive self-hosting UX features
- [Add built-in TLS-ALPN-01 ACME certificate provisioning to standalone moq-relay](/quest/0.22.x/relay-standalone-acme.md) - zero-Certbot TLS on UDP/TCP 443
- [Ship capture and playback](/quest/parked/cli-packaging.md) - owns bundling `capture`/`play`/`transcode` into default `moq-cli` builds
