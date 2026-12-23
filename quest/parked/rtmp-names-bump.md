# [XS] Take kodecs-rtmp events without names

## Goal

moq-rtmp handles a read without copying the app name and stream key into every message event.

## Plan

From the 2026-12-15 security scan (ANT-2026-LIZUWDUF). `kodecs-rtmp` clones both strings per message, and moq-rtmp ignores them. kodecs already plans to remove them and switch `StreamMetadata` rates to exact `Option<f64>` ([moq-dev/kodecs#436](https://github.com/moq-dev/kodecs/issues/436)) in the same release (`quest/m2/kodecs-rtmp-events.md` there). Bump `kodecs-rtmp` here, remove the `u32::MAX` saturation check in `Rates::of` (`rs/moq-rtmp/src/metadata.rs:30`), and test memory for one read full of small messages under long names.

Include in the commit message and the PR description:

```
Discovered by Anthropic's OSS Scanner, as vulnerability ANT-2026-LIZUWDUF.
```

## Waiting

- moq-dev/kodecs: a `kodecs-rtmp` release drops the names from per-message events and makes `StreamMetadata` rates exact. Check: `quest/m2/kodecs-rtmp-events.md` is gone from its `main`, and crates.io lists a version with that change.

## Related

- [Audit leftover kodecs workarounds](/quest/0.22.x/kodecs-apis/README.md) - tracks adopting the redesigned kodecs APIs from moq-dev/kodecs#449
