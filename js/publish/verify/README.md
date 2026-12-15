# Publish flow

`Publish.tla` is a TLA+ model of going live with `<moq-publish source="camera">`.
It follows the camera and microphone capture (asking,
capturing, denied, a lost device reopening within its retry budget, failed), the encoders
settling, the `source`-mode announce gate in `src/announce.ts`, and the relay connection, along
with what the status badge says and whether viewers can find the broadcast.

| Rule | Holds when | Today |
| --- | --- | --- |
| `LiveMeansWatchable` | The badge says LIVE only while viewers can find the broadcast. | Breaks: the badge reads the connection and the captured sources, not the announce gate, so it says LIVE while the gate waits for the encoders to settle. Accepted 2026-11-10 (maintainer): the window is usually milliseconds, so `Publish.cfg` leaves it out. |
| `StopStopsPublishing` | A publisher who stopped the camera publishes nothing. | Holds. |
| `FailedOnlyAfterLive` | A missing camera clears the selection unless the broadcast already went live. | Holds. |
| `DenialIsShown` | A publisher who refused the camera is told so. | Holds. |

A camera lost after going live keeps the broadcast announced (by
design, so a capture gap only edits the catalog) while the badge says NO SOURCE, then CAMERA
FAILED once the reopen budget runs out.

## Coverage

| Code | Model |
| --- | --- |
| `js/publish/src/source/camera.ts` `Camera.#run`, `Camera.#retry`, `Camera.retry` `js/publish/src/source/retry.ts` `Retry.LIMIT`, `Retry.failed`, `Retry.spent`, `Retry.refund` | `Choose`, `Grant`, `Deny`, `Lost`, `Reopened`, `Spent`, `Retry`, `Stop` |
| `js/publish/src/video/encoder.ts` `Encoder.settled` `js/publish/src/audio/encoder.ts` `Encoder.settled` | `Settle` |
| `js/publish/src/announce.ts` `run` | `Gate`, `Spent` |
| `js/net/src/connection/reload.ts` `Reload.#connect` | `Connect`, `Drop` |
| `js/publish/src/ui/components/status-badge.ts` `statusBadge` | `Badge` |

## Run

```sh
quest gate just js tla publish/verify/Publish.tla
```

This must pass, as Nightly checks.

## Left out

Screen and file sources, `announce="always"`, mute and hide, the camera and microphone failing
separately, the relay refusing the publish, and the badge's split between CONNECTING and
DISCONNECTED while redialing, which one state stands for.
