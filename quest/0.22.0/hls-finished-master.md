# [S] Wait for the final HLS renditions after a recording's catalog closes

## Goal

Keep the first master playlist of a finished recording from omitting playable
audio or video while its media is still being indexed. Preserve the route's
bounded wait and release refused renditions.

## Plan

Found during [the live master review](https://github.com/moq-dev/moq/pull/11682).
In `rs/moq-hls/src/export/renditions.rs`, a clean catalog finish closes the
set while individual media windows continue loading. `poll_advertised` treats
that closure as ready and reads the current map even when `listed()` serves
a retained tail.

Reproduce with a finished catalog and delayed media, including an emptied
catalog with a retained tail. Check the first master response. Compare
`poll_video_init` for how to keep waiting on final renditions after closure,
while still releasing empty and failed sets.
