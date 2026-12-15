# [S] Park Front track listings on retryable source errors during same-identity failover

## Goal

When a `Front`'s active source track listing in `rs/moq-net/src/model/origin.rs` (`FrontStep::Listed`) fails with a reroutable or reconnectable error classified via `err.retry()` (never matching on error variants directly per `AGENTS.md`), the `Front` parks its listing state and reconciles cleanly when a same-identity standby takes over (matching `Ok(None)`), instead of permanently aborting downstream `Tracks` readers with `StreamError::Unroutable` while the broadcast stays announced. Terminal `Retry::Never` errors (such as `StreamError::NotSupported` or `StreamError::Unauthorized`) still propagate to readers, real broadcast withdrawals still end listings cleanly, and a partial inventory is never marked synced.

Non-goals: polling for track listings, masking terminal `Retry::Never` errors like `StreamError::NotSupported`, or matching on concrete `Error` / `StreamError` variants instead of using `err.retry()`.

## Plan

Taken from [#11678](https://github.com/moq-dev/moq/issues/11678), where established `Tracks` readers permanently terminated with `StreamError::Unroutable` during same-identity failover even though the broadcast remained announced and a standby took over.

Guidance:

1. **Park retryable listing failures in `rs/moq-net/src/model/origin.rs` (`FrontStep::Listed`)**:
   - Inspect `FrontStep::Listed(result)` (`rs/moq-net/src/model/origin.rs:6377-6422`):
     - Today `Ok(None)` sets `state.reader = None` (parking the listing so the next winning same-identity source re-opens `source.tracks()` and reconciles added/stale tracks on `Synced`), whereas every `Err(err)` clears `self.listing = None` and calls `self.lister.abort(err)`.
     - Classify `Err(err)` via `err.retry()` (`rs/moq-net/src/error.rs:507`, `Retry::Reroute` / `Retry::Same` vs `Retry::Never`; never match directly on `Error` variants per `AGENTS.md`):
       - When `err.retry()` indicates the failure is retryable/reroutable (e.g. `Retry::Reroute` for `StreamError::Unroutable` or `Retry::Same` for remote link/session loss), park `state.reader = None` (just like `Ok(None)`) while the front still exists, waiting for the route change / standby takeover (or clean front end on real withdrawal) to reopen and reconcile the listing without prematurely marking `lister.synced()`.
       - Check the edge case where the source itself stays the winning route after a `Retry::Same` error (vs being withdrawn/replaced on failover): ensure a listing cannot stay parked forever if the same route survives or re-establishes, and that when the front itself ends (real withdrawal with no standby), parked downstream `Tracks` readers end cleanly.
       - When `err.retry() == Retry::Never` (such as `Error::Stream(StreamError::NotSupported)` or `Error::Stream(StreamError::Unauthorized)`; note `SessionError::Unsupported` is `Retry::Same` on `Error::retry()`), keep the existing behavior: clear `self.listing = None` and call `self.lister.abort(err)`.
   - Verify whether `js/net` has an analogous front/track-listing path; if so, keep Rust and JS parity per `AGENTS.md`.
2. **Tests (`rs/moq-net/src/model/origin/tests.rs` and session tests)**:
   - Extend `a_front_reconciles_a_failover_after_its_source_listing_ended` (`rs/moq-net/src/model/origin/tests.rs:3299`) with `lister.abort(Error::Stream(StreamError::Unroutable))` in place of `lister.end()`, letting the front consume the error before withdrawing the primary source:
     - Verify the original `Tracks` reader survives and receives `+c` and `-a` upon same-identity standby takeover (without treating partial inventory as synced before the standby sends `Synced`).
     - Verify a real broadcast withdrawal (no standby) still ends the parked reader cleanly.
     - Verify terminal `Retry::Never` errors (`Error::Stream(StreamError::NotSupported)` and `Error::Stream(StreamError::Unauthorized)`) still abort the reader immediately.
   - Add a remote link-loss / session-drop test over `moq-lite-07` confirming listing continuity across same-identity failover.

Public API: none. Wire: none.

## Closes

- [#11678](https://github.com/moq-dev/moq/issues/11678)
