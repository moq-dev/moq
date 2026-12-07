# [M] moq-transport reissues a FETCH after a credential rotation

## Goal

A moq-transport session already authorizes with one session credential: a
verified token on any read or discovery request joins the session's scope, and
the dialer carries its credential on SUBSCRIBE, FETCH, TRACK_STATUS, and
SUBSCRIBE_NAMESPACE, renewing every live SUBSCRIBE and SUBSCRIBE_NAMESPACE with
REQUEST_UPDATE when it rotates. What remains is the FETCH and its proof against a
previous-release acceptor, which renews only the request a token arrives on.

A FETCH can't be updated after `FETCH_OK`, so an unfinished FETCH whose old
credential would lapse first is reissued with the new one from the first object
it has not received, and no object is lost. Test the dialer against a
previous-release acceptor: renewing on one request must not let its other
requests expire there.

Not goals: new public API, any moq-lite change, per-subscription credentials,
and kind-scoped grants.

## Plan

- **Reissue** (`ietf/subscriber.rs` `FetchRun`, `js/net/src/ietf/subscriber.ts`
  fills): on rotation, cancel an unfinished FETCH that carried the old credential
  and send a new one starting at the first object not yet received. Continuing
  the group being written needs its producer to resume mid-group rather than
  start a new one at the run's first object (`RangeFetch::start`).
- **Previous-release lane**: run a released relay with JWT auth over
  moq-transport against the current dialer, rotating the token while a
  subscription, a SUBSCRIBE_NAMESPACE, and a stalled FETCH are live.
  `just test wire-compat` leaves IETF drafts out and runs its relay anonymous,
  so it needs a new lane.
- **Tests**: a rotation while a FETCH is stalled reissues it and loses no
  object, on drafts 18 to 23.

## Related

- [moq-dev/moq#10144](https://github.com/moq-dev/moq/issues/10144) - the session credential this finishes
