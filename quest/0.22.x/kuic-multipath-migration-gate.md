# [S] Wait for the peer CID before timing validation on a rebound kuic path

## Goal

A server that accepts a new multipath path and then sees its address change before the client's connection ID arrives gives the rebound address a full validation window once it can send. No public API or wire change.

## Plan

Both reviewers of [the path opening fix](https://github.com/moq-dev/moq/pull/11661) found that `Conn::migrate` in `rs/kuic/src/connection/mod.rs` arms `PathTimer::PathValidation` unconditionally. An authenticated non-probing packet with a new high packet number from a changed port reaches it even when the path has no destination CID. The server cannot challenge that address yet.

Reproduce with simulated rebinding before the first peer CID, delaying the CID beyond three PTOs. Gate migration's timer on `Conn::sends_on`, letting first CID delivery start validation if held. Keep the existing PTO calculation for paths that can send. Verify recovery and normal rebinding, and follow `rs/kuic/AGENTS.md` for instruction counts.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Waiting

- moq-dev/moq: wait for [the path opening fix](https://github.com/moq-dev/moq/pull/11661) to merge into main so first CID delivery starts validation
