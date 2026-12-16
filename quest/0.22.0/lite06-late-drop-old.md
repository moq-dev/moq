# [S] Scope lite-05/06 SUBSCRIBE_DROP to the sending subscription

## Goal

In Rust and JS, a late drop must never interrupt a group streaming on an independent recovery (Race 2). On a subscription with a finite Max Age, a late drop after a recovery answered NotFound must let a later fetch ask upstream again (Race 1).

## Plan

A lite-05/06 drop carries no reason or budget. End only the sending subscription's open writers with Old. Preserve arriving recoveries regardless of budget.

- With a finite Max Age, record a stale hole under the narrowest finite budget ever requested on that subscription. Keep the exclusive end only if it never changed. Wider readers and fetches can recover while matching live readers settle without a round trip. Keep serving recoveries after END and FIN while readers remain.
- Without a finite Max Age, retain the budgetless Old verdict outside groups still owed by a fill, as in [the pending-fill fix](https://github.com/moq-dev/moq/pull/10770). A later miss may therefore still read Old. This preserves ordered eviction gaps and avoids a recovery per timestamp gap on timed tracks.

Exercise both response orders and a drop between frames. Check ordered gaps, request counts, widened readers, and the lite-06 bufferbloat drill.

## Related

- [js-received-copy-reader-parity](/quest/0.22.0/js-received-copy-reader-parity.md) - other received-copy reader behavior the two languages should share
