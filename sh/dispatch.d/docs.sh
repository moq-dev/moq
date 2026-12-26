# shellcheck shell=bash disable=SC2154
# Specifications and Markdown.
# Sourced by sh/dispatch.sh, which documents the registrations and runners.

module drafts '^(drafts/|sh/drafts/|doc/\.vitepress/drafts\.ts$)' \
    tools='kramdown-rfc xml2rfc'
# rumdl, configured in .rumdl.toml.
module markdown '\.(md|markdown)$' \
    tools='rumdl' fix full='^(\.rumdl\.toml|flake\.lock)$'

check_markdown() {
    files markdown '*.md' '*.markdown'
    [[ ! -s "$listed" ]] || run xargs -0 rumdl check --quiet -- <"$listed"
}
fix_markdown() {
    files markdown '*.md' '*.markdown'
    [[ ! -s "$listed" ]] || run xargs -0 rumdl fmt --quiet -- <"$listed"
}
