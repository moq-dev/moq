# The bindings' shipping API as an unpublished facade crate

## Goal

`rs/moq-facade` is an unpublished crate whose `pub` items are exactly the API moq's bindings will ship through [rust2's exporter](https://github.com/kixel-ai/rust2/blob/main/ffi/README.md). It sits beside UniFFI's `rs/moq-ffi`, and rust2 can pin and test it before moq switches over.

Non-goals: changing `rs/moq-ffi`, any published binding or any published crate's existing API; moving a wrapper onto the exporter, which is [ffi-exporter](/quest/0.23/ffi-exporter.md); the browser packages, which export per crate through [rust2-wasm](/quest/0.23/rust2-wasm/README.md).

## Plan

Decided 2026-12-22 (maintainer, `/quest-plan`):

- ✅ Build the facade now in `0.22.x`, unpublished (rejected: building it inside the `0.23` switch). It breaks nothing, and rust2's ABI is declared final only once it is known to carry the API moq ships. Today rust2 tests a generated stand-in that re-exports all of `moq-net` and omits `moq-audio` and `moq-video`.
- ✅ Re-export moq's own types, adding code only for what the crates lack (rejected: moving `moq-ffi`'s UniFFI-shaped handles into the facade under a UniFFI layer, which keeps the wrapper layer the switch is meant to delete and moves shipping code during `0.22`). The maintainer left this choice to the agent's recommendation.
- ✅ Export it nightly, not in the merge queue, until the switch (rejected: in the merge queue now, which makes every PR on these crates pay for an API that doesn't ship yet).

Rules for every child:

- An item is in the facade only if a hand-written wrapper uses its counterpart or a binding user needs it. List items by name. A glob re-export is not allowed: a new `pub` item in a crate must not become binding API by itself.
- A type is a re-export unless a settled rule needs a shape the crate's type lacks. Then the facade defines that type. Known cases are the [publishing handles that keep a broadcast live](/quest/0.23/ffi-route-ownership.md), the open sets in `rs/moq-ffi/AGENTS.md` that read an unknown value as `Unknown`, the null `max_age` for no limit, and `MoqError`, whose [variants stay as they are](/quest/0.23/ffi-exporter.md), so every child maps its crates' errors into that one enum.
- When a type won't export, wrap it here, or make an additive change to its crate. File an exporter gap on kixel-ai/rust2 and link it from the code.
- Rust names stay as they are. The `Moq` prefix exists because UniFFI allows one namespace per crate, and the exporter doesn't need it.
- Until the switch, a PR adding a binding feature to `rs/moq-ffi` adds it here too.

At the switch, `rs/moq-ffi` takes this crate's source and keeps its package name, tags and Python import name.
