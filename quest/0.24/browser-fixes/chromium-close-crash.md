# [M] A Chromium patch stops a WebTransport close from crashing the tab

## Goal

A Chromium patch for [issue 589817008](https://issues.chromium.org/issues/589817008)
and [#13663](https://github.com/moq-dev/moq/issues/13663), ready for the
maintainer to submit: closing a WebTransport session while streams are still
active closes the session cleanly instead of killing the renderer. That covers
both an incoming `CLOSE_WEBTRANSPORT_SESSION` capsule arriving while the page
has a bidirectional stream with a read pending and a unidirectional stream with
a write in flight (issue 589817008), and a local `WebTransportSendStream`
`abort()` with unacknowledged bytes followed in the same task by
`WebTransport.close()` (`#13663`).

## Plan

Verify both reproductions on the unpatched and patched Chromium builds:

1. **Incoming close capsule (issue 589817008):** the reproduction, a 100-line
   aioquic server and a 30-line page with no MoQ, is attached to the Chromium
   issue. `kuic` works around this crash by quiescing every stream before it
   sends the capsule, which costs a round trip (or a grace period) on every
   close; [Send a WebTransport close's capsule without waiting](/quest/parked/chromium-close-quiesce.md)
   deletes that machinery once a fix reaches Chrome stable.
2. **Local stream reset then session close (`#13663`):** in Chromium
   161.0.8219.4 (headless shell) and 156.0.8078.4, calling `abort()` (or
   `close()` then `abort()`) on a unidirectional `WebTransportSendStream` that
   still holds unacknowledged bytes, followed by `WebTransport.close()` in the
   same task, crashes the renderer (`"Target crashed"`), reproduced against a
   localhost aioquic server with no `js/net` code (`close()` alone or waiting
   500 ms before `wt.close()` avoids it):

   ```js
   const w = (await wt.createUnidirectionalStream()).getWriter();
   w.closed.catch(() => {});
   w.write(new Uint8Array(200_000)).catch(() => {});
   await new Promise((r) => setTimeout(r, 1));
   w.abort(new Error("x")).catch(() => {});
   wt.close(); // renderer crashes
   ```

Verify whether one Chromium patch fixes both crashes; if they turn out to have
distinct root causes in Blink/network teardown, split `#13663` into a separate
quest in this epic.

In `js/net`, `abort()` in `js/net/src/lite/connection.ts` already closes the
transport (`this.#quic.close()`) without resetting group streams itself
(`this.#publisher.close()` only drops the origin borrow and closes the answer
and datagram writer), so no `js/net` workaround is needed unless the crash is
reproduced in a full session (for example, `Writer.reset()` immediately before
`quic.close()`).

Check issue 589817008's status before starting: if Chromium already landed a
fix, verify whether `#13663` still reproduces on that build before deleting
this quest.

Decided 2026-11-25 (maintainer, /quest-plan): ✅ write the fix ourselves; the
epic's Plan says what this delivers and how it reaches upstream.

## Closes

- [#13663](https://github.com/moq-dev/moq/issues/13663)
