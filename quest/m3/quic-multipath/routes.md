# [M] kuic compiles a connection once per route

## Goal

kuic's connection becomes `Conn<R: Route>` behind the unchanged public
`Connection`, so a route can be compiled without what only another route
needs. This quest lands that seam on `main` with the one route that exists
today, the one-path route: behavior, wire, and public API unchanged, and
within [the epic's baseline](/quest/m3/quic-multipath/README.md) of its
merge-base. It also writes down which extensions earn a route.
[The protocol quest](/quest/m3/quic-multipath/core.md) adds the many-path
route on top.

Non-goals: multipath itself, any cargo feature, and any change a driver
(moq-tokio, moq-uring) has to follow.

## Plan

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#10010](https://github.com/moq-dev/moq/pull/10010#issuecomment-7281104865));
the [epic](/quest/m3/quic-multipath/README.md) has every decision with what
it rejected. The ones this quest builds:

- ✅ One source compiled per route, `Conn<R: Route>` behind `Connection`,
  with route-only state behind the route type and inlining forced only
  where a count still needs it (rejected: the prototype as it stood; two
  hand-written orchestrators).
- ✅ Two routes for now. Only an extension that changes what every packet
  carries or keeps earns a route (rejected: a route per landed extension;
  one per combination).
- ✅ No cargo feature.
- ✅ This seam lands first, as its own PR.

What the prototypes showed, so this is not measured again (commits and
commands are in that PR's Evidence):

- Tests at run time cost a connection that uses no extension 1% to 4%:
  51 of kuic's 115 counted rows are more than 1% over with PR 9897's
  multipath, and a forward error correction experiment cost 1.0% to 1.9%.
- Compiling only the hot call tree a second time, on the shared layout,
  recovered half a point.
- Compiling the whole connection per route recovered the rest on the
  receive, send, and handshake rows, but the prototype is not the design.
  It kept PR 9897's per-path layout on the one-path route and forced 36
  helpers inline to make up for it. That moved benches it was not aimed at
  (`schedule` rows by -23% to +10%), left 20 of 115 rows more than 1% over,
  and took 28% to 30% more instruction-cache refills per instruction on
  real hardware, with cycles per instruction inside the noise.
- A second compiled copy costs the first about 2 points of instructions by
  itself: LLVM inlines a function with one call site and stops once each
  copy calls it. A plain `#[inline]` does not bring it back;
  `#[inline(always)]` does, at the price above.
- Boxing the connection inside `Connection` cut a handshake's instructions
  by 4.6%, since the 7 KB connection is no longer moved by value.
- Even with every forward forced inline, a second route cost the rows that
  call many small methods (`connection_blocked`, 64-byte writes) 1% to
  2.3%.

The shape:

```rust
/// What a connection is compiled for; each implementor is one compiled copy
trait Route {
    /// How a path is named inside this route
    type Path: Copy;
    /// One value per path the route can hold
    type Paths<T>;
    // with the protocol quest: what only several paths need
}
struct Conn<R: Route> { /* today's Connection */ }
pub struct Connection { inner: Inner }
enum Inner { One(Box<Conn<One>>) /* the protocol quest adds Many */ }
```

- `impl Connection` becomes `impl<R: Route> Conn<R>` with bodies untouched,
  and `Connection` forwards each public method. The prototype's conversion
  of pre-multipath code was 409 added lines in `connection/mod.rs`, 363 of
  them a generated wrapper.
- **The one-path route keeps today's layout.** `Conn<One>`, a path's
  record, a sent packet's record, and the endpoint's record of a connection
  are the size they are on `main` when this lands, and a test asserts it,
  so a later route cannot grow them unnoticed.
- **A path ID cannot alias path 0.** The one-path route names its path with
  a type that has one value, and an ID from the application, the endpoint,
  or a frame becomes that type through a conversion that can fail. The
  prototype's one-path map only `debug_assert`ed the ID, so a release build
  would have answered `path_stats` or `abandon_path` for any ID with
  path 0.
- **No public handle names the route.** `Datagrams` borrows the fields it
  needs, not the connection.
- **Stream calls do not pay for the route.** `connection_blocked` and the
  small-write rows are the check: they call `streams()` and `send_stream()`
  far more often than they move a packet. Boxed routes and forced-inline
  forwards are measured; if those rows still move once a second route
  exists, shared state at the same offset in every route lets a forward's
  arms compile to one.

Which extensions earn a route, to be written into `rs/kuic/README.md`
beside the carried change:

1. A route is a compiled copy of the connection, and each one costs every
   other in inlining, instruction cache, code size, and a run of the suite.
   Only an extension that changes what every packet carries or keeps, as
   multipath's per-path packet numbers do, earns one, and only when a
   count shows its tests cannot stay.
2. A cold-path extension stays outside routes, as `RESET_STREAM_AT` does
   today and address discovery and the preferred address are planned to: a
   frame arm, a transport parameter, a field nothing reads per packet.
3. An extension that taps every packet without changing the layout is
   measured before it is placed. The forward error correction experiment
   is the example: 1.0% to 1.9% as run-time tests on connections that never
   use it, 1.1% to 2.4% as a hook object, and nothing left once compiled
   out of a route. Its transport parameter was only an offer to receive, so
   a connection could not know from the handshake whether it would be used;
   an extension that earns a route has to settle that there, in each
   direction.
4. A route never makes another slower. The PR that adds one counts every
   route against [the baseline](/quest/m3/quic-multipath/README.md).

What to build:

- The seam, as above, with the one-path route alone.
- `rs/kuic/README.md`: the carried change, what a port from quinn has to
  know (bodies apply as before; a new public method also needs its
  forward), and the four rules above.
- The rows the bound names, counted every night: receive, send, and
  handshake, each over many iterations on a warmed connection. Today the
  counter skips the receive benches written with `iter_custom`, counts one
  call of the rest, which is a lazily built connection's first, and has no
  handshake bench.
  [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every
  bench to swole and may land first; write the rows in whichever harness
  `main` has. swole's `bench` mode reads hardware counters in passes of
  five events, but only for benches on its own harness, so until then the
  hardware part of the baseline is `perf stat` on the bench binaries.
- `sh/rs/instructions.sh` refuses a `cargo` that is the `mbx` shim, or
  takes it off `PATH`, and a count after a comment-only edit equals the one
  before it. A rebuild through `mbx` counted up to 0.7% differently for the
  same source ([repeatable counts](/quest/m3/repeatable-instruction-counts.md)).

Acceptance is [the epic's baseline](/quest/m3/quic-multipath/README.md)
against this PR's merge-base, plus the kuic suite passing unchanged. One
thing it cannot show: with one route compiled there is no second caller for
any helper and no second copy in the binary, so the inlining and
instruction-cache cost of a second route is not exercised here.
[The protocol quest](/quest/m3/quic-multipath/core.md) carries that gate.

Order with the work around it:

- [The relay fast path's QUIC engine](/quest/m4/relay-fast-path/quic-engine.md)
  rewrites the send and receive loops, the stream scheduler, and packet
  protection. It lands after this and the protocol quest and writes
  against `Conn<R>`; whichever inline attributes remain by then are counted
  again there, since about half of the prototype's sat in code it replaces.
- [Idle connection state](/quest/m3/idle-conn-memory/quic-state.md) boxes
  the Initial and Handshake spaces behind a `Spaces` type. That is the same
  seam the protocol quest puts per-path spaces behind, so the second of the
  two to land builds on the first's type and not beside it.

Public API: none. Wire: none.

## Related

- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - where the `mbx` drift was found; this quest fixes the script
- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - rewrites the same hot paths, against the route once this lands
- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - its `Spaces` type and the route's per-path spaces are one seam
- [kuic's cost is measured every night](/quest/m4/perf/kuic-series.md) - takes over from the epic's interim baseline
