# [XS] Deploy the nix.moq.dev Worker's B2 refusal, 503, and resume fixes

## Goal

`nix.moq.dev` runs `main`'s `infra/nix` Worker from [moq-dev/moq#11471](https://github.com/moq-dev/moq/pull/11471): an inconclusive B2 read (throttle, outage, or a refusal that isn't a rejected key, such as a reached cap) answers 503 with `Retry-After` instead of a 404 Nix caches for an hour, and a NAR resume is a ranged GET checked against the first response's ETag and `Content-Range` instead of a signed `If-Match` Cloudflare breaks.

## Plan

Merging doesn't deploy the Worker. Run `just infra nix deploy` from `main` with this desktop's `wrangler login`, as decided 2026-11-25 for the [NAR stream verification](https://github.com/moq-dev/moq/pull/11614), and record the deployed version in the deployment PR. Then check `curl -sI https://nix.moq.dev/00000000000000000000000000000000.narinfo` answers 404 with no `Retry-After`, and a released path's narinfo (such as `r5yvhw817w4g9n7r2g0xc7zkyg5cifnk`, `moq-gst-0.22.3`) answers 200 and its `nar/` URL streams in full.

## Related

- [Hand off infra/nix](/quest/0.22.0/ci/retire-infra-nix.md) - carries the 503 into `nix.kixel.quest` and verifies large/interrupted NAR transfers complete cleanly on R2
