# moq-cli

[![Crates.io](https://img.shields.io/crates/v/moq-cli.svg)](https://crates.io/crates/moq-cli)
[![Guide](https://img.shields.io/badge/guide-doc.moq.dev-blue)](https://doc.moq.dev/bin/cli)

A command-line tool for publishing and subscribing to media over MoQ.
It works with FFmpeg for encoding and decoding, and can generate a test stream and play it in a terminal by itself.

## Install

```bash
# macOS and Linux
curl -fsSL https://moq.sh | sh

# Or from source (add optional Cargo features: capture, play, transcode, openh264, pipewire)
cargo install moq-cli
```

### Docker

```bash
docker pull moqdev/moq
```

Multi-arch images (`linux/amd64` and `linux/arm64`) are published to [Docker Hub](https://hub.docker.com/r/moqdev/moq).
The image is the package's nix closure on `scratch`, so it has no shell.

## Usage

`moq <MoQ side> <import|export> <endpoint>` routes media into or out of MoQ.
Before the verb, dial with `--connect <url>` or listen for QUIC/WebTransport with `--listen <addr>`.
For QMux, listen on TCP with `--listen-tcp-bind <addr>` (add `--listen-tcp-tls` for TLS) or on a Unix socket with `--listen-unix-bind <path>` (Unix only).

Run `moq import --help` and `moq export --help` to see the formats and gateways in your build.
See the [CLI guide](https://doc.moq.dev/bin/cli) for examples.

Separate additional stages with `--` to bridge several broadcasts (or both directions) over one connection, each naming its own `--broadcast`:

```bash
moq --connect https://relay.example.com/anon \
    import --broadcast cam1.hang rtmp --listen 0.0.0.0:1935 \
    -- import --broadcast cam2.hang rtmp --listen 0.0.0.0:1936
```

### Try it

Publish a test pattern, then watch it from another terminal. Neither needs FFmpeg, a file, or a device:

```bash
moq --connect https://relay.example.com --broadcast test.hang import testsrc
moq --connect https://relay.example.com --broadcast test.hang play --render terminal
```

### Publish to a remote relay

```bash
ffmpeg -i input.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --connect https://relay.example.com --broadcast my-stream.hang import ts
```

### Subscribe from a remote relay

```bash
moq --connect https://relay.example.com --broadcast my-stream.hang export ts | \
    ffplay -
```

Or play it in the terminal with `play --render terminal`. A native window and sound need the `play` Cargo feature:

```bash
moq --connect https://relay.example.com --broadcast my-stream.hang play
```

### Self-host: publish into a local relay

Hosts a MoQ server and publishes a single broadcast read from stdin into it. Useful for local testing without a separate relay process.

```bash
ffmpeg -i input.mp4 -c copy -f mpegts -pes_payload_size 0 -muxdelay 0 - | \
    moq --listen '[::]:4443' --listen-tls-generate localhost --auth-public '' --broadcast my-stream.hang import ts
```

### Self-host: subscribe to an inbound broadcast

Hosts a MoQ server and writes an incoming broadcast's media to stdout. The inverse of the above.

```bash
moq --listen '[::]:4443' --listen-tls-generate localhost --auth-public '' --broadcast my-stream.hang export ts | ffplay -
```
