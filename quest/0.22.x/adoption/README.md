# Developer adoption, positioning, and instant-wow surfaces

## Goal

Make `moq-dev/moq`'s product-owned surfaces (`README.md`, package registries and GitHub metadata, zero-setup browser/Docker/CLI demos, CI-checked incumbent migration guides, reproducible public benchmarks, and flagship runnable examples) convert skeptical Rust, TypeScript, and media engineers in under 5 minutes without public API or wire breaks.

Non-goals: social-media/HN/Reddit launch work, breaking `0.23` API or wire changes, duplicating [docs-links-and-cleanup](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) or [cli-packaging](/quest/parked/cli-packaging.md), relocating `examples/fuzz-seeds.rs`, or editing external repos directly (cross-repo hosting in `moq-dev/moq.dev` is tracked as an issue there).

## Plan

All children in this epic are patch-safe (`phase = "additive"` compatible, no public API or frozen wire breaks) and independently landable in parallel with no `Required` edges between them.

## Related

- [docs-links-and-cleanup](/quest/0.22.x/agent-prose/docs-links-and-cleanup.md) - complementary `doc/` and root governance link checks
- [Ship capture and playback](/quest/parked/cli-packaging.md) - eventual full `capture` + windowed `play` + `transcode` default features in `moq-cli`
- [Standalone native SDK examples](/quest/0.24/native-sdk-examples.md) - deferred Swift, Kotlin, C++, and C runnable examples
