---
title: Install
description: Install moq-relay, moq, and the OBS and GStreamer plugins on Linux, macOS, and Windows
---

# Install

| Package | Binary / artifact | Purpose |
| --- | --- | --- |
| `moq-relay` | `moq-relay` | [Relay server](/bin/relay/) |
| `moq` (`moq-cli` on crates.io) | `moq` | [Media router CLI](/bin/cli), gateways, and `moq auth` |
| GStreamer plugin | `moqsink`, `moqsrc` | [GStreamer](/bin/gstreamer) elements |
| OBS plugin | OBS plugin archive | [OBS Studio](/bin/obs) service and source |

## macOS and Linux

Install the latest `moq` binary into `~/.local/bin` (macOS Apple Silicon and Linux x86_64/aarch64/armv7, glibc 2.34+):

```bash
curl -fsSL https://moq.sh | sh
```

Pass `--version X.Y.Z` or `--dir ~/bin` after `sh -s --` to pin a version or change destination, or `--package moq-relay` to install the relay instead (not on armv7). Run again to upgrade; delete the binary from `~/.local/bin` to uninstall.

## Cross-platform

```bash
# Homebrew (macOS and Linux)
brew install moq-dev/tap/moq-relay moq-dev/tap/moq

# crates.io (requires Rust)
cargo install moq-relay moq-cli

# crabx (prebuilt static binaries without Rust; pin versions on servers e.g. moq-relay@X.Y.Z)
npx @kixel/crabx@latest install moq-relay moq-cli

# Nix
nix run github:moq-dev/moq/release#moq-relay -- relay.toml
nix run github:moq-dev/moq/release#moq -- --help

# Docker (linux/amd64, linux/arm64; scratch image running as uid 65532)
docker run -p 4443:4443/udp -p 4443:4443/tcp -v "$PWD/relay.toml:/app/relay.toml:ro" moqdev/moq-relay /app/relay.toml
docker run -i moqdev/moq --help
```

`brew services start moq-relay` runs a development relay on loopback, configured by `moq-relay/relay.toml` in `$(brew --prefix)/etc`.

Release binaries (dynamically linked on Linux, needing glibc 2.34+) and provenance attestations (`gh attestation verify`) are attached to every [GitHub release](https://github.com/moq-dev/moq/releases).

## Debian and Ubuntu

Debian 12+ and Ubuntu 22.04+ (`gstreamer1.0-moq` requires Ubuntu 24.04+; 32-bit `armhf` publishes `moq` only):

```bash
curl -fsSL https://apt.moq.dev/moq-keyring.gpg | sudo tee /usr/share/keyrings/moq-keyring.gpg > /dev/null
echo "deb [signed-by=/usr/share/keyrings/moq-keyring.gpg] https://apt.moq.dev stable main" | sudo tee /etc/apt/sources.list.d/moq.list
sudo apt update
sudo apt install moq-relay moq gstreamer1.0-moq   # on armhf: sudo apt install moq
```

## Fedora, RHEL, and openSUSE

Fedora 39+, RHEL/Rocky/AlmaLinux 9 (use `zypper addrepo` on openSUSE):

```bash
sudo curl -fsSL https://rpm.moq.dev/moq.repo -o /etc/yum.repos.d/moq.repo
sudo dnf install moq-relay moq gstreamer1-moq
```

### Running `moq-relay` as a systemd service

The `.deb` and `.rpm` packages install a systemd unit that reads `/etc/moq-relay/relay.toml` and runs as the `moq-relay` user, able to bind port 443. The `moq` package, installed alongside by default, has one for the [auth server](/bin/relay/auth). Neither starts on its own.

The certificate and key go in `/var/lib/moq-relay`, readable by that user. With Certbot, a deploy hook copies them there now and on every renewal, which the relay picks up without a restart:

```bash
sudo certbot certonly --standalone -d relay.example.com --deploy-hook '
  install -o moq-relay -g moq-relay -m 600 "$RENEWED_LINEAGE/privkey.pem" /var/lib/moq-relay/key.pem &&
  install -o moq-relay -g moq-relay -m 644 "$RENEWED_LINEAGE/fullchain.pem" /var/lib/moq-relay/cert.pem'
```

For a certificate from elsewhere, run the same two `install` commands on your own files. Then raise the [UDP buffer limits](/setup/prod#socket-buffers) and enable both services:

```bash
sudo systemctl enable --now moq-auth moq-relay
sudo journalctl -u moq-auth -u moq-relay -f
```

Older packages had no permanent `moq-relay` user. After upgrading from one, run `sudo systemctl restart moq-relay`: a relay left running cannot read renewed certificates.

`moq-auth` mints a signing key on its first start and admits only sessions with a token signed by it:

```bash
TOKEN=$(sudo moq auth sign --key /var/lib/moq-auth/root.jwk --publish demo --subscribe demo)
ffmpeg -re -i video.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com/demo --connect-token "$TOKEN" --broadcast my-stream.hang import ts
```

## Windows

```powershell
winget install moq-dev.moq-relay
winget install moq-dev.moq
```

See [OBS](/bin/obs) for the OBS plugin archives, and [Development](/setup/dev#windows) to build from source on Windows.
