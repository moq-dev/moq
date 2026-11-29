# [M] Investigate rust/extra/demux route/pins 1/shards 4 time, rust/extra/jitter admission/16/64 time, and 20 more

## Goal

Kixel Quest measured what the Plan lists and filed it here on its own. For each finding:

1. Diagnose its cause, starting from the culprit's diff and sessions where it has them.
2. Have a second session, one that did not write the diagnosis, try to refute it, and diagnose again when it does.
3. Fix it, accept it with the reason recorded in this Plan, or improve on it further. A fix carries the measurement that shows it.

Then look past the finding: make the related improvements the diagnosis turns up where they fit here, and add the rest as follow-up quests.

## Plan

Each finding keeps the comment Kixel Quest finds it by, so a later run that sees it again adds its sighting here instead of filing it anew.

### `rust/extra/demux_route/pins_1/shards_4 time`: flake

<!-- kixel.quest finding {"series":"rust/extra/demux_route/pins_1/shards_4 time","culprit":null} -->

- Series: [`rust/extra/demux_route/pins_1/shards_4 time`](https://kixel.quest/factory/series/18265?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 21.5 % against a baseline of 5 %, +16.5 % (+330%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 4 observations of 2 commits, against the 5% regression it must detect; chi-square test p = 9.3e-9.

### `rust/extra/jitter_admission/16/64 time`: flake

<!-- kixel.quest finding {"series":"rust/extra/jitter_admission/16/64 time","culprit":null} -->

- Series: [`rust/extra/jitter_admission/16/64 time`](https://kixel.quest/factory/series/18139?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 14.93 % against a baseline of 5 %, +9.925 % (+198.5%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 6 observations of 3 commits, against the 5% regression it must detect; chi-square test p = 0.0000067.

### `rust/extra/ts_video/4096/1024 time`: flake

<!-- kixel.quest finding {"series":"rust/extra/ts_video/4096/1024 time","culprit":null} -->

- Series: [`rust/extra/ts_video/4096/1024 time`](https://kixel.quest/factory/series/18224?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 13.02 % against a baseline of 5 %, +8.02 % (+160.4%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 6 observations of 3 commits, against the 5% regression it must detect; chi-square test p = 0.00014.

### `rust/qmux/qmux_receive/pipe/qmux-02/1s/1streams time`: flake

<!-- kixel.quest finding {"series":"rust/qmux/qmux_receive/pipe/qmux\u002d02/1s/1streams time","culprit":null} -->

- Series: [`rust/qmux/qmux_receive/pipe/qmux-02/1s/1streams time`](https://kixel.quest/factory/series/17897?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 43.58 % against a baseline of 5 %, +38.58 % (+771.5%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 6 observations of 3 commits, against the 5% regression it must detect; chi-square test p = 4.0e-49.

### `rust/shared/cmaf-export-frames/4tracks-1frames/256 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/cmaf\u002dexport\u002dframes/4tracks\u002d1frames/256 time","culprit":null} -->

- Series: [`rust/shared/cmaf-export-frames/4tracks-1frames/256 time`](https://kixel.quest/factory/series/18952?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 8.985 % against a baseline of 5 %, +3.985 % (+79.7%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0064.

### `rust/shared/container-export/mkv/1x1 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/container\u002dexport/mkv/1x1 time","culprit":null} -->

- Series: [`rust/shared/container-export/mkv/1x1 time`](https://kixel.quest/factory/series/19111?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 11.38 % against a baseline of 5 %, +6.38 % (+127.6%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.000093.

### `rust/shared/endpoint_route/connections_4096/cids_5 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/endpoint_route/connections_4096/cids_5 time","culprit":null} -->

- Series: [`rust/shared/endpoint_route/connections_4096/cids_5 time`](https://kixel.quest/factory/series/19288?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 12.18 % against a baseline of 5 %, +7.182 % (+143.6%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.000017.

### `rust/shared/mkv-payloads/payload-1024/chunk-4223059 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/mkv\u002dpayloads/payload\u002d1024/chunk\u002d4223059 time","culprit":null} -->

- Series: [`rust/shared/mkv-payloads/payload-1024/chunk-4223059 time`](https://kixel.quest/factory/series/19064?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 9.082 % against a baseline of 5 %, +4.082 % (+81.63%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0056.

### `rust/shared/mkv-payloads/payload-1048576/chunk-4194387 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/mkv\u002dpayloads/payload\u002d1048576/chunk\u002d4194387 time","culprit":null} -->

- Series: [`rust/shared/mkv-payloads/payload-1048576/chunk-4194387 time`](https://kixel.quest/factory/series/19067?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 9.263 % against a baseline of 5 %, +4.263 % (+85.25%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0042.

### `rust/shared/receive_evict/streams/4096 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/receive_evict/streams/4096 time","culprit":null} -->

- Series: [`rust/shared/receive_evict/streams/4096 time`](https://kixel.quest/factory/series/19292?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 8.983 % against a baseline of 5 %, +3.983 % (+79.66%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0065.

### `rust/shared/relay_http_auth_server/connections=1/16 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/relay_http_auth_server/connections=1/16 time","culprit":null} -->

- Series: [`rust/shared/relay_http_auth_server/connections=1/16 time`](https://kixel.quest/factory/series/19465?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 10.42 % against a baseline of 5 %, +5.415 % (+108.3%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.00060.

### `rust/shared/relay_http_auth_server/connections=16/16 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/relay_http_auth_server/connections=16/16 time","culprit":null} -->

- Series: [`rust/shared/relay_http_auth_server/connections=16/16 time`](https://kixel.quest/factory/series/19468?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 10.66 % against a baseline of 5 %, +5.659 % (+113.2%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.00038.

### `rust/shared/rtmp_amf0/nulls/1024 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/rtmp_amf0/nulls/1024 time","culprit":null} -->

- Series: [`rust/shared/rtmp_amf0/nulls/1024 time`](https://kixel.quest/factory/series/19510?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 9.771 % against a baseline of 5 %, +4.771 % (+95.42%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 6 observations of 3 commits, against the 5% regression it must detect; chi-square test p = 0.0095.

### `rust/shared/rtmp_amf0/nulls/1048576 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/rtmp_amf0/nulls/1048576 time","culprit":null} -->

- Series: [`rust/shared/rtmp_amf0/nulls/1048576 time`](https://kixel.quest/factory/series/19511?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 9.854 % against a baseline of 5 %, +4.854 % (+97.08%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 6 observations of 3 commits, against the 5% regression it must detect; chi-square test p = 0.0087.

### `rust/shared/schedule/group_priority/queued_256_changed_16_mixed time`: flake

<!-- kixel.quest finding {"series":"rust/shared/schedule/group_priority/queued_256_changed_16_mixed time","culprit":null} -->

- Series: [`rust/shared/schedule/group_priority/queued_256_changed_16_mixed time`](https://kixel.quest/factory/series/19356?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 11.94 % against a baseline of 5 %, +6.941 % (+138.8%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.000029.

### `rust/shared/stats/prefix/10000p_8d_0h time`: flake

<!-- kixel.quest finding {"series":"rust/shared/stats/prefix/10000p_8d_0h time","culprit":null} -->

- Series: [`rust/shared/stats/prefix/10000p_8d_0h time`](https://kixel.quest/factory/series/19558?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 11.35 % against a baseline of 5 %, +6.352 % (+127%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.000099.

### `rust/shared/stats/roots/10000p_1000r time`: flake

<!-- kixel.quest finding {"series":"rust/shared/stats/roots/10000p_1000r time","culprit":null} -->

- Series: [`rust/shared/stats/roots/10000p_1000r time`](https://kixel.quest/factory/series/19572?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 10.51 % against a baseline of 5 %, +5.515 % (+110.3%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.00050.

### `rust/shared/stats/roots/10000p_100r time`: flake

<!-- kixel.quest finding {"series":"rust/shared/stats/roots/10000p_100r time","culprit":null} -->

- Series: [`rust/shared/stats/roots/10000p_100r time`](https://kixel.quest/factory/series/19573?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 10.6 % against a baseline of 5 %, +5.601 % (+112%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.00043.

### `rust/shared/stats/tick/10000p_1t_100pct time`: flake

<!-- kixel.quest finding {"series":"rust/shared/stats/tick/10000p_1t_100pct time","culprit":null} -->

- Series: [`rust/shared/stats/tick/10000p_1t_100pct time`](https://kixel.quest/factory/series/19579?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 10.85 % against a baseline of 5 %, +5.851 % (+117%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.00026.

### `rust/shared/stats/tick/1000p_4t_100pct time`: flake

<!-- kixel.quest finding {"series":"rust/shared/stats/tick/1000p_4t_100pct time","culprit":null} -->

- Series: [`rust/shared/stats/tick/1000p_4t_100pct time`](https://kixel.quest/factory/series/19588?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 8.898 % against a baseline of 5 %, +3.898 % (+77.95%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0073.

### `rust/shared/ts_si_pending_pcr/4096/1 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/ts_si_pending_pcr/4096/1 time","culprit":null} -->

- Series: [`rust/shared/ts_si_pending_pcr/4096/1 time`](https://kixel.quest/factory/series/19075?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 21.44 % against a baseline of 5 %, +16.44 % (+328.8%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 2.6e-18.

### `rust/shared/video-reorder/backward/64x256 time`: flake

<!-- kixel.quest finding {"series":"rust/shared/video\u002dreorder/backward/64x256 time","culprit":null} -->

- Series: [`rust/shared/video-reorder/backward/64x256 time`](https://kixel.quest/factory/series/19140?repository=508763694), in %.
- A flake: fix it at the root cause now, or disable it until it is fixed and record that here. Never retry it, wait it out, or loosen what it checks. This quest stays open until it is fixed and enabled again.
- 2026-11-29: 9.119 % against a baseline of 5 %, +4.119 % (+82.38%), at [`3be969a`](https://github.com/moq-dev/moq/commit/3be969a376c0b2b8e45daafc8056eae16e2c0d77). Spread as two pooled standard deviations from each commit's mean, over 10 observations of 5 commits, against the 5% regression it must detect; chi-square test p = 0.0053.
