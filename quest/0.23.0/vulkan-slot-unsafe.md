# [XS] Make Vulkan Slot::new and Slot::publish unsafe

## Goal

`moq_video::frame::vulkan::Slot::new` and `Slot::publish` are `unsafe fn`s,
so a producer attests in an `unsafe` block that it meets their documented
contract: valid exports matching the original allocation and image creation
parameters, and the `VK_QUEUE_FAMILY_EXTERNAL` release before `ready` and
acquire after completion. Safe Rust can no longer hand an importer an image
it does not own on the GPU.

## Plan

[moq-dev/moq#10840](https://github.com/moq-dev/moq/pull/10840) (Vulkan Video
encode on RADV) made both methods `unsafe` and documented the contract in
their `# Safety` sections. The revert that keeps the 0.22 additive phase
undid only the `unsafe` keywords, since `just api-diff --deny` reads them as
breaks against 0.22.0; the encoder, the queue-family handoff, the CARLA
bridge C ABI, and the `# Safety` docs stayed on `main` (maintainer,
2026-12-07, to avoid breaking moq-dev/carla, whose plugin already speaks the
new ABI).

Re-land from that PR's diff once the API phase opens: put `unsafe` back on
both signatures, wrap each call (the wgpu exporter in
`render/export/vulkan.rs`, the CARLA bridge's `Source::import` and
`Job::publish`, and the CUDA and Vulkan tests) in `unsafe {}`, and turn their
`Slot contract:` comments back into `SAFETY:` comments, and drop "(not yet
`unsafe`)" from the importer's `SAFETY:` comments in
`encode/backend/vulkan/import.rs`. Restore "The unsafe
constructor" in `rs/moq-video/README.md`. It is breaking, so the PR title
takes `!` and its Impact says how to migrate (wrap the calls in `unsafe` and
uphold the `# Safety` contract). Tracked with the other 0.22 additive
re-lands in [moq-dev/moq#11010](https://github.com/moq-dev/moq/issues/11010).

Public API: breaking in `moq-video`. Wire: none.

## Waiting

- Maintainer (action): open the API phase before this re-lands. Check: `version.json` reads
  `"minor": "0.22"` and `"phase"` is `"api"` or `"wire"`.
