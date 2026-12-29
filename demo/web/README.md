# Web demo

Vite-powered demo pages for [`@moq/watch`](../../js/watch), [`@moq/publish`](../../js/publish), [`@moq/room`](../../js/room), and [`@moq/stats`](../../js/stats).

Run `just` from the repository root (or `just web` / `bun --bun vite` from this directory) and open:

- `watch.html` - Watch inspector: one tile per live broadcast discovered under a prefix, showing its latest thumbnail still until hovered, focused or tapped; click to make a tile active (audio + a live stats panel for video/audio/network and a custom `meta.json` metadata track).
- `publish.html` - Publish from a camera/screen/file, plus an editor for the custom `meta.json` metadata track.
- `meet.html` - Conferencing: a room is a path prefix, participants publish `{identity}/camera.hang` and `{identity}/screen.hang`, discovered from the announce stream. Open the same room in two tabs. For a finished app built on the same library, see [hang.live](https://hang.live).
- `stats.html` - Relay stats dashboard: auto-discovers every node publishing `.stats` and aggregates external vs. cluster traffic. Needs `[stats] mode = "full"` on the relay (the demo configs already set it).

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](../../LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](../../LICENSE-MIT) or http://opensource.org/licenses/MIT)
