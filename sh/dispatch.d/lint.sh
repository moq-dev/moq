# shellcheck shell=bash disable=SC2154
# Lints over the whole repository by file type, last so that `just fix` formats what earlier fixers wrote.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

# Ruff lints and formats every Python file under the nearest pyproject.toml.
module python '(\.pyi?|(^|/)pyproject\.toml)$' \
    tools='ruff' fix
# Any file can be a script: shfmt finds the extensionless ones by shebang and
# .editorconfig. shellcheck -x reads the scripts a changed one sources.
module shell '' \
    tools='shellcheck shfmt' fix full='^(sh/shell\.sh|\.editorconfig|flake\.lock)$'
module large_files ''
# Only the release cut edits a MIGRATE.md. A widened run still has a diff to
# check; only an explicit --all has none.
module migrate '(^|/)MIGRATE\.md$'
module text ''
module toml '\.toml$' \
    tools='taplo' fix full='^(\.taplo\.toml|flake\.lock)$'
module justfile '(^|/)justfile$|\.just$' \
    fix full='^flake\.lock$'

check_python() {
    files python '*.py' '*.pyi'
    run xargs -0 ruff check --force-exclude <"$listed"
    run xargs -0 ruff format --check --force-exclude <"$listed"
}
fix_python() {
    files python '*.py' '*.pyi'
    run xargs -0 ruff check --fix --force-exclude <"$listed"
    run xargs -0 ruff format --force-exclude <"$listed"
}
check_shell() {
    files shell
    [[ ! -s "$listed" ]] || run sh/shell.sh check --files="$listed"
}
fix_shell() {
    files shell
    [[ ! -s "$listed" ]] || run sh/shell.sh fix --files="$listed"
}
check_large_files() { run sh/large-files.sh "$large_base"; }
check_migrate() { [[ "$base" == --all ]] || run sh/migrate.sh "$base"; }
check_text() { run sh/text.sh; }
check_toml() {
    files toml '*.toml'
    [[ ! -s "$listed" ]] || RUST_LOG=error run xargs -0 taplo format --check <"$listed"
}
fix_toml() {
    files toml '*.toml'
    [[ ! -s "$listed" ]] || RUST_LOG=error run xargs -0 taplo format <"$listed"
}
check_justfile() {
    files justfile justfile '*/justfile' '*.just'
    [[ ! -s "$listed" ]] || run xargs -0 -n1 just --fmt --check --justfile <"$listed"
}
fix_justfile() {
    files justfile justfile '*/justfile' '*.just'
    [[ ! -s "$listed" ]] || run xargs -0 -n1 just --fmt --justfile <"$listed"
}
