# [M] Detect an encoder switch that keeps its PAT identity

## Goal

Resolve a suspected MPEG-TS clock step when a PMT remaps the clock or elementary PIDs while the transport stream ID and program number stay the same. Ordinary PMT revisions must continue to work.

## Waiting

- Maintainer: What should confirm the clock step when the PMT moves the old PIDs during lookahead?
  - Require corroborating timestamps (Recommended) - Compare clocks across the remap where streams can be matched unambiguously. A routine PMT revision alongside one bad timestamp can then stay on the current identity.
  - Use the remap as corroboration - End the identity on a clock step and a PID remap alone, including when no old and new elementary streams can be matched.
