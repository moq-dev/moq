# @moq/browser

Browser-only helpers that [@moq/watch](../watch) and [@moq/publish](../publish) share: the `Assets` directory of self-hosted files, the LGPL libav WebCodecs polyfill (`Libav`), unlocking Web Audio on a user gesture (`Gesture`), and engine detection (`Hacks`).

It is a private workspace package, never published. Each of the two packages bundles its code and declarations into its own build, like [@moq/ui](../ui), so `@moq/hang` stays free of browser globals and of the LGPL `@moq/libav` dependency.

## License

Licensed under either:

- Apache License, Version 2.0 ([LICENSE-APACHE](../../LICENSE-APACHE) or http://www.apache.org/licenses/LICENSE-2.0)
- MIT license ([LICENSE-MIT](../../LICENSE-MIT) or http://opensource.org/licenses/MIT)
