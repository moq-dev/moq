# [XS] moq-shaper's CLI requires a jitter model when the delay varies

## Goal

`moq-shaper --jitter <nonzero>` without `--jitter-model` exits with an error naming both models, as a profile TOML whose delay varies already does, instead of silently drawing `uniform` jitter. A run that wants datagrams to overtake each other says so. Non-goals: changing either model's behavior, or the TOML rule.

## Plan

Why: `--jitter-model` defaults to `uniform`, which lets a later datagram overtake an earlier one, and QUIC reads an overtake deeper than its packet threshold as loss. On a shaped four-node mesh, a lane run with `--jitter` and no model saw 38% of datagrams arrive out of order, almost all of its declared losses spurious, so the run measured the congestion response rather than the jittery path it meant to. The TOML profiles refuse this (`Side::split` in `rs/moq-shaper/src/preset.rs`); the flags never got the same rule.

Decided 2026-11-30 (maintainer, [moq-dev/moq#10090](https://github.com/moq-dev/moq/pull/10090#issuecomment-7303790643)): ✅ the CLI requires `--jitter-model` whenever `--jitter` is set (rejected: keeping the silent `uniform` default).

- `rs/moq-shaper/src/main.rs`: drop `default_value_t` from `jitter_model` (make it an `Option`) and refuse a nonzero `--jitter` without it in `flags`. A zero `--jitter` needs no model, as in TOML. Share the TOML rule's explanation of the two models in one helper both paths call, so they cannot drift, with each caller naming its own spelling (`--jitter-model` or `jitter_model`).
- Drop `Jitter`'s `#[default]` if nothing that lets the delay vary still relies on it.
- Update the examples that pass `--jitter` alone to name a model: `rs/moq-shaper/README.md` (usage example, the `--jitter-model` row saying "(the default)", and the Jitter section's "The default, `uniform`"), and `test/drill/README.md`. Search scripts and justfiles for other `--jitter` callers.
- Test in `rs/moq-shaper/tests/cli.rs`, with `--delay 5ms` throughout so the delay never rejects the jitter: `--jitter 5ms` alone fails naming `--jitter-model`, and with either model it starts.

Not a published API break: the crate is `publish = false`.

## Closes

- [#10158](https://github.com/moq-dev/moq/issues/10158)

## Related

- [moq-shaper's own socket](/quest/0.22.0/shaper-socket.md) - the other open shaper fix
