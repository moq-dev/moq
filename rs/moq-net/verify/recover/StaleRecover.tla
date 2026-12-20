---------------------------- MODULE StaleRecover ----------------------------
(***************************************************************************)
(* A reader recovers one group across two relay copies. The original        *)
(* single-route reset, request, and credit-loss actions remain in the       *)
(* model. The second route adds the delivery provenance that Recover uses   *)
(* when it adopts a replacement.                                            *)
(*                                                                           *)
(* Resets record the narrowest budget asked by a copy. OLD drops carry the  *)
(* Max Age that produced them. A fill is requested under the reader budget, *)
(* but its provenance is kept separately from live subscription delivery.    *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS
    Budgets,
    ReaderBudgets,
    MaxAge,
    MaxRetunes,
    Rule,
    Recorded,
    Provenance

Routes == {0, 1}
Inf == MaxAge + 1
Min(S) == CHOOSE x \in S : \A y \in S : x <= y

VARIABLES
    asked, cur, retunes, superseded, age, copy, recorded, staleMax,
    reason, delivered, fillBudget, serving, cause, judged, rb, retry, requests, rd

vars == <<asked, cur, retunes, superseded, age, copy, recorded, staleMax,
           reason, delivered, fillBudget, serving, cause, judged, rb, retry,
           requests, rd>>

StaleUnder(r, b) == superseded[r] /\ age[r] > b

TypeOK ==
    /\ asked \in [Routes -> SUBSET Budgets]
    /\ cur \in [Routes -> Budgets]
    /\ \A r \in Routes : cur[r] \in asked[r]
    /\ retunes \in [Routes -> 0..MaxRetunes]
    /\ superseded \in [Routes -> BOOLEAN]
    /\ age \in [Routes -> 0..MaxAge]
    /\ copy \in [Routes -> {"empty", "arriving", "whole", "stale", "reset"}]
    /\ recorded \in [Routes -> Budgets]
    /\ staleMax \in [Routes -> Budgets]
    /\ reason \in [Routes -> {"none", "cancel", "old", "adopted", "reset", "drop"}]
    /\ delivered \in [Routes -> {"none", "live", "fill"}]
    /\ fillBudget \in [Routes -> ReaderBudgets]
    /\ serving \in Routes
    /\ cause \in {"none", "cancel", "old"}
    /\ judged \in BOOLEAN
    /\ rb \in ReaderBudgets
    /\ retry \in [offset : 0..2, requests : 0..2]
    /\ requests \in 0..2
    /\ rd \in {"idle", "reading", "asked", "done", "old", "failed"}

Init ==
    /\ cur \in [Routes -> Budgets]
    /\ asked = [r \in Routes |-> {cur[r]}]
    /\ retunes = [r \in Routes |-> 0]
    /\ superseded = [r \in Routes |-> FALSE]
    /\ age = [r \in Routes |-> 0]
    /\ copy = [r \in Routes |-> IF r = 0 THEN "arriving" ELSE "empty"]
    /\ recorded = [r \in Routes |-> 0]
    /\ staleMax = [r \in Routes |-> 0]
    /\ reason = [r \in Routes |-> "none"]
    /\ delivered = [r \in Routes |-> "none"]
    /\ fillBudget = [r \in Routes |-> 0]
    /\ serving = 0
    /\ cause = "none"
    /\ judged = FALSE
    /\ rb \in ReaderBudgets
    /\ retry = [offset |-> 0, requests |-> 0]
    /\ requests = 0
    /\ rd = "idle"

Retune(r, b) ==
    /\ r \in Routes /\ b \in Budgets
    /\ retunes[r] < MaxRetunes /\ b # cur[r]
    /\ cur' = [cur EXCEPT ![r] = b]
    /\ asked' = [asked EXCEPT ![r] = @ \cup {b}]
    /\ retunes' = [retunes EXCEPT ![r] = @ + 1]
    /\ UNCHANGED <<superseded, age, copy, recorded, staleMax, reason,
                   delivered, fillBudget, serving, cause, judged, rb, retry,
                   requests, rd>>

Supersede(r) ==
    /\ r \in Routes /\ ~superseded[r]
    /\ superseded' = [superseded EXCEPT ![r] = TRUE]
    /\ UNCHANGED <<asked, cur, retunes, age, copy, recorded, staleMax,
                   reason, delivered, fillBudget, serving, cause, judged, rb,
                   retry, requests, rd>>

Tick(r) ==
    /\ r \in Routes /\ superseded[r] /\ age[r] < MaxAge
    /\ age' = [age EXCEPT ![r] = @ + 1]
    /\ UNCHANGED <<asked, cur, retunes, superseded, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause,
                   judged, rb, retry, requests, rd>>

Deliver(r, kind) ==
    /\ r \in Routes /\ kind \in {"live", "fill"}
    /\ (r = 0 => kind = "live")
    /\ (r = 1 => serving = 1)
    /\ (kind = "fill" => r = 1 /\ rd = "reading")
    /\ (kind = "fill" => requests = 0)
    /\ copy[r] \in {"empty", "arriving"}
    /\ copy' = [copy EXCEPT ![r] = "whole"]
    /\ delivered' = [delivered EXCEPT ![r] = kind]
    /\ fillBudget' = [fillBudget EXCEPT ![r] = IF kind = "fill" THEN rb ELSE @]
    /\ asked' = [asked EXCEPT ![r] = @ \cup {IF kind = "fill" THEN rb ELSE cur[r]}]
    /\ requests' = requests + IF kind = "fill" THEN 1 ELSE 0
    /\ UNCHANGED <<cur, retunes, superseded, age, recorded, staleMax,
                   reason, serving, cause, judged, rb, retry, rd>>

Join ==
    /\ rd = "idle" /\ rd' = "reading"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry, requests>>

Read ==
    /\ rd = "reading" /\ copy[serving] = "whole" /\ rd' = "done"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry, requests>>

FailFirst(c) ==
    /\ rd = "reading" /\ serving = 0 /\ copy[0] = "whole"
    /\ c = "cancel"
    /\ copy' = [copy EXCEPT ![0] = "stale"]
    /\ reason' = [reason EXCEPT ![0] = c]
    /\ cause' = c
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, recorded,
                   staleMax, delivered, fillBudget, serving, judged, rb, retry,
                   requests, rd>>

Preempt ==
    /\ rd = "reading" /\ serving = 0 /\ copy[0] = "arriving"
    /\ copy' = [copy EXCEPT ![0] = "reset"]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry, requests, rd>>

Switch ==
    /\ rd = "reading" /\ serving = 0 /\ copy[0] \in {"stale", "reset"}
    /\ copy[1] \in {"empty", "arriving", "whole"}
    /\ serving' = 1
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, cause, judged, rb,
                   retry, requests, rd>>

Adopt ==
    /\ rd = "reading" /\ serving = 1 /\ copy[0] \in {"stale", "reset"}
    /\ copy[1] = "whole"
    /\ judged' = IF Provenance THEN (delivered[1] = "fill") ELSE (cause = "old")
    /\ reason' = [reason EXCEPT ![0] = "adopted"]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, delivered, fillBudget, serving, cause, rb, retry,
                   requests, rd>>

Old(r, kind, b) ==
    /\ r = serving /\ rd = "reading" /\ copy[r] = "whole"
    /\ (r = 0 \/ reason[0] = "adopted")
    /\ kind \in {"reset", "drop"} /\ b \in asked[r] /\ StaleUnder(r, b)
    /\ copy' = [copy EXCEPT ![r] = "stale"]
    /\ reason' = [reason EXCEPT ![r] = kind]
    /\ recorded' = [recorded EXCEPT ![r] = IF Recorded = "narrowest" THEN Min(asked[r]) ELSE cur[r]]
    /\ staleMax' = [staleMax EXCEPT ![r] = IF kind = "drop" THEN b ELSE 0]
    /\ cause' = IF r = 0 THEN "old" ELSE cause
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, delivered, fillBudget,
                   serving, judged, rb, retry, requests, rd>>

Recover ==
    /\ rd = "reading" /\ copy[serving] = "stale"
    /\ (serving = 1 \/ reason[serving] # "cancel")
    /\ LET budget == IF reason[serving] = "drop" THEN staleMax[serving] ELSE recorded[serving]
           ask == CASE Rule = "stand" -> FALSE
                       [] Rule = "ask" -> TRUE
                       [] Rule = "wider" -> ~judged /\ rb > budget
       IN /\ rd' = IF ask THEN "asked" ELSE "old"
          /\ requests' = requests + IF ask THEN 1 ELSE 0
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry>>

Request ==
    /\ rd = "reading" /\ copy[serving] = "reset"
    /\ rd' = "asked" /\ retry' = [retry EXCEPT !.requests = 1]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, requests>>

LoseCredit ==
    /\ rd = "asked" /\ copy[serving] = "reset"
    /\ \E next \in retry.offset .. 2 :
        LET again == retry.requests < 2
        IN /\ rd' = IF again THEN "asked" ELSE "failed"
           /\ retry' = [retry EXCEPT !.offset = next, !.requests = @ + (IF again THEN 1 ELSE 0)]
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, requests>>

Answer ==
    /\ rd = "asked" /\ rd' = IF StaleUnder(serving, rb) THEN "old" ELSE "done"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry, requests>>

Expire ==
    /\ rd \in {"reading", "asked"} /\ StaleUnder(serving, rb) /\ rd' = "old"
    /\ UNCHANGED <<asked, cur, retunes, superseded, age, copy, recorded,
                   staleMax, reason, delivered, fillBudget, serving, cause, judged,
                   rb, retry, requests>>

Settled ==
    /\ rd \in {"done", "old", "failed"}
    /\ UNCHANGED vars

Next ==
    \/ \E r \in Routes, b \in Budgets : Retune(r, b) \/ Old(r, "reset", b) \/ Old(r, "drop", b)
    \/ \E r \in Routes : Supersede(r) \/ Tick(r)
    \/ \E r \in Routes, kind \in {"live", "fill"} : Deliver(r, kind)
    \/ Join \/ Read \/ FailFirst("cancel") \/ Switch \/ Adopt
    \/ Recover \/ Preempt \/ Request \/ LoseCredit \/ Answer \/ Expire \/ Settled

Spec == Init /\ [][Next]_vars

AnswersAsUpstream == rd = "old" => StaleUnder(serving, rb) \/ (judged /\ delivered[serving] = "fill")

AsksOnlyWhenWider ==
    rd = "asked" /\ copy[serving] = "stale" => requests <= 1 /\ rb > IF reason[serving] = "drop" THEN staleMax[serving]
                                                     ELSE recorded[serving]

BoundedRequests == /\ retry.requests <= 2 /\ requests <= 1

=============================================================================
