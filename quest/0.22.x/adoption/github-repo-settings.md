# [XS] Configure GitHub social preview image and repository topics

## Goal

Give `moq-dev/moq` a custom GitHub social preview card (`doc/public/og.png`) and full 20-topic search coverage on GitHub.

## Plan

Verified via `gh repo view moq-dev/moq`: `usesCustomOpenGraphImage` is `false` and `repositoryTopics` lists only 5 topics (`media`, `quic`, `live`, `moq`, `real-time`).

Add the remaining 15 high-intent topics (`webtransport`, `webcodecs`, `webrtc`, `hls`, `streaming`, `low-latency`, `video`, `audio`, `cdn`, `sfu`, `rust`, `typescript`, `rtmp`, `srt`, `rtsp`) and upload `doc/public/og.png` as the repository's custom social preview image.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): upload `doc/public/og.png` under GitHub repository Settings -> Social preview (no GitHub API exists for social preview images) and ensure the 15 additional topics above are set on `moq-dev/moq`. Verify with `gh repo view moq-dev/moq --json usesCustomOpenGraphImage,repositoryTopics` showing `usesCustomOpenGraphImage: true` and 20 topics.

## Related

- [registry-and-github-metadata](/quest/0.22.x/adoption/registry-and-github-metadata.md) - repo-committed registry metadata, issue templates, and release `Latest` hygiene
