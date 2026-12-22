# [S] Pass just check on native Windows for a JS change

## Goal

`just check` passes on native Windows (Git Bash, native Python) for a branch
that changes one file under `js/`. The check scripts hand POSIX paths to Bash
and to path patterns, and read files as UTF-8.

Non-goals: a Windows CI job, and any change to what gets checked on any
platform.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ fix the scripts and leave
CI and check coverage alone (rejected: adding Windows CI).

Known causes, each hidden behind the one before it:

1. `sh/js/workspace.py:559` starts `bash` with `str(ROOT / "sh/local.sh")`. A
   backslash path has no `/` for `${BASH_SOURCE[0]%/*}` in `sh/local.sh` to
   strip, so Bun looks for `...\sh\local.sh/local.ts`. Pass `.as_posix()`.
   `bench/local.py:89` and `:124` pass the same kind of path; fix them too.
   Both files also hand over with `os.execvp`, which on Windows starts a new
   process and exits 0 at once, so a failing check would look like a pass.
   There, run the child and exit with its status.
2. `doc/lib/snippets/check.py:31` reads Markdown with the locale encoding, and
   cp1252 fails on it. Pass `encoding="utf-8"` there and on the file's other
   reads and writes.
3. `inputs()` in `sh/js/workspace.py` (line 78) returns `os.path.relpath`
   output. With `\` separators its own `/` comparisons miss, and so does the
   `module js` pattern (`sh/dispatch.sh:204`), so every cross-tree input is
   reported as unmapped. Normalize once where the path is made. Its reads at
   lines 77 and 189 also take the locale encoding.

Expect more behind the third. Run `just check` on a one-file `js/` branch, fix
what fails, and repeat until it passes, keeping each fix in the script at fault.
Then add a type error and confirm that `just check` fails.
Add cases to `sh/js/workspace.test.py` that fail on Linux without the path
fixes, such as by feeding Windows-style paths to the normalizing step.

Public API: none. Wire: none.

## Hosts

- windows - only a native run shows the remaining failures

## Closes

- [#12844](https://github.com/moq-dev/moq/issues/12844)
