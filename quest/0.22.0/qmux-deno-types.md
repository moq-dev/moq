# [S] Accept a Deno WebSocket in the typed QMux server example

## Goal

The [docs audit](https://github.com/moq-dev/moq/pull/11818) verified that `Session.accept(socket, { protocol })` works after `Deno.upgradeWebSocket`, but `deno check` rejects the same call. A strict TypeScript user can adopt a real upgraded socket without a cast and without losing the selected subprotocol.

## Plan

Decided 2026-12-14 (afk, /quest-afk): Show the working JavaScript upgrade in the docs while the TypeScript mismatch is open. A cast would hide the incompatibility from readers.

- Type-check the server example against the actual Deno declarations and the published entrypoint. `WebSocketLike.onopen` accepts `unknown` where Deno supplies an `Event`. The DOM socket also rejects `SharedArrayBuffer` inputs that the current `send` type permits. Cover the browser and existing injected socket implementations without breaking the public structural types.
- Check the source import too. Deno's native `WebSocketStream.closed` uses `code` where the adapter expects `closeCode`. Normalize the native close information in the adapter and verify propagation in both directions.
- Check a local upgrade with the selected protocol passed explicitly, since Deno can leave the accepted socket's protocol empty. Restore the typed README and TSDoc examples once they check.
