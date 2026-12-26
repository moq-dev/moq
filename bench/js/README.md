# Headless JS packages

Run these Bun benchmarks individually or together with the other CSV runners
in `just gh nightly js`. Each checks its results outside the timed section.

- `just js room-bench` measures delivery to 4, 16, or 64 listening participants.
  Over one simulated second a speaker publishes 1, 4, or 16 presence updates
  and chat messages each. Each tick also times one guest joining and leaving.
- `just js auth-bench` measures signing, verification, and path authorization
  with HS256, ES256, and EdDSA. The active key is last among 1, 16, or 256 keys.
  The requested path falls under the last of 1, 16, or 64 grants.
- `just js stats-bench` measures a prefix reader decoding and merging a burst
  of 1, 4, or 16 updates across 64, 512, or 4096 broadcasts. Each update
  increments one broadcast's byte count. Encoding runs outside the timer.
