# [XS] Fix GOAWAY request restart bullet in doc/lib/js/net.md

## Goal

The GOAWAY section in `doc/lib/js/net.md` accurately states that a resolved `request(path)` stays on its accepted identity and ends when that identity stops serving, while `follow(path)` moves to the replacement identity.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11022](https://github.com/moq-dev/moq/issues/11022)):
- ✅ Plan in `0.22.x-later` (rejected: closing as opportunistic doc fix).

Implementation guidance:
- Update `doc/lib/js/net.md:52` (**GOAWAY moves the session**), which currently claims *"an unpinned announced request follows the replacement"*, contradicting `doc/lib/js/net.md:47` (**Follow restarts**) and `js/net/src/origin.ts:965-1014,2505-2507,2607-2624` (`OriginState.#reroute` never moves a resolved slot to another identity; `request(path)` stays on its accepted identity and ends `Unroutable`, while only `follow(path)` follows replacements).
- Check surrounding sentences in `doc/lib/js/net.md` for consistency and run `bun run --cwd doc check`.

Public API: none. Wire: none.

## Closes

- [#11022](https://github.com/moq-dev/moq/issues/11022)
