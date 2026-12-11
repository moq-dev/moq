# [M] Pull an RTSP camera only while its media tracks are wanted

## Goal

Add an on-demand pull mode to `moq-rtsp` that probes the camera once to publish its catalog, idles the RTSP session (`TEARDOWN`, or `PAUSE` where supported) while no media track is wanted (`track::Producer::demand`), and resumes onto the same track producers on the catalog's clock starting at a keyframe when a subscriber returns.

## Plan

- Needed by downstream RTSP connectors that cannot implement on-demand pull outside `moq-rtsp` because `Client::pull` creates fresh tracks/timelines per session and relays keep `broadcast::Producer::demand()` alive via catalog subscription.
- Design and implement the on-demand state machine in `rs/moq-rtsp`: initial catalog probe, idle transition when all media tracks lose demand, resume onto the existing track producers at a keyframe when demand returns, and clean end/restart if the camera's codecs or parameters change on resume (matching `End::Jumped`).
- Add tests covering probe, idle on zero media demand (while catalog remains subscribed), keyframe resume on the same track timeline, and codec-change reset.

## Closes

- [#10718](https://github.com/moq-dev/moq/issues/10718)
