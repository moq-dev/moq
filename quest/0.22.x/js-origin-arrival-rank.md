# [M] A route arrival at a JS origin re-ranks only what it changes

## Goal

In `@moq/net`, a route arriving at, changing at, or leaving one path of an
`Origin` costs each reader of that path (listings, `routes()` cursors, and the
consumes resolving through it) work that does not grow with the other routes
already there (a log factor at most), so a burst of N routes at one path, such
as a lite-07 peer's claims that `forwardAnnounced` files into the origin, is
linear in N per reader. What each reader is told, and in what order, stays as
today.

## Plan

Found by [moq-dev/moq#11581](https://github.com/moq-dev/moq/pull/11581), which
made the same change for `Routed` and the consume cache through `Ranking`
(`js/net/src/ranking.ts`), and for Rust's cursor root rows. In
`js/net/src/origin.ts` each path's routes are an array (`entries.unshift` on
insert, `indexOf` and `splice` on removal), `#candidatesAt` copies and
re-sorts every route at the path on each read, and the listing views pick
through `firstEligible`, which builds an `Epochs` over all of them.

- Keep each path's routes in a `Ranking` (or the same order it keeps), so an
  arrival or departure costs a log factor and a pick reads the front. A
  covering pick keyed on the requested path takes a ranking per requested
  path, as `Routed`'s scope roots and the consume cache's cached paths do.
- Add a bench sweeping routes at one path × readers of an origin, as
  `js/net/bench/routed-claims.ts` does for a session, and report before and
  after.
- Keep today's full pick as a test oracle over random arrivals, re-prices,
  epoch restarts, drains, and ends, as `js/net/src/ranking.test.ts` does.

Public API and wire: none.

## Related

- [JS session announce forwarding per changed path](/quest/0.22.x/js-originated-per-path.md) - the originated table's rebuild across paths, where this is the ranking at one path
