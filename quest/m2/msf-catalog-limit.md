# [S] Forward-port the MSF catalog size limit

## Goal

`main` refuses an MSF catalog past the size `release` already refuses, so the
`0.22.0` cut ships no parser that accepts a peer-sized catalog the published
0.5.x line rejects. Rust and JS enforce the same limit.

## Plan

Decided 2026-12-01 (maintainer, /quest-run, from the landed-so-far
[migration audit](/quest/m3/release/migrate-audit.md)): ✅ forward-port a
catalog size limit to `main` as an m2 quest before the cut (rejected: an m3
quest after the cut). A catalog is peer-controlled input, so it needs a bound
by design.

[moq-dev/moq#9288](https://github.com/moq-dev/moq/pull/9288) landed on
`release` only (98aa7a5763). It refuses a serialized catalog over 32 MiB in
`Catalog::from_str` before parsing JSON, and caps the resolved
initialization data at 32 MiB across every serde entry point, counting inline
data once. `main` never got it: it shares resolved `initData` as `Arc<str>`
([moq-dev/moq#7949](https://github.com/moq-dev/moq/pull/7949)), which removes
the reference amplification but leaves no bound on the catalog itself.

- Port the serialized-size limit to `rs/moq-msf`'s `Catalog::from_str` and its
  `Deserialize` path, as a private 32 MiB constant like #9288's (no public
  constant, which #9288 also rejected).
- Keep the resolved-`initData` cap only if `Arc` sharing still lets a small
  catalog resolve to more than its own size somewhere, such as a copy into an
  owned buffer. Otherwise record why the serialized limit is enough.
- Mirror the limit in `@moq/msf`'s catalog decode, per AGENTS.md's Rust and JS
  sync rule.
- Port #9288's boundary tests, including its 65-entry compatibility case, and
  add one just over the limit in each language.
- No public API change and no migration note: the limit matches the published
  line.
