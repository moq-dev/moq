# [XS] Submit the hidden and socket drafts to the datatracker

## Goal

`draft-lcurley-moq-hidden-00` and `draft-lcurley-moq-socket-00` exist on the
IETF datatracker, hidden first or together with socket, so the socket draft's
informative `moqhidden` reference resolves.

## Plan

Both drafts already build and check from `drafts/` like the others. Submit each
with `nix develop --command just drafts publish <name> 00 <email>` and click the
confirmation link the datatracker emails. Once hidden is on the datatracker,
replace the socket draft's hand-written `moqhidden` reference with
`I-D.lcurley-moq-hidden` in a follow-up PR, then delete this quest.

## Waiting

- Maintainer (action): submit `draft-lcurley-moq-hidden-00`, then `draft-lcurley-moq-socket-00`, with `just drafts publish` and the emailed confirmation link. An agent cannot take it: the datatracker confirms by email to the author, and automating that inbox was not worth it for two submissions. Done when https://datatracker.ietf.org/doc/draft-lcurley-moq-hidden/ and https://datatracker.ietf.org/doc/draft-lcurley-moq-socket/ both load.
