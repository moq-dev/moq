<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

[![Documentation](https://docs.rs/moq-gst/badge.svg)](https://docs.rs/moq-gst)
[![Crates.io](https://img.shields.io/crates/v/moq-gst.svg)](https://crates.io/crates/moq-gst)
[![License](https://img.shields.io/badge/License-MIT%20OR%20Apache--2.0-blue.svg)](https://github.com/moq-dev/moq/blob/main/LICENSE-MIT)

# moq-gst

A [GStreamer](https://gstreamer.freedesktop.org/) plugin for [Media over QUIC](https://moq.dev), exposing `moqsink` and `moqsrc` as native GStreamer elements.

Uses [hang](https://github.com/moq-dev/moq/tree/main/rs/hang), [moq-mux](https://github.com/moq-dev/moq/tree/main/rs/moq-mux), and [moq-tokio](https://github.com/moq-dev/moq/tree/main/rs/moq-tokio) under the hood. `moqsink` publishes elementary audio and video streams (H.264, H.265, AV1, VP8, VP9, AAC, MP3, Opus) in `Legacy` or `LOC` containers, plus subtitles and raw data tracks; `moqsrc` subscribes to audio and video renditions.

Pre-built plugin binaries are available via apt, dnf, Homebrew, Nix, and [GitHub releases](https://github.com/moq-dev/moq/releases?q=moq-gst), or you can build from source. Full element properties and caps documentation lives at [doc.moq.dev/bin/gstreamer](https://doc.moq.dev/bin/gstreamer).

## Install

### Debian / Ubuntu (recommended on Linux)

```bash
curl -fsSL https://apt.moq.dev/moq-keyring.gpg \
  | sudo tee /usr/share/keyrings/moq-keyring.gpg > /dev/null
echo "deb [signed-by=/usr/share/keyrings/moq-keyring.gpg] https://apt.moq.dev stable main" \
  | sudo tee /etc/apt/sources.list.d/moq.list
sudo apt update && sudo apt install gstreamer1.0-moq
```

### Fedora / RHEL / Rocky / AlmaLinux

```bash
sudo curl -fsSL https://rpm.moq.dev/moq.repo -o /etc/yum.repos.d/moq.repo
sudo dnf install gstreamer1-moq
```

### Nix (Linux or Apple Silicon macOS)

The `moq-gst` flake output bundles the plugin with wrappers around `gst-inspect-1.0` / `gst-launch-1.0` that preload moq + the standard `gst-plugins-{base,good,bad,ugly}` and `gst-libav` sets, so no `GST_PLUGIN_PATH` setup is needed.

```bash
# Inspect: list moqsink + moqsrc. (Or one-shot: `nix run github:moq-dev/moq/release#moq-gst -- moq`.)
nix shell github:moq-dev/moq/release#moq-gst --command gst-inspect-1.0 moq

# Subscribe to the always-on public test broadcast and render to a window.
# moqsrc emits one pad per rendition (video_0, audio_0, ...); link the one(s) you
# want by name. A bare `moqsrc ! decodebin3 ! ...` only links the first pad offered,
# which on a video+audio broadcast may be the audio pad (so a video sink shows nothing).
nix shell github:moq-dev/moq/release#moq-gst --command gst-launch-1.0 -v -e \
  moqsrc name=s url=https://cdn.moq.dev/demo broadcast=bbb.hang \
  s.video_0 ! queue ! decodebin3 ! videoconvert ! autovideosink \
  s.audio_0 ! queue ! decodebin3 ! audioconvert ! autoaudiosink

# Publish your own broadcast on the public anon relay (then sub to it from anywhere).
curl -fsSL https://vid.moq.dev/bbb.mp4 -o bbb.mp4
nix shell github:moq-dev/moq/release#moq-gst --command gst-launch-1.0 -v -e \
  multifilesrc location=bbb.mp4 loop=true ! parsebin name=parse \
    parse. ! queue ! identity sync=true ! mux.sink_0 \
    parse. ! queue ! identity sync=true ! mux.sink_1 \
    moqsink name=mux url=https://cdn.moq.dev/anon broadcast=my-broadcast.hang
```

See [`doc/bin/gstreamer.md`](https://github.com/moq-dev/moq/blob/main/doc/bin/gstreamer.md) for local-relay setup and audio-only variants.

### Manual install (tarball)

Download the tarball for your platform from the [releases page](https://github.com/moq-dev/moq/releases?q=moq-gst) and copy `lib/gstreamer-1.0/libgstmoq.{so,dylib}` into a directory GStreamer scans for plugins:

- **Linux**: `~/.local/share/gstreamer-1.0/plugins/` (per-user) or `/usr/lib/x86_64-linux-gnu/gstreamer-1.0/` (system-wide). Alternatively, `export GST_PLUGIN_PATH=/path/to/dir`.
- **macOS**: `~/Library/Application Support/GStreamer/1.0/plugins/`. Alternatively, `export GST_PLUGIN_PATH=/path/to/dir`.

Then verify:

```bash
gst-inspect-1.0 moq
```

You should see `moqsink` and `moqsrc` listed.

Available targets:

| target | platform |
|---|---|
| `x86_64-unknown-linux-gnu` | Linux (x86\_64) |
| `aarch64-unknown-linux-gnu` | Linux (ARM64) |
| `aarch64-apple-darwin` | macOS (Apple Silicon) |

You need a matching GStreamer runtime installed:

- **Debian/Ubuntu**: `sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good` (1.24+)
- **macOS (Homebrew)**: `brew install gstreamer`
- **macOS (official)**: the .pkg installer from [gstreamer.freedesktop.org](https://gstreamer.freedesktop.org/download/)

The macOS dylib has rpaths pre-baked for Homebrew (`/opt/homebrew/lib`) and the official installer (`/Library/Frameworks/GStreamer.framework/Libraries`). If your GStreamer is somewhere else, set `DYLD_FALLBACK_LIBRARY_PATH` accordingly.

## Building from source

```bash
cargo build --release -p moq-gst
```

The resulting plugin is at `target/release/libgstmoq.so` (or `.dylib` / `.dll`). Point `GST_PLUGIN_PATH` at the containing directory to make it discoverable.

For a reproducible build matching the release artifacts (Linux + macOS):

```bash
nix build .#moq-gst
ls result/lib/gstreamer-1.0/
```
