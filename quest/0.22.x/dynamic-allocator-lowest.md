# [M] Offer the top simulcast rendition when viewers' links differ

## Goal

A simulcast publisher sending over several connections at once (`moq --listen`, or any `Allocator::lowest` / `bandwidth::Lowest`) offers its top rendition to a viewer whose link carries it, whatever the other viewers' links do, and never switches it on and off in a loop.

Today one slow viewer switches a rendition off for everyone, because the catalog's `enabled` flag is shared. Two problems follow:

- **Stuck off**: while nobody reads the rendition it follows the slowest connected viewer, so one viewer paused on a slow link keeps it off, and a fast viewer who joins later is never offered it.
- **Flapping**: when a fast reader ignores `enabled` and stays subscribed, a slow viewer pinned to the rendition switches it off, unsubscribes, and lets the fast reader's slice switch it back on, over and over.

Non-goals: changing the rate a shared rendition is encoded at (it follows its slowest reader), wire changes, and `js/net`.

## Plan

Split by the advisor from [#12876](https://github.com/moq-dev/moq/pull/12876), which shipped `bandwidth::{Lowest, Member}` and the `moq --listen` cutover.

Following the fastest connection while nobody reads the track is not enough. It was built and reverted there (commit `ceeb790f22`): it fixes the first problem, but a slow viewer pinned to the top rendition then switched it 312 times in 20 seconds, where the current rule leaves it off. Switching off removes the slow reader, which is what lets the rate rise again.

Where it is decided: `Fold::followed` in `rs/moq-net/src/model/bandwidth.rs` picks the slice and whether it is `probed`, and `rate::Control::update` in `rs/moq-mux/src/rate.rs` disables a rendition only while it is `probed`.

Verify on the real binary, in `rs/moq-cli/src/integration/adapt.rs`, with `--rendition low=0.25`, one viewer on a 200 kbps link and one on an open link:

- the slow viewer plays the top rendition, then pauses, and the fast one joins: the top is offered (commit `ceeb790f22` has this test);
- the slow viewer resubscribes to the top whenever it is offered, with the fast one on the low rendition, and again with it staying on the top throughout: the top does not flap.

Use a shaper burst of 1 byte. With a larger one, [#13085](https://github.com/moq-dev/moq/issues/13085) raises the slow link's estimate and hides the problem.

## Waiting

- Maintainer: when several connections share a simulcast publisher, what may switch a rendition off? The catalog is shared, so off for one viewer is off for all.
  - Only when no connection can carry it (Recommended) - fixes both problems, and slow viewers still step down through their own player; a slow viewer that insists on the top rendition lowers its bitrate for others instead
  - Any slow reader, with a growing delay before it is offered again - keeps today's rule and limits the flapping, but one slow viewer still takes the rendition from fast ones for a while
  - Any slow reader, as today - no work, and both problems stay

## Closes

- [#12781](https://github.com/moq-dev/moq/issues/12781)

## Related

- [Adapt publisher encoder bitrate from viewer .echo reports in Rust and @moq/publish](https://github.com/moq-dev/moq/pull/12741) - complementary publisher bitrate adaptation through relays via viewer `.echo` tracks
