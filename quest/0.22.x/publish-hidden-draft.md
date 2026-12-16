# [XS] Submit the hidden draft to the datatracker

## Goal

`draft-lcurley-moq-hidden-00` exists on the IETF datatracker.

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` on [kixel-net](/quest/0.23/kixel-net/README.md)): ✅ publish `draft-lcurley-moq-hidden-00` only and drop `draft-lcurley-moq-socket-00` from IETF submission, since native `kixel-net` `stream`/`datagram` forwarding replaces TCP/UDP-over-MoQ across Kixel relays (rejected: submitting `draft-lcurley-moq-socket-00` alongside `draft-lcurley-moq-hidden-00`).

The draft already builds and checks from `drafts/` like the others. Submit it with `nix develop --command just drafts publish draft-lcurley-moq-hidden 00 <email>` and click the confirmation link the datatracker emails, then delete this quest.

## Waiting

- Maintainer (action): submit `draft-lcurley-moq-hidden-00` with `just drafts publish` and the emailed confirmation link. An agent cannot take it: the datatracker confirms by email to the author, and automating that inbox was not worth it for one submission. Done when https://datatracker.ietf.org/doc/draft-lcurley-moq-hidden/ loads.
