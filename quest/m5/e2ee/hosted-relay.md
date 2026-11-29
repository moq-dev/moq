# [M] Verify encrypted audio through a hosted relay

## Goal

Run the same encrypted Rust-to-browser Opus proof through a local relay and an authorized disposable moq.pro project. Record which negotiated versions preserve publisher instance metadata and allow the subscriber to discover the correct epoch.

## Plan

- With the hosted operator, confirm the available wire versions and transports and choose an isolated project and test window. Give the publisher and subscribers short-lived credentials scoped to the disposable namespace. Distribute ephemeral content keys to the endpoints separately.
- Run the existing proof against both relay targets. Confirm audio decodes, wrong credentials fail closed, and a publisher restart binds the subscriber to the new instance. Record negotiated protocol and transport with any failure while keeping keys and bearer URLs out of output. Only a path that carries the publisher's identity end to end (lite-07) discovers the epoch from the announcement; on lite-06 or MoQ Transport, supply the epoch to the subscriber out of band and verify playback and restart rebinding, so a version that omits it is not reported as a relay regression.
- Ramp synthetic receivers through 8, 65, and 128 within the approved limits. Report delivery rate, first decoded audio, and p95 delivery time separately from connection setup. Run representative active audio and video clients separately before drawing conclusions about meeting capacity.
- Record a minimal discrepancy if a hosted capability differs from the local relay. Keep carrier integration and application key distribution outside this quest.

## Required

- [Cross-language encrypted proof](/quest/m5/e2ee/interop.md) - supplies the same reproducible client test for both relay targets
