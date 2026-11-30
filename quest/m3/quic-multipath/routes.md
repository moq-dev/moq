# [M] moq-quic compiles a connection once per route

## Goal

A moq-quic connection runs code compiled for exactly the QUIC extensions it
negotiated. `Connection` holds one of a short list of routes, each the same
source compiled with a different set of extensions, and takes its route when
the peer's transport parameters arrive. A connection that negotiated no
extension runs the copy with none compiled in.

This quest lands the seam on `main` with the one route that exists today:
behavior, wire, and public API unchanged, and no row below more than 0.2%
over `main` in Callgrind instructions. It also writes down the rules the next
extension follows. [The protocol quest](/quest/m3/quic-multipath/core.md)
adds the multipath route on top.

Non-goals: multipath itself, any cargo feature, and any change a driver
(moq-tokio, moq-uring) has to follow.

## Plan

Decided 2026-11-30 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7270373641)):
✅ single-path and multipath each get a route that can be optimized hard, and
special-casing single path is accepted (rejected: landing multipath with its
1.4% to 2.4% cost on connections that never use it; trimming its per-packet
checks one by one; one fast path bolted onto the shared layout). Forward
error correction, alone and with multipath, will meet the same problem, so
the answer has to hold for more than one extension.

Measured 2026-11-30 with throwaway prototypes; the planning PR's Evidence
has every count with its commit and command. What they settle:

- Tests at run time cost each extension's non-users 1% to 3.5%: multipath
  1.4% to 3.5% (PR 9897's head), the forward error correction experiment
  1.0% to 1.9%, and one hook object holding the extension 1.1% to 2.4%.
- Specializing code alone does not get it back. Compiling the hot call
  tree twice on PR 9897's layout, 31 functions threaded, left the receive
  and send rows 1.9% to 2.4% over.
- Compiling the whole connection per route does: PR 9897's code, built as
  a one-path and a many-path copy, counted 0.3% to 3.1% under `e88299b48`
  on the receive, send, and handshake rows and the same on `sent_packets`,
  with all 901 tests passing. Three things it took, none of them optional:
  - A second compiled copy costs the first about 2 points by itself,
    because LLVM inlines a function with one call site and stops once each
    copy calls it. `#[inline(always)]` on those helpers gives it back; a
    plain `#[inline]` does not. The prototype needed 36.
  - The public wrapper's forwards are `#[inline(always)]`.
  - Each route's connection is boxed, which makes a handshake 3% cheaper
    than today's, since the connection is no longer moved by value.
- The same three took two and four copies of the pre-multipath connection
  under the single copy `e88299b48` has, so the second extension does not
  reopen the question.

The cost to weigh honestly is the first of those three. The list of
helpers is found from a Callgrind diff, differs from tree to tree, and
nothing fails when a hand-ported fix adds a helper that needs an entry: the
count moves and no test does. So the counted rows below are part of the
design, not a nicety.

Recommended, open to review. Each is a `Maintainer:` decision on the
planning PR:

- **One source, compiled per route.** A route is a type:

  ```rust
  /// What a connection can do for a stretch of its life; each implementor is one compiled copy
  trait Route {
      const MULTIPATH: bool;
      /// One value per path ID the route can hold
      type Map<T>: Paths<T>;
      // one group of members per extension
  }
  struct Conn<R: Route> { /* today's Connection */ }
  pub struct Connection { inner: Inner }
  enum Inner { One(Box<Conn<One>>), Many(Box<Conn<Many>>) }
  ```

  `impl Connection` becomes `impl<R: Route> Conn<R>` with its bodies
  untouched, and the public `Connection` forwards each method. Shared code
  reaches extension state only through the route's members, so the copy for
  a route without an extension has no test for it, no field for it, and no
  loop over it. The prototype's conversion was +82/-23 lines in
  `connection/mod.rs` on top of PR 9897 and touched none of its roughly
  200 path lookups. "Route" is the maintainer's word; inside moq-quic pick a name
  that cannot be read as the endpoint's CID routing.
- **A connection takes its route when the peer's transport parameters
  arrive, and never changes it again.** It starts on the route with no
  extension. RFC 10069 forbids every multipath mechanism unless both ends
  sent the parameter and forbids remembering it for 0-RTT, so this is the
  one moment the route can be known. Negotiation completes inside a
  long-header packet, so the test for it sits outside the 1-RTT loop, and
  the route with no extension stops at that packet: the rest of the
  datagram and any buffered 1-RTT packets go to the new route.
- **No cargo feature.** A relay needs both routes in one binary, and every
  SDK that ships wants multipath for failover, so a gate would remove a
  copy from no build anyone runs.
- **Routes grow as a chain, not as the product of the extensions.** The
  route with no extension always exists. Each extension that lands adds one
  route holding it and every extension before it, so no existing route gets
  slower. Any other combination runs on the smallest route that contains
  it, until a consumer runs that combination and a count shows it needs its
  own. A copy costs 45 to 130 KB of code, about a second of release build,
  and one more 1.5 second run of the suite.

The rules an extension follows, to be written into `rs/moq-quic/README.md`
with this quest:

1. Its state and its tests for "is this in use" hang off members it adds to
   `Route`. The route with no extension gives each member the empty
   implementation, so nothing of the extension is left in that copy. What
   it must add to shared code (a frame, a transport parameter, a field of a
   sent packet's record) stays on cold paths.
2. Its negotiation settles, from the transport parameters alone, whether a
   connection needs its route, in each direction. An extension whose use
   is only known later holds every connection that offered it on its route.
3. It does not make another route slower: the PR that adds it counts the
   rows below before and after on every route. A helper both copies call
   that LLVM stopped inlining shows up there and nowhere else, and gets
   `#[inline(always)]`.
4. Its own code lives in its own module. Code two extensions share stays in
   the connection, written against the route.
5. Every route runs the tests of the route with no extension, negotiated
   and idle, beside its own.

What to build:

- The seam, as above, with `One` as the only route and `Paths<T>` holding a
  single path. `Datagrams` borrows the fields it needs rather than the
  whole connection, so no public handle names the route.
- The handover point: where the route with no extension stops and returns
  the rest of a datagram, exercised by a route that exists only in tests.
- `rs/moq-quic/README.md`: the carried change, what a port from quinn has
  to know (bodies apply as before; a new public method also needs its
  forward; a new helper on the send or receive path may need its
  attribute, which only a count shows), and the rules above.
- The rows the bound names, counted every night: receive, send, and
  handshake, each over many iterations on a warmed connection. Today the
  counter skips the receive benches written with `iter_custom`, counts one
  call of the rest, which is a lazily built connection's first, and has no
  handshake bench.
  [moq-dev/moq#9854](https://github.com/moq-dev/moq/pull/9854) moves every
  bench to swole and may land first; write the rows in whichever harness
  `main` has.

Verify it two ways:

- `just rs instructions compare` against `main` for those rows, from a
  build that did not go through an incremental compile: no row more than
  0.2% over. Boxing should put the handshake under.
- The moq-quic suite passes unchanged, and a differential test drives a
  connection that changes route at each packet it can against one built on
  the target route, and finds the same bytes sent.

Public API: none. Wire: none.

## Related

- [Every counted bench repeats its instruction count](/quest/m3/repeatable-instruction-counts.md) - a count through the `mbx` cargo shim moves by up to 0.7%, found planning this
- [Slab-pooled zero-copy moq-quic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - rewrites the same hot paths, against the route once this lands
