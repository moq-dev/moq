---
title: Install
description: Install moq-relay, moq, and the plugins on Linux, macOS, and Windows
---

# Install

Two binaries and two plugins ship prebuilt:

| Package | Binary | What it does |
| --- | --- | --- |
| `moq-relay` | `moq-relay` | The [relay server](/bin/relay/) |
| `moq` | `moq` | The [media router](/bin/cli): publish, play, convert, gateways, and `moq auth` |
| GStreamer plugin | `moqsink`, `moqsrc` | [GStreamer](/bin/gstreamer) elements |
| OBS plugin | | [OBS Studio](/bin/obs) output and source |

Package names match the executables everywhere except crates.io, where the
crate is `moq-cli`. The CLI was once packaged as `moq-cli`; that Docker image
and flake output stop at 0.12.2, so switch to `moqdev/moq` and `#moq`.
`moq auth` mints keys and tokens, so installing `moq` covers that too.

## macOS and Linux

The quickest way to install `moq`:

```bash
curl -fsSL https://moq.sh | sh
```

It installs the newest `moq` release into `~/.local/bin`, without sudo or Rust,
on macOS (Apple Silicon) and Linux (x86\_64, aarch64, armv7, glibc 2.34+). It checks
the download against the release's `SHA256SUMS` and never edits your shell
profile; it prints the `PATH` line to add if needed. Run it again to upgrade.
Pass options after `sh -s --`:

```bash
# A specific version, e.g. to pin or downgrade
curl -fsSL https://moq.sh | sh -s -- --version 0.14.0

# Another directory, required when HOME is unset
curl -fsSL https://moq.sh | sh -s -- --dir ~/bin
```

It refuses to overwrite a `moq` that a package manager symlinked, so upgrade
that one with its package manager. To uninstall, delete the binary:
`rm ~/.local/bin/moq`. `moq-relay` and the plugins use the methods below.

## Any platform

```bash
# crabx: the static release binaries listed below, with no Rust toolchain (npx
# needs Node); it compiles with Rust where they're missing, and can't run on
# armv7. Puts crabx and `moq-relay`/`moq` launchers in ~/.local/bin. Unpinned,
# they move to a release once it's a day old; pin servers, e.g. moq-relay@X.Y.Z.
npx @kixel/crabx@latest install moq-relay moq-cli

# crates.io (needs a Rust toolchain)
cargo install moq-relay moq-cli

# Homebrew (macOS and Linux)
brew install moq-dev/tap/moq-relay moq-dev/tap/moq

# Nix (`release` builds from source; a release tag such as moq-relay-v0.12.4 uses the binary cache)
nix run github:moq-dev/moq/release#moq-relay -- relay.toml
nix run github:moq-dev/moq/release#moq -- --help

# Docker (linux/amd64 and linux/arm64). The image is scratch (the package
# closure only), has no shell, and runs as uid 65532, which must be able to read
# mounted files.
docker run -p 4443:4443/udp -p 4443:4443/tcp -v "$PWD/relay.toml:/app/relay.toml:ro" moqdev/moq-relay /app/relay.toml
docker run -i moqdev/moq --help
```

Static binaries for Linux (x86\_64, aarch64), macOS (Apple Silicon), and Windows
(x64) are attached to every
[GitHub release](https://github.com/moq-dev/moq/releases), plus `moq` for Linux
armv7. The Nix cache at
`nix.moq.dev` only holds tagged releases, so the `release` branch builds from
source. Nix asks before trusting it; `--accept-flake-config` says yes for one
command.

Every release archive and `.deb`/`.rpm` package carries a `THIRD-PARTY-NOTICES`
file with the license text of the code it links (Nix outputs, and so the Docker
images, hold it under `share/doc/<crate>/`). A bare Linux executable has its own beside
it on the release (`<name>.THIRD-PARTY-NOTICES.txt`), which must travel with it
when you redistribute the executable.

Every archive, binary, and package attached to a `moq` or `moq-relay` release
carries a build provenance attestation; older releases have none.
`SHA256SUMS` comes from the same release, so it only catches a corrupt
download. To check that a file was built by this repository's release
workflow for the tag you expect, use the
[GitHub CLI](https://cli.github.com/); `--source-ref` rejects a genuine file
from another release:

```bash
gh attestation verify moq-cli-vX.Y.Z-x86_64-unknown-linux-gnu.tar.gz \
  --repo moq-dev/moq \
  --signer-workflow moq-dev/moq/.github/workflows/release-binary.yml \
  --source-ref refs/tags/moq-cli-vX.Y.Z
```

## Debian and Ubuntu

Debian 12+ and Ubuntu 22.04+. The GStreamer plugin needs GStreamer 1.22, so it
is available on Debian 12+ and Ubuntu 24.04+. On 32-bit ARM (`armhf`), only
`moq` is published.

```bash
curl -fsSL https://apt.moq.dev/moq-keyring.gpg | sudo tee /usr/share/keyrings/moq-keyring.gpg > /dev/null
echo "deb [signed-by=/usr/share/keyrings/moq-keyring.gpg] https://apt.moq.dev stable main" | sudo tee /etc/apt/sources.list.d/moq.list
sudo apt update
sudo apt install moq-relay moq gstreamer1.0-moq
```

On `armhf`, install `moq` alone instead: `sudo apt install moq`.

## Fedora, RHEL, and openSUSE

Fedora 39+, RHEL 9, Rocky 9, AlmaLinux 9. On openSUSE use `zypper addrepo`.

```bash
sudo curl -fsSL https://rpm.moq.dev/moq.repo -o /etc/yum.repos.d/moq.repo
sudo dnf install moq-relay moq gstreamer1-moq
```

Both repositories are signed with the project key, served at
`https://apt.moq.dev/moq-keyring.gpg` and `https://rpm.moq.dev/moq-keyring.gpg`.

### Running the relay as a service

The Linux packages install a systemd unit and a default config at
`/etc/moq-relay/relay.toml`. Put the certificate, key, and JWK under
`/var/lib/moq-relay/`, then:

```bash
sudo systemctl enable --now moq-relay
sudo journalctl -u moq-relay -f
```

The service runs as a dynamic user with `CAP_NET_BIND_SERVICE`, so port 443
works without root, and config edits survive upgrades.

## Windows

```powershell
winget install moq-dev.moq-relay
winget install moq-dev.moq
```

The OBS plugin ships as a zip for Windows x64 and macOS arm64 on the
[`obs-moq-v0.6.28` release](https://github.com/moq-dev/moq/releases/tag/obs-moq-v0.6.28); see
[OBS](/bin/obs). To build the repository itself on Windows, see
[Development](/setup/dev#windows).

## Other

- **Arch Linux**: a community-maintained `moq-relay-bin` PKGBUILD lives in the AUR.
- **Air-gapped hosts**: use the release binaries. They link glibc 2.34+, so Alpine and other musl distributions should use the Docker image or build from source.
- **From source**: `cargo build --release -p moq-relay` (or `-p moq-cli`) in a checkout.
