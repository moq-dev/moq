# [XS] A user's agent in a clone finds the user path and touches only its own processes

## Goal

An AI agent asked to use MoQ that clones this repository goes to the user
skill instead of contributor rules, knows `main` docs may run ahead of the
published packages, and the Windows dev docs never tell it to kill other
sessions' processes.

## Plan

Found by the 2026-12-04 agent discovery audit: a Codex agent working inside a
clone read the root `AGENTS.md` and ran `quest context` / `quest gate`; a
Claude agent writing a Rust publisher lost time because `main`'s docs describe
a newer API than crates.io; and a Codex agent ran `doc/setup/dev.md`'s
`taskkill /IM moq-relay.exe /F`, killing every relay on the host, including
other sessions'.

Decided 2026-12-04 (maintainer, `/quest-plan`): ✅ minimal wording (rejected:
also trimming the whole root `AGENTS.md`; leaving `AGENTS.md` unchanged).

- `AGENTS.md`, first line: "Using MoQ in your own project? Follow
  `skills/moq/SKILL.md`; the rest is for contributors."
- `AGENTS.md`, the `Quests:` line: prefix it with "Contributors:".
- `skills/moq/SKILL.md`: one line saying docs on `main` may describe
  unreleased API, so use the references for the installed version (the
  matching docs.rs version for a pinned crate, the installed npm package's
  types and README).
- `doc/setup/dev.md`: replace the `taskkill /IM` block, which stops every
  session's relay on the host, with stopping the demo from its own console
  (Ctrl+C), or, for a demo launched in the background, recording the PID at
  launch and stopping only that process tree (for example
  `$p = Start-Process -PassThru bash -ArgumentList '-c','just dev'`, then
  `taskkill /PID $p.Id /T /F`). Never match processes by name or path, which
  can hit another session's relay.

Public API: none. Wire: none.

## Related

- [doc.moq.dev agent resources](/quest/0.22.x/doc-agent-ready.md) - publishes the same skill
