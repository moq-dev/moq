# Exits 0 when a full-context diff on stdin breaks its baseline, 1 when it only adds.
#
# usage: awk -v lang=js|ffi -f breaks.awk
#
# A removed line breaks, which includes a changed one, such as a narrowed type or a
# rename. A line's declaration is the nearest line above it indented less, so an
# added line inside a declaration the baseline has is judged by that declaration;
# a whole new declaration only adds. Inside an existing declaration, an optional
# TypeScript property (`name?: T`, or a zod `ZodOptional` field) adds, since no
# caller must pass it. For JS, so does a new declaration in a namespace, any new
# member of a class, and any new member of an interface or object type other than
# a required property, which a caller building one must now pass. Every other
# added line breaks, such as a field of a C struct.
/^(@@|\\)/ { next }
{ mark = substr($0, 1, 1); line = substr($0, 2) }
mark == "-" { broke = 1; exit }
line ~ /^[[:space:]]*$/ { next }
{
    match(line, /^[[:space:]]*/)
    sibling = ""
    while (depth && indent[depth] >= RLENGTH) { if (indent[depth] == RLENGTH) sibling = parent[depth]; depth-- }
    # A closing bracket ends the added line it lines up with, such as an optional property's inline object type.
    closes = sibling == "+" && line ~ /^[[:space:]]*[]})]/
    if (mark == "+" && depth && parent[depth] == " " && !closes && !adds(text[depth], line)) { broke = 1; exit }
    indent[++depth] = RLENGTH
    parent[depth] = mark
    text[depth] = line
}
END { exit !broke }

# Whether `member`, added inside the unchanged declaration `owner`, only adds.
function adds(owner, member) {
    if (member ~ /^[[:space:]]*(readonly[[:space:]]+)?[A-Za-z_$][A-Za-z0-9_$]*(\?:|:[[:space:]]*Zod(Mini)?Optional<)/) return 1
    if (lang != "js") return 0
    if (owner ~ /(^|[[:space:]])namespace[[:space:]]/) return 1
    if (owner ~ /(^|[[:space:]])class([[:space:]]|$)/) return 1
    if (owner ~ /(^|[[:space:]])interface[[:space:]]/ || owner ~ /(^|[[:space:]])type[[:space:]].*=[[:space:]]*\{$/) return !property(member)
    return 0
}

# Whether `member` is a property, as opposed to a method, accessor, or signature.
function property(member) {
    return member ~ /^[[:space:]]*((readonly|static)[[:space:]]+)*[A-Za-z_$][A-Za-z0-9_$]*:/ || member ~ /^[[:space:]]*(readonly[[:space:]]+)?\[[^]]*\]:/
}
