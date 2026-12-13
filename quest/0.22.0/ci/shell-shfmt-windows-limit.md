# [XS] Avoid Windows command-line length limit in sh/shell.sh

## Goal

Update `sh/shell.sh` so listing and formatting tracked shell scripts with `shfmt` and `shellcheck` stays under Windows's 32,767-character command-line limit, unblocking `just check` on native Windows (Git Bash).

## Plan

- `sh/shell.sh:21` passes every tracked file in one `shfmt -f=0 -- "${tracked[@]}"` invocation, failing with `Argument list too long` on Windows Git Bash.
- Stream tracked files through `xargs -0` (or pre-filter by extension/shebang before invoking `shfmt`) and chunk the later `shfmt --diff` / `shfmt -w` calls as well.
- Verify `sh/shell.sh check` passes on Linux and Windows Git Bash.

## Closes

- [#10644](https://github.com/moq-dev/moq/issues/10644)
