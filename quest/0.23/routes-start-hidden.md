# [L] Start every route hidden until announce

## Goal

In Rust, JS, and every binding, a new route is hidden until the app calls `announce()`, which is the only way to show one. The option to create it hidden is gone. An app can then no longer publish a broadcast before its tracks exist, which today makes early subscribers fail with `not found`.

Non-goals: paths hidden by a leading `.` and the `hidden` option on announcement listings, which are a separate feature; `withdraw()`, which stays.

## Plan

Decided 2026-12-22 (maintainer): ✅ in `0.23`, every route starts hidden until `announce()` in every language (rejected: keeping the visible default and fixing only the samples). A separate Fix PR fixes the `0.22` samples first.

Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan): ✅ make this break **compile-time visible** rather than silent so callers upgrading from `0.22` cannot compile cleanly with a permanently invisible broadcast (rejected: keeping the exact same `origin.route(path, options)` signature with silent default-hidden semantics). Specifically, use a renamed constructor or typestate transition (for example, `origin.route(path)` returning a `HiddenRoute` / `DraftRoute` whose `.announce()` yields the live `Route`, or renaming `origin.route` -> `origin.prepare_route` / removing `RouteOptions::default()` compatibility) across Rust, TypeScript, and `moq-ffi` + active wrappers (`py/`, `cpp/`, `c/`) so every unmigrated call site fails at compile/typecheck time until it explicitly calls `announce()`.

- **Remove the option:** `RouteOptions::hidden()` in `moq-net`, `hidden` on `@moq/net`'s `RouteOptions`, `MoqRouteOptions.hidden`, and its copies in the active wrappers (`py/`, `cpp/`, `c/`; keeping frozen `go/`, `kt/`, `swift/` compiling). `rs/libmoq`'s `hidden` field goes too if [generated C](/quest/parked/c/README.md) has not deleted the crate yet.
- **It covers everything that takes those options:** `origin.route`, `origin.claim`, and a claim's `request.route`. A claim and a job's route already have `announce()`. A job's requesters wait until its route announces or drops, so say so on `request.route`.
- **Simplify moq-ffi:** `MoqRoute::options` and the `visible` flag exist only to attach the catalog before announcing. They go once every route starts hidden.
- **Update every caller** (~1,300 constructor call sites in Rust alone, plus JS and every binding) that relied on the default to announce after its tracks and request handlers exist, not on the line after creating the route. Use an AST codemod (`ast-grep`) to find and update them. Convenience layers that create a route for the app, such as the CLI, GStreamer, and gateway publishers, keep announcing for it.
- **Migration notes:** document the compile-time transition (`HiddenRoute::announce()` / renamed entry point) first in the PR's `## Impact` for every package's migration notes, and check the listed downstreams when they move to `0.23`.

Test in each language that a new route and a new claim are neither listed nor resolvable, locally and from a peer, until `announce()`. Run `just test interop --all`.

Public API: breaking in every package above. Wire: none.

## Required

- [Cut rs/moq-net and rs/moq-wire over to native Rattle core and delete legacy engine](/quest/0.23/moq-net-redesign/cutover-rs.md) - cuts `rs/moq-net` onto `rattle/route_node` before migrating ~1,300 route constructor call sites
- [Cut @moq/net (js/net) over to Rattle WasmGC or thin edge client and delete legacy TS mirror](/quest/0.23/moq-net-redesign/cutover-js.md) - cuts `js/net` onto the redesigned engine before migrating JS route call sites

## Closes

- [#12932](https://github.com/moq-dev/moq/issues/12932)

## Related

- [Keep a binding's broadcast live while any publishing handle is alive](/quest/0.23/ffi-route-ownership.md) - edits the same `MoqRoute` (`rs/moq-ffi/src/origin.rs:154` and its `MoqRoute::new` constructor)
