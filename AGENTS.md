MoQ (Media over QUIC) is a live media delivery protocol providing real-time latency at massive scale.

Start with [doc/setup/repository.md](doc/setup/repository.md) to locate features, examples, and tests. Trust this checkout's source over published API references. Run `just check` (or `just ci` before pushing) inside the Nix dev shell.

# Domain Invariants

- The same identity (broadcast+track+group+frame) always has the same content; use a new identity for new content. A publisher breaking this hurts only its own broadcast: spend no cycles detecting it, only guarantee it never panics, costs unbounded work, or affects other broadcasts.
- A cache only makes things faster: what a subscription delivers never depends on what a copy happens to hold. Answer from cache only what you can prove upstream would answer; otherwise update the upstream subscription and wait.
- Never match on errors.
- Learn of state changes (broadcast live, peer status) through MoQ (a track, announcement, or session auth verdict), not polling endpoints or timer loops.
- `moq-lite` and `moq-net` take priority over IETF `moq-transport`; ignore IETF requirements with no clear behavioral benefit and never add public API for IETF-only features.
- Impair networks with bufferbloat (queuing until packets drop), not random loss. Anything that fans out gets a benchmark swept over both axes.
- Model lifecycles as one enum/union whose variants carry their data, mark terminal only after fallible work, and guard each value with one lock (`REVIEW.md` -> State).

# Public API & Cross-Package Sync

- Enforce policy where the object is created, not verified (e.g. signer bounds token lifetime; verifier accepts valid tokens). Do not add `allow-*` opt-out flags. Never encode special cases inside values (no `u64::MAX` sentinel, no reserved string prefixes/chars; use `0`, a separate type/message, a typed field, or a boolean); only exception: a path segment's leading `.` hides it from announce discovery and grants excluding hidden paths.
- Nest related API, config, and output fields under their shared role, prefer modules over one-off packages, and mirror API names across Rust, JS, and bindings.
- Wire changes stay backwards compatible with published versions (`-wip` versions break freely). The newest and previous relay releases must interoperate side-by-side during rollouts.
- Wire or API changes with a counterpart across Rust and JS (`moq-net`/`js/net`, `hang`/`js/hang`, `moq-auth`/`js/auth`) update both sides in the same PR, whichever side starts the change. Wire changes update their matching `drafts/` spec in the same PR.
- `moq-ffi` powers every SDK except Rust and JS: binding changes update every language wrapper together.
- Wire, `moq-ffi`, or gateway changes run `just test interop --all` (plain `interop` is Rust-only).
- Scope boundary: ask before planning or building work a large live-media platform would not use (mesh networking, robotics, AI agents, P2P, TCP tunnels).

Quests: before any work, run `quest context` and follow it, unless this session already holds its rules.
The `quest` binary and its skills come from the kixel-ai/quest flake input; change them upstream and bump the input.
