# [XS] End a kixel-net grant cleanly when an answered Auth Stream closes

## Goal

When an acceptor closes its side of an Auth Stream (FIN without `AUTH_ERROR`, or reset) after already sending `AUTH_OK`, `kixel-net` ends the grant with an accurate refusal instead of overwriting it with `Refused(CloseCode::NOT_SUPPORTED, "no answer")`; the acceptor keeps its send side open when an opener closes its send side of the connection's own empty-`AUTH` stream (so closing the opener's side keeps the connection's grant without triggering an acceptor FIN); and `drafts/draft-lcurley-kixel.md` states clearly that an acceptor ending its side of an Auth Stream ends the grant.

Non-goals: keeping a grant active after the acceptor closes its side of the Auth Stream (`draft-lcurley-kixel.md` defines an endpoint's scope as the union of grants on its open Auth Streams), or changing `AUTH_ERROR` or pre-answer reset semantics.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [#13283](https://github.com/moq-dev/moq/issues/13283)): ✅ on unpublished `kixel-00-wip`, an acceptor ending its Auth Stream with FIN after `AUTH_OK` (without `AUTH_ERROR`) ends the grant, matching `drafts/draft-lcurley-kixel.md`'s rule that scope is the union of grants on open Auth Streams; report an accurate refusal/ended reason instead of `Refused(NOT_SUPPORTED, "no answer")` and state this explicitly in the draft (rejected: preserving `Verdict::Granted` after FIN).

Verified on `origin/main`:
- `rs/kixel-net/src/link/auth.rs:348-392` (`Streams::poll_presenting`): when `reader.poll_message::<AuthReply>(waiter)` returns `None` (FIN or stream reset via `Recv::optional` in `rs/kixel-net/src/link/stream.rs:42-50`), `poll_presenting` unconditionally records `Verdict::Refused(Refusal::new(CloseCode::NOT_SUPPORTED, "no answer"))`, even when `asking.verdict` already holds `Some(Verdict::Granted(_))`.
- `drafts/draft-lcurley-kixel.md:148-165`: `## Grants` states "An endpoint's scope is the union of the grants on its open Auth Streams." `## Auth Stream` covers `AUTH_ERROR` followed by FIN, a reset before any answer (`AUTH_ERROR(NOT_SUPPORTED)`), and the opener closing its side ("The opener withdraws a credential by closing or resetting its side. The connection's own keeps its grant.", lines 157-158). Today, when an opener closes its send side of the connection's own empty-`AUTH` stream, `Deciding::poll_read`'s `Withdrawn` arm (`rs/kixel-net/src/link/auth.rs:463-466`) calls `self.writer.finish()` and drops the `Deciding` entry even though `each_deciding` (`lines 422-426`) keeps `CONNECTION`'s grant live, which both sends a FIN while the grant is still active and prevents sending later updates or `AUTH_ERROR` on that stream.
- Culprit PR: [moq-dev/moq#13247](https://github.com/moq-dev/moq/pull/13247).

Steps:
1. In `rs/kixel-net/src/link/auth.rs` (`Streams::poll_presenting`), inspect the existing `asking.verdict` when `recv.optional()?` returns `None`:
   - If no answer arrived yet (`asking.verdict` is `None`), keep `Verdict::Refused(Refusal::new(CloseCode::NOT_SUPPORTED, "no answer"))`.
   - If a grant was already received (`Some(Verdict::Granted(_))`), end the grant with an accurate refusal instead of `NOT_SUPPORTED` / `"no answer"` (for example `CloseCode::UNAUTHORIZED` with `"ended"` or `"revoked"`, matching `Issued::drop` at `rs/kixel-net/src/link/auth.rs:177-180`), so `state.auth.granted()` drops the grant and `Presented::poll_verdict` reports the ended refusal.
2. In `rs/kixel-net/src/link/auth.rs` (`Deciding::poll_read`), keep the acceptor's send side open when the opener closes its send side of `CONNECTION` (`self.id == Some(CONNECTION)`): stop reading from `reader` (e.g. `reader: Option<Reader<S>>` set to `None`) and return `Poll::Pending` instead of calling `self.writer.finish()` and dropping `Deciding`. That way an opener closing its send side of the connection's own Auth Stream keeps the grant live and still receives future `AUTH_OK` updates or `AUTH_ERROR` without receiving an acceptor FIN, making an acceptor FIN/reset after `AUTH_OK` unambiguous on every Auth Stream. (A stream reset / `STOP_SENDING` from the peer still ends `Deciding` via `poll_answer`'s `writer.poll_flush` error, and `self.deciding.len()` remains bounded by `limit + 1`.)
3. In `drafts/draft-lcurley-kixel.md` (`## Auth Stream`, around lines 153-163), add one clear sentence specifying that an acceptor ending its side of an Auth Stream (FIN without `AUTH_ERROR`, or reset) after `AUTH_OK` ends the grant, and clarify alongside lines 157-158 that when the opener closes its side of the connection's own Auth Stream, the acceptor keeps its side open while the grant stands.
4. Add unit tests in `rs/kixel-net/src/link/tests.rs` (using `Victim` and raw Auth Streams) covering:
   - Acceptor sends `AUTH_OK` and then FIN (and reset) without `AUTH_ERROR`: the grant is dropped from `link.granted()`, `Presented::poll_verdict` returns the accurate ended refusal (not `CloseCode::NOT_SUPPORTED` / `"no answer"`), and the link stays open.
   - Acceptor closes or resets the Auth Stream before any `AUTH_OK`: `Presented::poll_verdict` still returns `Refused(CloseCode::NOT_SUPPORTED, "no answer")`.
   - Opener sends empty `AUTH`, gets `AUTH_OK`, and closes its send side with FIN: the acceptor keeps the connection's grant live, does not FIN its send side, and still delivers a subsequent grant update or `AUTH_ERROR`.
5. Note overlap: open PR [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) also edits `rs/kixel-net/src/link/auth.rs` and `drafts/draft-lcurley-kixel.md`; rebase/merge cleanly against `main` if `#13303` lands first.
6. Run `just check` and `cargo test -p kixel-net`.

Public API: none. Wire: unpublished `kixel-00-wip` draft clarification only.

## Closes

- [#13283](https://github.com/moq-dev/moq/issues/13283)

## Related

- [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) - open PR also modifying `rs/kixel-net/src/link/auth.rs` and `drafts/draft-lcurley-kixel.md`
- [moq-dev/moq#13247](https://github.com/moq-dev/moq/pull/13247) - culprit PR that added `Streams::poll_presenting`
