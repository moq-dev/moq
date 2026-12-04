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
- `AGENTS.md`, last line: prefix the quest line with "Contributors:".
- `skills/moq/SKILL.md`: one line saying docs on `main` may describe
  unreleased API, and that doc.moq.dev and docs.rs match published versions.
- `doc/setup/dev.md`: replace the `taskkill /IM` block with stopping the
  relay by PID (for example `Get-Process moq-relay | Where-Object Path -like
  "$PWD\*"` or the PID the dev recipe prints), so only this checkout's
  processes stop.

Public API: none. Wire: none.

## Related

- [doc.moq.dev agent resources](/quest/m3/doc-agent-ready.md) - publishes the same skill
