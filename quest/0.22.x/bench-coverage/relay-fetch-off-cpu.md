# [S] Explain the relay HTTP fetch's off-CPU wait

## Goal

`relay_endpoints::web_fetch[fetchers=1/*]` spends about 59 µs per fetch of a cached
group whatever the payload (4 KiB and 256 KiB time alike), yet swole reports only
0.45-0.47 CPUs busy on its current-thread runtime: roughly half the request waits
parked. Profile what one in-process `/fetch/*` blocks on (admission hand-off, the
route follow, the fetch deadline, or the body stream) and remove the wait if it is
avoidable, measured before and after with `just bench -- -p moq-relay --features
test-support --bench relay_endpoints`.

Found by https://github.com/moq-dev/moq/pull/11341.

Non-goals: changing the response format or the fetch's 30 s deadline.

