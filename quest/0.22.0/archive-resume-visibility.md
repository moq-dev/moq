# [M] Prevent forced archive finish from sealing before unlisted media

## Goal

Protect a finishing restart on a store whose LIST has not caught up to media PUTs. A recorder must never declare a position that excludes committed groups. Preserve the existing layout and fast path for stores with read-after-write listing consistency where possible.

## Plan

Decided 2026-12-14 (afk, /quest-afk): Track the counterexample found in [archive crash verification](https://github.com/moq-dev/moq/pull/11823) separately. A missing key has no known name to GET, and a second LIST can be equally stale.

Reproduced with the archive mock. Write video/.info, freeze LIST with snapshot(), write an object with group 3 ending at 4, then run a fresh Producer with its finisher already signalled. After catch_up(), .end is present but video/end says group 0. The producer model exercises this as a negative control. Check the host's consistency contract and decide how to establish a durable media boundary before relaxing the documented restart requirement. Cover a previously unseen track and a hidden continuation as well.
