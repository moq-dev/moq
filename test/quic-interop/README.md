# QUIC interop

Run `nix develop --command just test quic-interop` on Linux with Docker or
Podman. It builds the `quic-interop` example of `moq-tokio`, an `hq-interop`
(HTTP/0.9) file server and client on the same `quic::driver` production uses,
packs it into the QUIC Interop Runner's endpoint image, and runs every
runner case and measurement with kuic as the server against each peer, then
as the client.

Narrow a local run to one pair and one case:

```sh
just test quic-interop --peers quic-go --cases handshake --roles server
```

`--peers kuic` runs kuic against itself, which the default leaves to kuic's own tests.

[`cases.toml`](cases.toml) pins the runner commit, the simulator, and every
peer image by digest, so a peer's release cannot change a result. While the
upstream repository is unavailable, the harness fetches that runner commit
from a [public fork](https://github.com/pylaterreur/quic-interop-runner).
`cases.toml` also lists the expected results. Every case passes in both roles, except the ones its
`unsupported` tables list with the reason (the endpoint exits 127 for each,
which the runner reports as unsupported), and the cells its `known` entries
list with why: a peer's own `unsupported`, a kuic failure with the quest
that owns it, or a peer's failure that interop.seemann.io shows against other
stacks too. Any other result fails the run. A known failure may also pass,
since loss and timing make those cases probabilistic; the run prints each
such pass, and the owning quest deletes the entry once its fix lands.

The runner marks a client that fails against every server as unsupported;
the harness turns that off, since it would hide a kuic regression that
breaks against every peer.

The runner's rebind cases want an answer to the first `PATH_CHALLENGE` on each
new path even when the simulator dropped it. The harness patches that check:
the first challenge to reach the client on each path must be answered, and a
path where none did fails.

The runner names its containers and networks, so a host runs one matrix at a
time; a second run waits for the first. Rootless Podman needs three changes
to the runner's Compose file, which the harness applies when `docker` is
Podman: no interface names, no memlock limit, and no SELinux labels on the
bind mounts.

Weekly runs one job per peer and role (`.github/workflows/quic-interop.yml`), and a
branch that changes kuic can run the same workflow by hand:
`gh workflow run quic-interop.yml --ref <branch>`. A failed
cell keeps the runner's logs, pcaps, TLS key logs, and kuic's own log in
the job's artifact; cells that read as expected drop theirs. In a test case,
kuic's log traces every connection (`kuic::connection` at trace, each line
under its `drive{id=N}` span), so a stalled handshake shows what each timer
did and why nothing went out; a measurement logs at info, so tracing never
costs it throughput.

To bump a pin, change it in `cases.toml` (or the endpoint base image in the
`Dockerfile`), run the full matrix, and update `known` to match.
