------------------------------ MODULE Handover ------------------------------
(***************************************************************************)
(* The client connect policy across GOAWAY handovers, closes, the          *)
(* fallback's probes, and handovers the caller asks for: `Reconnect`       *)
(* (rs/moq-net/src/reconnect.rs) as                                        *)
(* `Connection::run` (rs/moq-tokio/src/connection.rs) drives it and        *)
(* mirrors it into what a `Connection` handle reports.                     *)
(*                                                                         *)
(* Each policy step is one pass of `Reconnect::poll`'s loop that ends in   *)
(* an action, applied to the caller in the same step as `run` does. A pass *)
(* that queues several actions returns the first; the rest wait for later  *)
(* polls, and `run` polls its dial and probe before each, so they can      *)
(* finish in between. A dial or probe finishing is one step:               *)
(* `Shared::connected` then `Reconnect::connected`, or `Reconnect::failed`, *)
(* or `Reconnect::probed`, each followed in the same wait pass by the poll *)
(* that returns what it queued. The peer sends a GOAWAY or closes a        *)
(* session at any time, and every deadline passes at any time, since the   *)
(* configured durations can order them either way.                         *)
(*                                                                         *)
(* A handover this side starts (leaving the fallback, or                   *)
(* `Reconnect::handover`, which `Connection::handover` asks for) has no    *)
(* deadline until its successor is established, and a predecessor closes  *)
(* gracefully only once it is idle and the serving successor has synced    *)
(* its peer's announcements (`Session::poll_synced`).                      *)
(*                                                                         *)
(* `Connection::drain` stops the loop as `close` does, then sends the live *)
(* session a GOAWAY and closes it once idle or at its deadline. That wait, *)
(* `hold`, and the predecessor's cap are left to moq-tokio's tests.        *)
(*                                                                         *)
(* Scope: one target, redirects between endpoints the policy accepts plus  *)
(* one it refuses, no retry window, no token contents, not connecting      *)
(* once, and no redirect-loop scoring. A session's age stands in for its   *)
(* tenure: 1 is past `Backoff::healthy`. Until a session has been          *)
(* established, which takes the peer accepting its credential or a GOAWAY, *)
(* or on a silent version (moq-lite 03/04, no answer) one past that bar, a *)
(* failed dial or a closed session ends the policy                         *)
(* (`Reconnect::established`), with fixed tokens or with `Dials` asking   *)
(* the caller for each dial's tokens (`Reconnect::with_dials`): then every *)
(* dial and probe waits for its answer, which presents it or ends the      *)
(* policy.                                                                 *)
(***************************************************************************)
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    Endpoints,    \* where a dial can land
    Start,        \* the configured target
    Refused,      \* a GOAWAY URI `Redirect::target` refuses
    Restart,      \* `Config::restart`: "redial" or "handoff"
    Dials,        \* whether `Reconnect::with_dials` asks for each dial's tokens
    Calls,        \* whether the caller calls `Reconnect::handover`
    MaxSessions   \* sessions that connect in one behaviour

Sessions == 1..MaxSessions
None == 0
\* A GOAWAY's URI: "" (restart in place), an endpoint, or Refused.
NoGoaway == "-"
Uris == {""} \cup Endpoints \cup {Refused}

VARIABLES
    phase,     \* `Reconnect::phase`: "start" (Start and Next), "signing", "dialing", "live", "backoff", "done"
    live,      \* the live session (`Live::session`), or None
    watch,     \* whether `Live::goaway` is still watched
    probe,     \* `Live::probe`: "none", "wait" (due later), "due", "signing", "dialing"
    pred,      \* `Reconnect::predecessor`'s session, or None
    target,    \* `Reconnect::targets`, one address
    queue,     \* `Reconnect::queue`, as action names
    sess,      \* sess[s]: session s
    used,      \* sessions connected so far
    timer,     \* timer[t]: whether that deadline has passed
    dial,      \* the dial `run` holds: "none", "dial", or "handshake" (a probe that got through)
    dialTo,    \* the endpoint that dial reaches
    probing,   \* whether `run` holds a probe
    lc,        \* `Lifecycle`: "connecting", "live", "offline", "closed"
    lcSess,    \* `Live::session` while lc = "live"
    migrating, \* `Live::migrating.is_some()`
    spred,     \* the predecessor `Shared` mirrors for `Connection::close` and `drain`
    started,   \* `Presence::sessions_started`
    ended,     \* `Presence::sessions_ended`
    misdials,  \* 1 once a dial went elsewhere than an unheeded redirect named
    established, \* `Reconnect::established`: a session was reported established
    requested, \* `Reconnect::requested`: a handover held for the dial or the predecessor
    capped,    \* whether the predecessor's handover deadline runs (`Predecessor::deadline`)
    cut        \* 1 once a handover the caller asked for cut short a predecessor still open

policyVars == <<phase, live, watch, probe, pred, target, queue, sess, used, timer,
                dial, dialTo, misdials, requested, capped, cut>>
callerVars == <<lc, lcSess, migrating, spred, started, ended, probing>>
lifeVars == <<established>>
heldVars == <<requested, capped, cut>>
vars == <<policyVars, callerVars, lifeVars>>

\* A session: where it reached, whether it is open and who closed it ("peer",
\* "abort" for `Session::abort`, "drain" for a `start_close` that finished),
\* whether a `start_close` began, the GOAWAY it got, its age, whether it
\* carries no subscription or fetch, whether the policy acted on its GOAWAY,
\* whether we sent our own, whether the policy watches its GOAWAY as the
\* predecessor (`Predecessor::redirect`, set when a probe moved us off it),
\* whether the peer accepted its credential (`Session::poll_accepted`), which a
\* close leaves as it was, whether its version never answers the credential
\* (`Session::is_silent`), and whether the policy reported it established
\* (`Live::established`), the only point a caller serves it from, and whether it
\* holds its peer's initial announcements (`Session::poll_synced`). Asking about a
\* new prefix makes a session unsynced again; that is left out, which only drops
\* orderings where a predecessor waits longer.
Fresh(e) == [ep |-> e, open |-> TRUE, by |-> "", closing |-> FALSE,
             goaway |-> NoGoaway, age |-> 0, idle |-> FALSE, heeded |-> FALSE,
             sent |-> FALSE, watched |-> FALSE, accepted |-> FALSE, silent |-> FALSE,
             served |-> FALSE, synced |-> FALSE]
Unused == [Fresh(Start) EXCEPT !.open = FALSE]

Timers == {"dial", "backoff", "probe", "handover"}

Init ==
    /\ phase = "start"
    /\ live = None
    /\ watch = FALSE
    /\ probe = "none"
    /\ pred = None
    /\ target = Start
    /\ queue = <<>>
    /\ sess = [s \in Sessions |-> Unused]
    /\ used = 0
    /\ timer = [t \in Timers |-> FALSE]
    /\ dial = "none"
    /\ dialTo = Start
    /\ probing = FALSE
    /\ lc = "connecting"
    /\ lcSess = None
    /\ migrating = FALSE
    /\ spred = None
    /\ started = 0
    /\ ended = 0
    /\ misdials = 0
    /\ established = FALSE
    /\ requested = FALSE
    /\ capped = FALSE
    /\ cut = 0

Open(s) == s # None /\ sess[s].open
Abort(sx, s) == IF s # None /\ sx[s].open
                THEN [sx EXCEPT ![s].open = FALSE, ![s].by = "abort"]
                ELSE sx

(***************************************************************************)
(* The caller's side: what `run` does with each action. `p` is the policy's *)
(* predecessor once the pass ends, which `Reconnect::predecessor` reads.    *)
(***************************************************************************)

\* `Action::Established`: `Shared::connected` with the live session `s`.
OnEstablished(s) ==
    /\ ended' = IF lc = "live" THEN ended + 1 ELSE ended
    /\ spred' = IF lc \in {"live", "offline"} THEN spred ELSE None
    /\ started' = started + 1
    /\ lc' = "live"
    /\ lcSess' = s
    /\ migrating' = FALSE
    /\ UNCHANGED probing

\* `Shared::predecessor`.
Mirror(p) == spred' = IF lc \in {"live", "offline"} THEN p ELSE spred

\* `Action::Migrating`: `Shared::migrating` with the policy's predecessor. The
\* mirrored one means the replacement on top of it closed, and the handle
\* serves on it again; any other is the live session, which got the GOAWAY,
\* and is mirrored as it. Leaving the fallback drops the probe in flight.
OnMigrating(p) ==
    /\ IF lc = "live" /\ p # None
       THEN /\ migrating' = TRUE
            /\ IF spred = p
               THEN /\ lcSess' = p
                    /\ UNCHANGED spred
               ELSE /\ spred' = p
                    /\ UNCHANGED lcSess
       ELSE UNCHANGED <<migrating, spred, lcSess>>
    /\ probing' = FALSE
    /\ UNCHANGED <<lc, started, ended>>

OnRetired ==
    /\ Mirror(None)
    /\ UNCHANGED <<lc, lcSess, migrating, started, ended, probing>>

\* `Shared::offline`.
OnOffline ==
    /\ lc' = IF lc \in {"live", "offline"} THEN "offline" ELSE lc
    /\ ended' = IF lc = "live" THEN ended + 1 ELSE ended
    /\ lcSess' = None
    /\ migrating' = FALSE
    /\ probing' = FALSE
    /\ UNCHANGED <<spred, started>>

\* `Action::Done`: `Shared::predecessor(None)`, then `Shared::end`.
OnDone ==
    /\ lc' = "closed"
    /\ ended' = IF lc = "live" THEN ended + 1 ELSE ended
    /\ lcSess' = None
    /\ migrating' = FALSE
    /\ spred' = None
    /\ probing' = FALSE
    /\ UNCHANGED started

\* `p` is the predecessor, or for `Established` the session the action carries,
\* which a GOAWAY in the same pass already moved out of the live slot.
Apply(a, p) ==
    CASE a = "Established" -> OnEstablished(p)
      [] a = "Migrating" -> OnMigrating(p)
      [] a = "Retired" -> OnRetired
      [] a = "Offline" -> OnOffline
      [] a = "Done" -> OnDone

\* Return the first of `q`, queuing the rest.
Emit(q, p) ==
    /\ queue' = Tail(q)
    /\ Apply(Head(q), p)

CallerSame == UNCHANGED callerVars

(***************************************************************************)
(* The policy: one pass of `Reconnect::poll`'s loop.                        *)
(***************************************************************************)

\* `Reconnect::done`: the live session and the predecessor go with the policy.
Done ==
    /\ phase' = "done"
    /\ live' = None
    /\ pred' = None

\* A queued action, returned before anything else.
Pop ==
    /\ queue # <<>>
    /\ Emit(queue, pred)
    /\ UNCHANGED <<phase, live, watch, probe, pred, target, sess, used, timer,
                   dial, dialTo, misdials>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* A replacement serves only once established: until then it may be a refusal.
Serving == phase = "live" /\ sess[live].served

\* The live session is due its `Action::Established`, which `poll` returns
\* before reading its GOAWAY or close.
\* Uptime stands in for the peer's answer only on a version that has none.
Healthy(s) == sess[s].silent /\ sess[s].age >= 1
EstablishDue == phase = "live" /\ ~sess[live].served /\ (sess[live].accepted \/ Healthy(live))

\* The predecessor closed or overstayed its handover: `Predecessor::poll`. One
\* this side left has no deadline until its successor is established.
PredDue == pred # None /\ (~sess[pred].open \/ (capped /\ timer["handover"]))

\* The successor was established: a predecessor this side left starts its cap
\* (`Predecessor::replaced`).
Cap ==
    IF pred # None /\ ~capped
    THEN /\ capped' = TRUE
         /\ timer' = [timer EXCEPT !["handover"] = FALSE]
    ELSE UNCHANGED <<capped, timer>>

Retire ==
    /\ queue = <<>>
    /\ PredDue
    /\ sess' = Abort(sess, pred)
    /\ pred' = None
    /\ Emit(IF Serving THEN <<"Retired">> ELSE <<"Retired", "Offline">>, None)
    /\ UNCHANGED <<phase, live, watch, probe, target, used, timer, dial, dialTo,
                   misdials>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* `Predecessor::poll_idle`, only while a replacement serves and has synced. It returns
\* nothing, so it shares its pass with whatever the phase returns; it is a
\* step of its own here, which only adds orderings.
IdleClose ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ Serving
    \* A successor that closed released its snapshots unsynced: its close decides instead.
    /\ sess[live].open
    /\ sess[live].synced
    /\ pred # None
    /\ sess[pred].idle
    /\ ~sess[pred].closing
    /\ sess' = [sess EXCEPT ![pred].closing = TRUE]
    /\ UNCHANGED <<phase, live, watch, probe, pred, target, queue, used, timer,
                   dial, dialTo, misdials>>
    /\ CallerSame
    /\ UNCHANGED <<lifeVars, heldVars>>

\* Whether a dial to `e` ignores a redirect that a session the policy still
\* holds was told, and the policy never acted on.
Misdial(e) ==
    \E s \in {live, pred} \ {None} :
        /\ sess[s].open
        /\ sess[s].goaway \in Endpoints
        /\ ~sess[s].heeded
        /\ sess[s].goaway # e

\* `Reconnect::follow`, which runs before the phase while no replacement
\* serves: the predecessor's peer sent a GOAWAY.
PredGoaway ==
    /\ phase \notin {"live", "done"}
    /\ pred # None
    /\ sess[pred].watched
    /\ sess[pred].goaway # NoGoaway

\* An accepted redirect becomes the target and drops a dial still headed for
\* the leaving peer (`Action::Abandon`); anything else is only read.
FollowPred ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ PredGoaway
    /\ LET uri == sess[pred].goaway IN
       IF uri \in Endpoints
       THEN /\ sess' = [sess EXCEPT ![pred].watched = FALSE, ![pred].heeded = TRUE]
            /\ target' = uri
            /\ IF phase = "backoff"
               THEN UNCHANGED <<phase, timer, dial, probing>>
               ELSE /\ phase' = "start"
                    /\ UNCHANGED timer
                    /\ dial' = IF phase = "dialing" THEN "none" ELSE dial
                    /\ probing' = IF phase = "dialing" THEN FALSE ELSE probing
       ELSE /\ sess' = [sess EXCEPT ![pred].watched = FALSE]
            /\ UNCHANGED <<phase, target, timer, dial, probing>>
    /\ UNCHANGED <<live, watch, probe, pred, queue, used, dialTo, misdials,
                   lc, lcSess, migrating, spred, started, ended>>
    \* Only an established session leaves, so the policy already is.
    /\ UNCHANGED <<established, heldVars>>

\* A failure retries once a session was established, with `Dials` too
\* (`walk_failed`, `closed`).
Retries == established

\* `Phase::Next`: ask for a dial, or with `Dials` for its tokens first
\* (`Phase::Signing`). The deadline starts here, so signing spends it too.
Dial ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "start"
    /\ timer' = [timer EXCEPT !["dial"] = FALSE]
    \* This dial takes the latest tokens: it is the successor any held handover asked for.
    /\ requested' = FALSE
    /\ IF Dials
       THEN /\ phase' = "signing"
            /\ UNCHANGED <<dial, dialTo, misdials>>
       ELSE /\ phase' = "dialing"
            /\ dial' = "dial"
            /\ dialTo' = target
            /\ misdials' = IF Misdial(target) THEN 1 ELSE misdials
    /\ UNCHANGED <<live, watch, probe, pred, target, queue, sess, used, capped, cut>>
    /\ CallerSame
    /\ UNCHANGED lifeVars

\* `Reconnect::signed`: the caller presented tokens, so the dial goes out.
Signed ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "signing"
    /\ ~timer["dial"]
    /\ phase' = "dialing"
    /\ dial' = "dial"
    /\ dialTo' = target
    /\ misdials' = IF Misdial(target) THEN 1 ELSE misdials
    /\ UNCHANGED <<live, watch, probe, pred, target, queue, sess, used, timer>>
    /\ CallerSame
    /\ UNCHANGED <<lifeVars, heldVars>>

\* The caller failed the dial, or dropped it unanswered (`Failure::Unanswered`):
\* the policy ends.
SignRefused ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "signing"
    /\ ~timer["dial"]
    /\ Done
    /\ Emit(<<"Done">>, None)
    /\ UNCHANGED <<watch, probe, target, sess, used, timer, dial, dialTo, misdials>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* The dial went unanswered past its deadline: `fail` with Retry. Nothing is in
\* flight, so there is no `Action::Abandon`. Once a session was established the
\* failed walk backs off, and the `Retrying` it queues changes no status, so it
\* is left out; until then it ends the policy.
SignExpires ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "signing"
    /\ timer["dial"]
    /\ IF Retries
       THEN /\ phase' = "backoff"
            /\ timer' = [timer EXCEPT !["backoff"] = FALSE]
            /\ target' = Start
            /\ UNCHANGED <<live, pred, queue>>
            /\ CallerSame
       ELSE /\ Done
            /\ Emit(<<"Done">>, None)
            /\ UNCHANGED <<timer, target>>
    /\ UNCHANGED <<watch, probe, sess, used, dial, dialTo, misdials>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* The dial outran its deadline: `fail` with Retry, then `Action::Abandon`,
\* which drops the dial and the probe `run` holds. The `Retrying` it queues
\* changes no status, so it is left out.
Abandon ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "dialing"
    /\ timer["dial"]
    /\ dial' = "none"
    /\ probing' = FALSE
    /\ IF Retries
       THEN /\ phase' = "backoff"
            /\ timer' = [timer EXCEPT !["backoff"] = FALSE]
            \* `walk_failed` drops a redirect target, as in Failed.
            /\ target' = Start
            /\ UNCHANGED <<live, pred, queue>>
       \* A walk with fixed tokens fails fast until then: `Action::Abandon`, then the
       \* `Done` it queued.
       ELSE /\ Done
            /\ queue' = <<"Done">>
            /\ UNCHANGED <<timer, target>>
    /\ UNCHANGED <<watch, probe, sess, used, dialTo,
                   misdials, lc, lcSess, migrating, spred, started, ended, established>>
    /\ UNCHANGED heldVars

BackoffEnds ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ ~PredGoaway
    /\ phase = "backoff"
    /\ timer["backoff"]
    /\ phase' = "start"
    /\ UNCHANGED <<live, watch, probe, pred, target, queue, sess, used, timer,
                   dial, dialTo, misdials>>
    /\ CallerSame
    /\ UNCHANGED <<lifeVars, heldVars>>

\* `Reconnect::end` for a GOAWAY naming `uri` off the live session `s`. The
\* GOAWAY establishes the policy however soon it came, as `Reconnect::poll` does
\* on its receipt: the peer accepted the session, which a refusal never does.
\* A session not yet reported established is, first.
EndGoaway(s, uri) ==
    LET first == IF sess[s].served THEN <<>> ELSE <<"Established">> IN
    IF uri = Refused
    THEN \* A refused redirect is terminal.
         /\ Done
         /\ Emit(first \o <<"Done">>, s)
         /\ established' = TRUE
         /\ sess' = [sess EXCEPT ![s].served = TRUE]
         /\ UNCHANGED <<watch, probe, target, timer, capped>>
    ELSE /\ established' = TRUE
         /\ target' = IF uri = "" THEN target ELSE uri
         \* An older predecessor is retired outright, with no `Retired`.
         /\ sess' = [Abort(sess, pred) EXCEPT ![s].heeded = TRUE, ![s].served = TRUE]
         /\ pred' = s
         /\ capped' = TRUE
         /\ live' = None
         \* A healthy session hands over at once; one that drained too soon backs off.
         /\ phase' = IF sess[s].age >= 1 THEN "start" ELSE "backoff"
         /\ timer' = [timer EXCEPT !["handover"] = FALSE, !["backoff"] = FALSE]
         /\ probe' = "none"
         /\ Emit(first \o <<"Migrating">>, s)
         /\ UNCHANGED watch

\* `Reconnect::closed`. Until a session has been established, a close ends the
\* policy as a failed dial does, with `Dials` too: it is how a peer refuses a live session before
\* accepting its credential. `poll` reads the acceptance and the healthy bar
\* before the close, so a session either establishes would already have. After
\* that, every close retries, whatever its error. A predecessor
\* that is not closing gracefully serves again, so the policy migrates back
\* onto it; the `Retrying` that follows changes no status, so it is left out.
EndClosed ==
    /\ UNCHANGED established
    /\ probe' = "none"
    /\ IF Retries
       THEN /\ live' = None
            /\ phase' = "backoff"
            /\ timer' = [timer EXCEPT !["backoff"] = FALSE]
            /\ Emit(IF pred # None /\ ~sess[pred].closing THEN <<"Migrating">> ELSE <<"Offline">>, pred)
            /\ UNCHANGED <<pred, sess, target, watch>>
       ELSE /\ Done
            /\ Emit(<<"Done">>, None)
            /\ UNCHANGED <<sess, target, watch, timer>>

\* `Phase::Live`: a GOAWAY is checked before the close.
Goaway(s) == watch /\ sess[s].goaway # NoGoaway

\* `Restart::Handoff` serves out a restart in place on a session drained
\* before it was healthy, and redials an older one once, as `Restart::Redial`
\* does.
WaitOut(s) ==
    /\ sess[s].goaway = ""
    /\ Restart = "handoff"
    /\ sess[s].age = 0

\* `Action::Established`, from the peer's acceptance, or the healthy bar on a
\* silent version.
Establish ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ EstablishDue
    /\ sess' = [sess EXCEPT ![live].served = TRUE]
    /\ established' = TRUE
    /\ Cap
    /\ Emit(<<"Established">>, live)
    /\ UNCHANGED <<phase, live, watch, probe, pred, target, used, dial,
                   dialTo, misdials, requested, cut>>

LiveEnds ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ phase = "live"
    /\ ~EstablishDue
    /\ \/ /\ Goaway(live)
          /\ WaitOut(live)
          \* Drop the latch and serve until the peer closes. The GOAWAY establishes
          \* the policy here too, so that close retries.
          /\ watch' = FALSE
          /\ UNCHANGED <<phase, live, probe, pred, target>>
          /\ IF sess[live].served
             THEN /\ UNCHANGED <<queue, sess, timer, capped>>
                  /\ CallerSame
             ELSE /\ sess' = [sess EXCEPT ![live].served = TRUE]
                  /\ Cap
                  /\ Emit(<<"Established">>, live)
          /\ established' = TRUE
       \/ /\ Goaway(live)
          /\ ~WaitOut(live)
          /\ EndGoaway(live, sess[live].goaway)
       \/ /\ ~Goaway(live)
          /\ ~sess[live].open
          /\ EndClosed
          /\ UNCHANGED capped
    /\ UNCHANGED <<used, dial, dialTo, misdials, requested, cut>>

\* A live session whose peer answers the credential and has not by the dial's
\* deadline: `poll` checks it after the acceptance, the GOAWAY, and the close,
\* aborts the session, and fails the attempt as `Abandon` does. A silent one is
\* established by uptime instead.
Unanswered == phase = "live" /\ ~sess[live].served /\ ~sess[live].silent
LiveTimesOut ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ Unanswered
    /\ ~EstablishDue
    /\ ~Goaway(live)
    /\ sess[live].open
    /\ timer["dial"]
    /\ sess' = Abort(sess, live)
    /\ live' = None
    /\ probe' = "none"
    /\ IF Retries
       THEN /\ phase' = "backoff"
            /\ timer' = [timer EXCEPT !["backoff"] = FALSE]
            /\ target' = Start
            /\ queue' = <<>>
            /\ UNCHANGED pred
       ELSE /\ Done
            /\ queue' = <<"Done">>
            /\ UNCHANGED <<timer, target>>
    /\ UNCHANGED <<watch, used, dial, dialTo, misdials, lc, lcSess, migrating, spred,
                   started, ended, probing, established>>
    /\ UNCHANGED heldVars

\* `Reconnect::probe`: ask for a probe of the preferred transport, only off an
\* established session.
ProbeAsk ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ Serving
    /\ ~Goaway(live)
    /\ sess[live].open
    /\ probe = "due"
    /\ timer' = [timer EXCEPT !["probe"] = FALSE]
    \* With `Dials`, the probe's tokens first (`Probing::Signing`).
    /\ IF Dials
       THEN /\ probe' = "signing"
            /\ UNCHANGED probing
       ELSE /\ probe' = "dialing"
            /\ probing' = TRUE
    /\ UNCHANGED <<phase, live, watch, pred, target, queue, sess, used, dial,
                   dialTo, misdials, lc, lcSess, migrating, spred, started, ended>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* `Reconnect::probe_signed`: presented, the probe goes out on the deadline it
\* started with; failed, dropped, or unanswered past that deadline
\* (`Probe::poll`), it is skipped and the next one waits.
ProbeSigned ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ phase = "live"
    /\ ~Goaway(live)
    /\ sess[live].open
    /\ probe = "signing"
    /\ \/ /\ ~timer["probe"]
          /\ probe' = "dialing"
          /\ probing' = TRUE
       \/ /\ probe' = "wait"
          /\ UNCHANGED probing
    /\ UNCHANGED <<phase, live, watch, pred, target, queue, sess, used, timer, dial,
                   dialTo, misdials, lc, lcSess, migrating, spred, started, ended>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* The probe outran its deadline: scored as failed, then `Action::Abandon`.
ProbeAbandon ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ phase = "live"
    /\ ~Goaway(live)
    /\ sess[live].open
    /\ probe = "dialing"
    /\ timer["probe"]
    /\ probe' = "wait"
    /\ probing' = FALSE
    /\ dial' = "none"
    /\ UNCHANGED <<phase, live, watch, pred, target, queue, sess, used, timer,
                   dialTo, misdials, lc, lcSess, migrating, spred, started, ended>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* `Reconnect::leave`, then the rest of `hand_over`: the established live session
\* sends its own GOAWAY and drains as the predecessor with no deadline, its
\* redirect still watched, and its successor is dialed at once, or after the
\* backoff when the session is younger than the healthy bar. An older
\* predecessor still open is cut short.
Leave ==
    /\ cut' = IF Open(pred) THEN 1 ELSE cut
    /\ sess' = [Abort(sess, pred) EXCEPT ![live].sent = TRUE, ![live].watched = watch]
    /\ pred' = live
    /\ capped' = FALSE
    /\ live' = None
    /\ probe' = "none"
    /\ phase' = IF sess[live].age >= 1 THEN "start" ELSE "backoff"
    /\ timer' = [timer EXCEPT !["backoff"] = FALSE, !["handover"] = FALSE]
    /\ Emit(Append(queue, "Migrating"), live)

\* `Phase::Live` makes a held handover once its session is established and no
\* predecessor drains, after the GOAWAY and the close.
HandOver ==
    /\ queue = <<>>
    /\ ~PredDue
    /\ phase = "live"
    /\ ~EstablishDue
    /\ ~Goaway(live)
    /\ sess[live].open
    /\ requested /\ sess[live].served /\ pred = None
    /\ requested' = FALSE
    /\ Leave
    /\ UNCHANGED <<watch, target, used, dial, dialTo, misdials, established>>

Policy == Pop \/ Retire \/ IdleClose \/ FollowPred \/ Dial \/ Signed \/ SignRefused
          \/ SignExpires \/ Abandon \/ BackoffEnds \/ Establish \/ LiveEnds \/ LiveTimesOut \/ ProbeAsk
          \/ ProbeSigned \/ ProbeAbandon \/ HandOver

(***************************************************************************)
(* What `run` reports back to the policy.                                   *)
(***************************************************************************)

\* A dial connected: `Reconnect::connected`, and `Reconnect::fallback` when it
\* landed on the fallback transport. Nothing is published until the policy
\* reports the session established.
Connected ==
    /\ dial # "none"
    /\ used < MaxSessions
    /\ LET s == used + 1 IN
       /\ used' = s
       /\ dial' = "none"
       \* Any version: one that answers the credential, or a silent one.
       /\ \E silent \in BOOLEAN : sess' = [sess EXCEPT ![s] = [Fresh(dialTo) EXCEPT !.silent = silent]]
       /\ UNCHANGED <<lc, lcSess, migrating, spred, started, ended>>
       \* `Reconnect::connected`, ignored unless a dial is in flight. An `Offline`
       \* a predecessor that retired mid-dial left queued stands: nothing serves
       \* until the session is established.
       /\ IF phase = "dialing"
          THEN /\ phase' = "live"
               /\ live' = s
               /\ watch' = TRUE
               /\ UNCHANGED queue
               /\ \E fallback \in BOOLEAN :
                    probe' = IF fallback THEN "wait" ELSE "none"
          ELSE UNCHANGED <<phase, live, watch, queue, probe>>
    /\ UNCHANGED <<pred, target, timer, dialTo, probing, misdials>>
    /\ UNCHANGED <<lifeVars, heldVars>>

\* A dial failed. Once a session has been established, every
\* failure retries whatever its error (an unusable address is out of scope);
\* until then, any failure ends the policy.
Failed ==
    /\ dial # "none"
    /\ dial' = "none"
    /\ IF phase # "dialing"
       THEN UNCHANGED <<phase, live, pred, queue, timer, target, callerVars>>
       ELSE IF Retries
            THEN /\ phase' = "backoff"
                 /\ timer' = [timer EXCEPT !["backoff"] = FALSE]
                 \* A redirect target that failed its walk is dropped: the next walk
                 \* dials the configured target (`Reconnect::configured`).
                 /\ target' = Start
                 /\ UNCHANGED <<live, pred, queue, callerVars>>
            ELSE /\ Done
                 /\ Emit(Append(queue, "Done"), None)
                 /\ UNCHANGED <<timer, target>>
    /\ UNCHANGED <<watch, probe, sess, used, dialTo, misdials, established>>
    /\ UNCHANGED heldVars

\* `Reconnect::probed`, and the dial `run` makes of a probe that got through.
ProbeFails ==
    /\ probing
    /\ probing' = FALSE
    /\ probe' = IF phase = "live" /\ probe = "dialing" THEN "wait" ELSE probe
    /\ UNCHANGED <<phase, live, watch, pred, target, queue, sess, used, timer,
                   dial, dialTo, misdials, lc, lcSess, migrating, spred, started, ended>>
    /\ UNCHANGED <<lifeVars, heldVars>>

ProbeGetsThrough ==
    /\ probing
    /\ phase = "live" /\ probe = "dialing"
    \* A watcher that is ready rejects the probe: the peer's GOAWAY wins over a
    \* probe that got through with it, and so does `Err(Closed)`, which the
    \* watcher returns once the session closed. The close and the watcher
    \* ending are not one step, so a closed session may still be promoted.
    /\ \/ /\ (Goaway(live) \/ (watch /\ ~sess[live].open))
          /\ probe' = "wait"
          /\ probing' = FALSE
          /\ UNCHANGED <<phase, live, pred, queue, sess, timer, dial, dialTo,
                         lc, lcSess, migrating, spred, started, ended, established, capped>>
       \* The fallback sends its own GOAWAY and drains as the predecessor while
       \* the handshake over the preferred transport is the dial in flight.
       \/ /\ ~Goaway(live)
          /\ phase' = "dialing"
          /\ timer' = [timer EXCEPT !["dial"] = FALSE, !["handover"] = FALSE]
          \* Its watcher moves with it, unless `WaitOut` dropped it.
          /\ sess' = [Abort(sess, pred) EXCEPT ![live].sent = TRUE, ![live].watched = watch]
          /\ pred' = live
          \* No deadline until the handshake's session is established.
          /\ capped' = FALSE
          /\ live' = None
          /\ probe' = "none"
          /\ dial' = "handshake"
          /\ dialTo' = sess[live].ep
          /\ Emit(Append(queue, "Migrating"), live)
          \* Only an established session is probed, so the policy already is.
    /\ UNCHANGED <<watch, target, used, misdials, established, requested, cut>>

\* `Connection::handover`, which `run` passes to `Reconnect::handover` before its
\* next poll: an established live session with no predecessor draining hands
\* over now; during a dial, while a predecessor drains, or while the policy has
\* yet to act on the peer's GOAWAY, the request is held; anything else (no
\* session nor dial, or the policy done) ignores it.
HandoverCall ==
    /\ Calls
    /\ phase \in {"live", "dialing", "signing"}
    /\ IF phase = "live" /\ sess[live].served /\ pred = None /\ ~Goaway(live)
       THEN /\ Leave
            /\ UNCHANGED requested
       ELSE /\ ~requested
            /\ requested' = TRUE
            /\ UNCHANGED <<phase, live, probe, pred, queue, sess, timer, capped, cut, callerVars>>
    /\ UNCHANGED <<watch, target, used, dial, dialTo, misdials, established>>

Caller == Connected \/ Failed \/ ProbeFails \/ ProbeGetsThrough \/ HandoverCall

(***************************************************************************)
(* The peer and the clock.                                                  *)
(***************************************************************************)

PeerGoaway ==
    \E s \in 1..used, uri \in Uris :
        /\ sess[s].open
        /\ sess[s].goaway = NoGoaway
        /\ sess' = [sess EXCEPT ![s].goaway = uri]

\* The peer closes, or a graceful close we started finishes.
PeerClose ==
    \E s \in 1..used :
        /\ sess[s].open
        /\ sess' = [sess EXCEPT ![s].open = FALSE,
                                ![s].by = IF sess[s].closing THEN "drain" ELSE "peer"]

\* The live session passes the healthy bar, its peer accepts its credential, or
\* its peer's initial announcements land, or the predecessor stops carrying a
\* subscription or fetch. Only the policy reads any of them, and only there.
Ages ==
    \/ /\ Open(live) /\ sess[live].age = 0
       /\ sess' = [sess EXCEPT ![live].age = 1]
    \/ /\ Open(live) /\ ~sess[live].accepted
       /\ sess' = [sess EXCEPT ![live].accepted = TRUE]
    \/ /\ Open(pred) /\ ~sess[pred].idle
       /\ sess' = [sess EXCEPT ![pred].idle = TRUE]
    \/ /\ Open(live) /\ ~sess[live].synced
       /\ sess' = [sess EXCEPT ![live].synced = TRUE]

Tick ==
    \/ /\ (phase \in {"signing", "dialing"} \/ Unanswered) /\ ~timer["dial"]
       /\ timer' = [timer EXCEPT !["dial"] = TRUE]
       /\ UNCHANGED probe
    \/ /\ phase = "backoff" /\ ~timer["backoff"]
       /\ timer' = [timer EXCEPT !["backoff"] = TRUE]
       /\ UNCHANGED probe
    \/ /\ pred # None /\ capped /\ ~timer["handover"]
       /\ timer' = [timer EXCEPT !["handover"] = TRUE]
       /\ UNCHANGED probe
    \/ /\ phase = "live" /\ probe \in {"signing", "dialing"} /\ ~timer["probe"]
       /\ timer' = [timer EXCEPT !["probe"] = TRUE]
       /\ UNCHANGED probe
    \* `Probing::Due` reaches its instant.
    \/ /\ phase = "live" /\ probe = "wait"
       /\ probe' = "due"
       /\ UNCHANGED timer

\* Once the policy is done, what the peer does no longer reaches it.
Peer ==
    /\ phase # "done"
    /\ (PeerGoaway \/ PeerClose \/ Ages)
    /\ UNCHANGED <<phase, live, watch, probe, pred, target, queue, used, timer,
                   dial, dialTo, misdials>>
    /\ CallerSame
    /\ UNCHANGED <<lifeVars, heldVars>>

Clock ==
    /\ Tick
    /\ UNCHANGED <<phase, live, watch, pred, target, queue, sess, used, dial,
                   dialTo, misdials>>
    /\ CallerSame
    /\ UNCHANGED <<lifeVars, heldVars>>

\* A finished run, so it is no deadlock.
Finished ==
    /\ phase = "done" /\ queue = <<>>
    /\ UNCHANGED vars

Next == Policy \/ Caller \/ Peer \/ Clock \/ Finished

Spec == Init /\ [][Next]_vars

\* States that differ only in what nothing reads again count as one: a
\* closed session's details past who closed it, a deadline of a phase the
\* policy left, and where no dial is headed. The live session keeps every
\* field after it closes: `LiveEnds` still reads its GOAWAY and age.
Seen(s) ==
    IF sess[s].open \/ s = live THEN sess[s]
    ELSE [Unused EXCEPT !.by = sess[s].by, !.closing = sess[s].closing,
                        !.served = sess[s].served]
Due(t) ==
    CASE t = "dial" -> timer[t] /\ (phase \in {"signing", "dialing"} \/ Unanswered)
      [] t = "backoff" -> timer[t] /\ phase = "backoff"
      [] t = "probe" -> timer[t] /\ probe \in {"signing", "dialing"}
      [] t = "handover" -> timer[t] /\ pred # None /\ capped
View ==
    <<phase, live, watch, probe, pred, target, queue, [s \in Sessions |-> Seen(s)],
      used, [t \in Timers |-> Due(t)], dial, IF dial = "none" THEN Start ELSE dialTo,
      misdials, callerVars, established, requested, pred # None /\ capped, cut>>

(***************************************************************************)
(* Rules. Each is checked where `run` waits, its queue drained, since that *)
(* is when another task can read what the handle reports.                  *)
(***************************************************************************)

Parked == queue = <<>>

\* The session a handle hands out is never one the policy closed or is
\* closing: a caller would open subscriptions on a dead session.
NoStaleSession ==
    Parked /\ lc = "live" =>
        /\ sess[lcSess].by \notin {"abort", "drain"}
        /\ ~sess[lcSess].closing

\* What the handle reports is where the policy is: Connected on its live
\* session, Migrating on its draining predecessor, Closed once it is done,
\* and `Connection::close` and `drain` (both take the sessions through `stop`) end the
\* policy's predecessor.
StatusTruthful ==
    Parked =>
        /\ lc = "live" /\ ~migrating => live = lcSess
        /\ lc = "live" /\ migrating => pred = lcSess /\ ~Serving
        /\ Serving => lc = "live" /\ lcSess = live /\ ~migrating
        /\ (lc = "closed") = (phase = "done")
        /\ lc # "closed" => spred = pred

\* A session reads as connected only once established: the peer accepted its
\* credential or drained it with a GOAWAY, or on a silent version it stayed up
\* past the healthy bar. A refusal never does, nor does uptime alone on a
\* version that answers.
ConnectedMeansEstablished ==
    /\ Parked /\ lc = "live" => sess[lcSess].served
    /\ \A s \in 1..used :
        sess[s].served => sess[s].accepted \/ Healthy(s) \/ sess[s].goaway # NoGoaway

\* `Action::Offline`: nothing serves anymore. A predecessor closing gracefully
\* already carries nothing and takes no new work.
OfflineMeansNothingServes ==
    Parked /\ lc = "offline" => ~Open(pred) \/ sess[pred].closing

\* Every session the policy let go of is closed: one left open holds a
\* transport and the peer's state with nothing able to reach it.
NoOrphan ==
    phase # "done" =>
        \A s \in 1..used : sess[s].open => s \in {live, pred}

\* `Presence`: started - ended is 1 while connected and 0 otherwise.
PresenceBalanced ==
    Parked => started - ended = IF lc = "live" THEN 1 ELSE 0

\* The policy fails fast: no failed dial or closed session backs off before a
\* session has been established, so a setup mistake or a refusal ends the
\* policy instead of looping. A GOAWAY establishes it: no refusal sends one.
\* Only a session reported established establishes the policy. `Dials` fails
\* fast too.
FirstWalkFailsFast ==
    /\ phase = "backoff" => established
    /\ established => \E s \in 1..used : sess[s].served

\* A handover the caller asks for never cuts short a predecessor still open:
\* it waits for the one draining, so one successor is dialed at a time.
NoCutPredecessor == cut = 0

\* A dial never goes elsewhere than where a session the policy still holds
\* was redirected and the policy never acted on it: the peer is leaving, and
\* the replacement lands back on the node that is going away.
RedirectFollowed == misdials = 0

=============================================================================
