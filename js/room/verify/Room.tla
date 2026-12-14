---- MODULE Room ----
\* You and another participant, Bob, in a room, as you see it.
\*
\* Your side is js/room/src/local.ts: `enabled` joins by announcing `{you}/camera.hang`, and the
\* screen broadcast `{you}/screen.hang` is announced while joined and a share is live. Your view of Bob is js/room/src/room.ts: each announcement under
\* the room adds or removes one of Bob's broadcasts, and Bob is on your screen while one is.
\* Announcements reach you one at a time. When your connection drops, the entries it fed retract
\* at once (reload.ts), and the reconnect announces them again.
EXTENDS FiniteSets

\* Bob's broadcasts that the model plays: his camera, and his screen when it holds "screen".
CONSTANT Kinds

Paths == Kinds \X {"", ".hang"}
Aliases(paths, kind) == {p \in paths : p[1] = kind}

VARIABLES joined, sharing, conn, bob, seen, watching

vars == <<joined, sharing, conn, bob, seen, watching>>

Init ==
    /\ joined = FALSE
    /\ sharing = FALSE
    /\ conn = "up"
    /\ bob = {}
    /\ seen = {}
    /\ watching = {}

\* What you publish into the room.
Yours == (IF joined THEN {"camera"} ELSE {}) \cup (IF joined /\ sharing THEN {"screen"} ELSE {})

\* You.
Join == ~joined /\ joined' = TRUE /\ UNCHANGED <<sharing, conn, bob, seen, watching>>
Leave == joined /\ joined' = FALSE /\ UNCHANGED <<sharing, conn, bob, seen, watching>>
Share == ~sharing /\ sharing' = TRUE /\ UNCHANGED <<joined, conn, bob, seen, watching>>
StopSharing == sharing /\ sharing' = FALSE /\ UNCHANGED <<joined, conn, bob, seen, watching>>

\* Your connection.
Drop == conn = "up" /\ conn' = "down" /\ seen' = {} /\ watching' = {} /\ UNCHANGED <<joined, sharing, bob>>
Reconnect == conn = "down" /\ conn' = "up" /\ UNCHANGED <<joined, sharing, bob, seen, watching>>

\* Bob.
BobStarts(k) == k \notin bob /\ bob' = bob \cup {k} /\ UNCHANGED <<joined, sharing, conn, seen, watching>>
BobEnds(k) == k \in bob /\ bob' = bob \ {k} /\ UNCHANGED <<joined, sharing, conn, seen, watching>>

\* One of Bob's announcements reaches you.
SeeStart(k) ==
    /\ conn = "up" /\ k \in bob /\ k \notin seen
    /\ seen' = seen \cup {k}
    /\ watching' = IF Aliases(seen, k[1]) = {} THEN watching \cup {k} ELSE watching
    /\ UNCHANGED <<joined, sharing, conn, bob>>
SeeEnd(k) ==
    /\ k \in seen /\ k \notin bob
    /\ seen' = seen \ {k}
    /\ watching' = IF k \in watching THEN (watching \ {k}) \cup Aliases(seen', k[1]) ELSE watching
    /\ UNCHANGED <<joined, sharing, conn, bob>>

Next ==
    \/ Join \/ Leave \/ Share \/ StopSharing
    \/ Drop \/ Reconnect
    \/ \E k \in Paths : BobStarts(k) \/ BobEnds(k) \/ SeeStart(k) \/ SeeEnd(k)

Spec == Init /\ [][Next]_vars

\* Rules.

\* Each announced kind has one player attached to a path still announced.
WatchingLiveAliases ==
    /\ watching \subseteq seen
    /\ \A kind \in Kinds :
        Cardinality(Aliases(watching, kind)) = (IF Aliases(seen, kind) = {} THEN 0 ELSE 1)

\* Someone who has not joined the room, or has left it, publishes nothing to it.
LeavingStopsPublishing == ~joined => Yours = {}

====
