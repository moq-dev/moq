# [S] Restore the pinned QUIC interop runner for Nightly and local runs

## Goal

All five Nightly peer jobs fetch the pinned runner without credentials and reach the matrix. Run `just test quic-interop --peers kuic --cases handshakecorruption` locally and verify the self-pair succeeds.

## Plan

[The previous self-pair](https://github.com/moq-dev/moq/actions/runs/48902276209/job/150396099920) passed with the same pin. In [the next Nightly](https://github.com/moq-dev/moq/actions/runs/49036477014/job/150832431384), all five peers failed with Git asking for a GitHub username after the image build. During [the reconnect investigation](https://github.com/moq-dev/moq/pull/11517), the repository and commit endpoints both returned 404 locally, so the failure extends beyond the individual ref.

Check anonymous access to `quic-interop/quic-interop-runner` and the exact `test/quic-interop/cases.toml` commit with the shallow fetch in `test/quic-interop/run.sh`. Verify the existing pin first. If upstream moved, update the fetch URL to the verified public source preserving the commit. Keep the expected cell results unchanged.

Public API: none. Wire: none.
