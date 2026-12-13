---------------------------- MODULE StaleRecover ----------------------------
(***************************************************************************)
(* One group a relay reader reads from a copy whose upstream subscription  *)
(* resets the group's stream, or drops the group, as too old (`OLD`), as   *)
(* Recover (rs/moq-net/src/model/resume/recover.rs) and the               *)
(* lite-07 subscriber that records the verdict                             *)
(* (rs/moq-net/src/lite/subscriber.rs) run it.                             *)
(*                                                                         *)
(* The copy's subscription asks the upstream publisher for the group under *)
(* a budget, how long a superseded group stays worth sending, which the    *)
(* relay's demand may retune at any time: the publisher may still judge    *)
(* under any budget asked so far, since an update may be in flight. Once a *)
(* newer group supersedes it, the group ages, and the publisher may reset  *)
(* the copy's stream once it is older than a budget asked. The subscriber  *)
(* records the verdict under a budget (`Recorded`). A reader with its own  *)
(* budget joins before or after the reset; a bounded reader, such as a     *)
(* lite-07 fetch, reads no group past this one, so it never goes stale.    *)
(* Once the copy's group fails, the relay either lets the verdict end the  *)
(* read or asks the route for the group under the reader's own terms      *)
(* (`Rule`). The reader's own budget may also end the read at any time.    *)
(*                                                                         *)
(* Scope: one group, one route, and a publisher that holds                 *)
(* the group for every request. Ages are whole ticks.                      *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS
    Budgets,        \* the budgets the copy's subscription may ask
    ReaderBudgets,  \* the reader's own budget; Inf for a bounded reader
    MaxAge,         \* ticks the group ages once superseded
    MaxRetunes,     \* how often the relay's demand retunes the copy's budget
    Rule,           \* the relay on a failed copy: "stand", "ask", or "wider" (the code)
    Recorded        \* the budget a verdict is recorded under: "narrowest" (the code) or "current"

\* Past every age, so a bounded reader's group never goes stale.
Inf == MaxAge + 1

Min(S) == CHOOSE x \in S : \A y \in S : x <= y

VARIABLES
    asked,     \* every budget the copy's subscription asked so far
    cur,       \* the budget it asks now
    retunes,   \* retunes so far
    superseded, \* a newer group started upstream
    age,       \* ticks since then
    copy,      \* the copy's group: "arriving", "whole", or "stale"
    judged,    \* the budget the publisher judged a stale copy under
    recorded,  \* the budget the subscriber recorded the verdict under
    rb,        \* the reader's budget
    retry,      \* compare a per-group cap with a per-position cap
    rd         \* the reader: "idle", "reading", "asked", "done", or "old"

vars == <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry, rd>>

\* Whether a request under budget `b` would be answered too old now.
StaleUnder(b) == superseded /\ age > b

TypeOK ==
    /\ asked \subseteq Budgets /\ cur \in asked
    /\ retunes \in 0 .. MaxRetunes
    /\ superseded \in BOOLEAN /\ age \in 0 .. MaxAge
    /\ copy \in {"arriving", "whole", "stale", "reset"}
    /\ rb \in ReaderBudgets
    /\ rd \in {"idle", "reading", "asked", "done", "old", "failed"}

Init ==
    /\ cur \in Budgets /\ asked = {cur}
    /\ retunes = 0
    /\ superseded = FALSE /\ age = 0
    /\ copy = "arriving"
    /\ judged = 0 /\ recorded = 0
    /\ rb \in ReaderBudgets
    /\ rd = "idle"
    /\ retry \in [policy : {"group", "position"}, offset : {0}, requests : {0}]

(***************************************************************************)
(* The relay's demand and the upstream publisher.                          *)
(***************************************************************************)

\* `SubStream::edit`: the copy's subscription asks another budget.
Retune(b) ==
    /\ retunes < MaxRetunes /\ b # cur
    /\ cur' = b /\ asked' = asked \cup {b} /\ retunes' = retunes + 1
    /\ UNCHANGED <<superseded, age, copy, judged, recorded, rb, retry, rd>>

Supersede ==
    /\ ~superseded /\ superseded' = TRUE
    /\ UNCHANGED <<asked, cur, retunes, age, copy, judged, recorded, rb, retry, rd>>

Tick ==
    /\ superseded /\ age < MaxAge /\ age' = age + 1
    /\ UNCHANGED <<asked, cur, retunes, superseded, copy, judged, recorded, rb, retry, rd>>

\* The copy's stream delivers the group whole.
Deliver ==
    /\ copy = "arriving" /\ copy' = "whole"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, judged, recorded, rb, retry, rd>>

\* The publisher resets the copy's stream as too old under a budget it may
\* still apply; `GroupRecv` aborts the group with the verdict, recorded under
\* the narrowest budget asked (`narrowest`, `Producer::judge_under`).
Reset(b) ==
    /\ copy = "arriving" /\ b \in asked /\ StaleUnder(b)
    /\ copy' = "stale" /\ judged' = b
    /\ recorded' = IF Recorded = "narrowest" THEN Min(asked) ELSE cur
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, rb, retry, rd>>

(***************************************************************************)
(* The reader.                                                             *)
(***************************************************************************)

Join ==
    /\ rd = "idle" /\ rd' = "reading"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry>>

\* The copy delivers the group to the reader.
Read ==
    /\ rd = "reading" /\ copy = "whole" /\ rd' = "done"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry>>

\* The reader's own budget gives the group up, as its expiry does.
Expire ==
    /\ rd \in {"reading", "asked"} /\ StaleUnder(rb) /\ rd' = "old"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry>>

\* `Recover::undelivered` on the copy's failed stream, and `Recover::poll_serving`
\* on the copy's recorded drop: the verdict stands, or the route is asked for
\* the group (`Recover::poll_fetch`).
Recover ==
    /\ rd = "reading" /\ copy = "stale"
    /\ LET ask == CASE Rule = "stand" -> FALSE
                    [] Rule = "ask" -> TRUE
                    [] Rule = "wider" -> rb > recorded
       IN rd' = IF ask THEN "asked" ELSE "old"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry>>

\* A subscription lost its delivery without an age verdict.
Preempt ==
    /\ copy = "arriving" /\ copy' = "reset"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, judged, recorded, rb, retry, rd>>

Request ==
    /\ rd = "reading" /\ copy = "reset"
    /\ rd' = "asked" /\ retry' = [retry EXCEPT !.requests = 1]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb>>

\* A recovery loses credit after delivering zero or more new complete frames.
\* Model up to two frames of progress before the group end. A replayed prefix
\* never advances the reader. Compare the two proposed bounds on this route.
LoseCredit ==
    /\ rd = "asked" /\ copy = "reset"
    /\ \E next \in retry.offset .. 2 :
        LET again == IF retry.policy = "group" THEN retry.requests < 2
                     ELSE next > retry.offset
        IN /\ rd' = IF again THEN "asked" ELSE "failed"
           /\ retry' = [retry EXCEPT !.offset = next, !.requests = @ + (IF again THEN 1 ELSE 0)]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb>>

\* The publisher answers the reader's own request, which asks under its budget.
Answer ==
    /\ rd = "asked"
    /\ rd' = IF StaleUnder(rb) THEN "old" ELSE "done"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, judged, recorded, rb, retry>>

Settled ==
    /\ rd \in {"done", "old", "failed"}
    /\ UNCHANGED vars

Next ==
    \/ \E b \in Budgets : Retune(b) \/ Reset(b)
    \/ Supersede \/ Tick \/ Deliver
    \/ Join \/ Read \/ Expire \/ Recover \/ Answer
    \/ Preempt \/ Request \/ LoseCredit
    \/ Settled

Spec == Init /\ [][Next]_vars

(***************************************************************************)
(* Rules.                                                                  *)
(***************************************************************************)

\* Caching never breaks stream correctness: the relay ends a read too old only when
\* the reader's own request would be answered too old now.
AnswersAsUpstream == rd = "old" => StaleUnder(rb)

\* A reader no wider than every budget the copy asked takes the verdict
\* without a request of its own, so a live-edge reader costs the route nothing.
AsksOnlyWhenWider == rd = "asked" /\ copy = "stale" => rb > Min(asked)

\* A request either consumes one of two attempts or advances the reader.
BoundedRequests ==
    retry.requests <= (IF retry.policy = "group" THEN 2 ELSE retry.offset + 1)

=============================================================================
