<p align="center">
	<img height="128px" src="https://raw.githubusercontent.com/moq-dev/moq/main/.github/logo.svg" alt="Media over QUIC">
</p>

# moq-world

An interactive 3D world, rendered on the CPU and streamed over [Media over QUIC](https://moq.dev).

It is the reference producer for [`demo/world`](https://github.com/moq-dev/moq/tree/main/demo/world), standing in for a world model that needs a GPU. Viewers connect through a relay with the `<moq-world>` element, share one camera, and steer it together. Each frame reports the inputs it applied, so a viewer can time its own from the key press to the canvas. The world sleeps while nobody is watching.

## Usage

`just world` runs it with a relay and the web player. To run it alone from a checkout:

```bash
cargo run --release --bin moq-world --features openh264 -- --connect http://localhost:4443
```

The `openh264` feature is required: a 320×180 frame is below some hardware encoders' minimum size, so Cargo refuses to build the binary without the software encoder.

| Flag | Default | |
| --- | --- | --- |
| `--broadcast` | `world.hang` | path of the world's broadcast |
| `--viewer-prefix` | `viewer/world` | prefix viewers publish their controls beneath |
| `--fps` | `25` | frames rendered per second |
| `--no-marker` | | never draw the applied input into the picture |

Give each world on a relay its own `--broadcast` and `--viewer-prefix`. The [demo's README](https://github.com/moq-dev/moq/blob/main/demo/world/README.md) documents the tracks.
