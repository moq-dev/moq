# Relay fills

`just test js-peers` puts a JavaScript relay (`relay.ts`) between a Rust publisher and a
Rust subscriber, over real WebSocket/QMux sessions on lite-07. The
relay's copy fetches upstream the groups a Rust reader behind it misses:

- below where its feed started, by the reader's own budget;
- inside what it received, once its manual clock ages those groups out of its cache;
- past what its copy of a live group still holds, as a flight from the reader's frame over a
  lite-07 one-shot SUBSCRIBE, which the Rust origin's archive serves until the reader hands over
  to the relay's live copy. This one runs the relay on host time, since its 48 MiB waits out
  WebSocket backpressure.

The relay uses Bun and the source checkout. Every listener binds an OS-assigned port. The
interop workflow runs it; normal Rust CI skips it.
