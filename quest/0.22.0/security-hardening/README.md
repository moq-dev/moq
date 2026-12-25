# Security and DoS hardening

## Goal

Eliminate the Critical, High, and Medium resource-exhaustion, amplification, SSRF, URL-smuggling, and memory/CPU DoS vulnerabilities from the red-team security audit across `moq-net`, `moq-relay`, `moq-auth`, `moq-tokio`, `moq-webrtc`, `moq-rtmp`, `moq-json`, `moq-hls`, and `@moq/{net,auth,json}` via patch-safe `0.22.0` fixes so an external attacker with a laptop or small botnet cannot OOM, CPU-starve, proxy-bypass, or pivot through a relay or gateway.

Non-goals: breaking `0.22` public APIs or frozen wire formats (breaking FFI/C overrides live in `0.23`), changing `kixel-net` (already capped), or spending cycles on self-harm-only publisher behavior that affects no other tenant.

## Plan

Every child quest targets disjoint files and crates so all fixes can land in parallel on `main` and ship in the next `0.22.x` additive cut without `release` backport quests. Upstream HTTP/3 WebTransport `CONNECT` URL validation is tracked separately in [moq-dev/web-transport#732](https://github.com/moq-dev/web-transport/issues/732).
