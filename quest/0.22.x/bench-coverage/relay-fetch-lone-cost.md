# [S] Cut the setup cost a lone relay fetch pays alone

## Goal

On x86-64 Linux, `relay_endpoints::web_fetch[fetchers=1/*]` takes about 64 µs
of CPU (about 227k user instructions at IPC 0.8), while each of 16 concurrent
fetches of the same group takes about 20 µs (about 140k instructions). The
extra 87k instructions are work a lone fetch pays alone and concurrent fetches
share: a flat profile points at the live subscription `fetch_group` opens and
drops for the newest group (`TrackState::spawn`, `Subscriptions::replace`,
`FrontServe` and `Routes::new`) and the cache misses that come with it.
Attribute those instructions with `swole inspect`, then remove the shared setup
or make it cheaper. Measure before and after with
`just bench -- -p moq-relay --features test-support --bench relay_endpoints`.

Found by https://github.com/moq-dev/moq/pull/11576, which showed that macOS's
off-CPU wait in this benchmark came from the harness, not from this cost.

Non-goals: changing the response format, the fetch's 30 s deadline, or which
group a fetch serves.
