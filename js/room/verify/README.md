# Room flow

`Room.tla` is a TLA+ model of you and Bob in a room.
Your side is `src/local.ts`: joining announces your camera broadcast, and a live
screen share announces your screen broadcast while joined. Your view of Bob is `src/room.ts`: each of his
announcements adds or removes one of his broadcasts, and your connection dropping removes him
until the reconnect announces him again.

| Rule | Holds when |
| --- | --- |
| `LeavingStopsPublishing` | Someone who has not joined the room, or has left it, publishes nothing to it. |
| `WatchingLiveAliases` | Each kind with an announced path has one player watching a live alias. |

Every participant also leaves your screen while your connection is down and
comes back once it reconnects.

## Coverage

| Code | Model |
| --- | --- |
| `js/room/src/local.ts` `Local.enabled`, `Local.#screenLive`, `Local.#screenPublished` | `Join`, `Leave`, `Share`, `StopSharing` and the derived `Yours` |
| `js/room/src/room.ts` `Room.#run`, `Room.#reconcile` | `SeeStart`, `SeeEnd` |

## Run

```sh
quest gate just js tla room/verify/Room.tla
```

`Room.cfg` plays Bob's camera and screen, each with and without the `.hang` suffix.

## Left out

Chat, typing, and user metadata, more than one remote participant, a participant restarting under
the same identity, identity and prefix changes, and anything an app does on top of `Local`.
