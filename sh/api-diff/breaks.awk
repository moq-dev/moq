# Exits 0 when a full-context diff on stdin breaks its baseline, 1 when it only adds.
#
# usage: awk -v lang=js|ffi -f breaks.awk
#
# A removed line breaks, which includes a changed one, such as a narrowed type or a
# rename. A line's declaration is the nearest line above it indented less, so an
# added line inside a declaration the baseline has is judged by that declaration;
# a whole new declaration only adds. Inside an existing declaration, an optional
# TypeScript property (`name?: T`) adds, since no caller must pass it. For JS, so
# does a new declaration in a namespace, a new member of a class other than an
# abstract one, which every subclass must implement, and a zod `ZodOptional` field
# in a zod object. A new overload of a function the baseline declares breaks, since
# `Parameters` and `ReturnType` read the last one. Every other added line breaks,
# such as a required property of an interface or a field of a C struct.
/^(@@|\\)/ { next }
{
    lines[++n] = $0
    if (lang == "js" && $0 ~ /^[ -]/ && (name = function_name(substr($0, 2))) != "") declared[name] = 1
}
END {
    for (i = 1; i <= n; i++) {
        mark = substr(lines[i], 1, 1)
        line = substr(lines[i], 2)
        if (mark == "-") exit 0
        if (line ~ /^[[:space:]]*$/) continue
        match(line, /^[[:space:]]*/)
        width = RLENGTH
        sibling = ""
        while (depth && indent[depth] >= width) { if (indent[depth] == width) sibling = parent[depth]; depth-- }
        # A closing bracket ends the added line it lines up with, such as an optional property's inline object type.
        closes = sibling == "+" && line ~ /^[[:space:]]*[]})]/
        if (mark == "+" && (!depth || parent[depth] == " ") && !closes) {
            if ((name = function_name(line)) != "" && name in declared) exit 0
            if (depth && !adds(text[depth], line)) exit 0
        }
        indent[++depth] = width
        parent[depth] = mark
        text[depth] = line
    }
    exit 1
}

# Whether `member`, added inside the unchanged declaration `owner`, only adds.
function adds(owner, member) {
    if (member ~ /^[[:space:]]*(readonly[[:space:]]+)?[A-Za-z_$][A-Za-z0-9_$]*\?:/) return 1
    if (lang != "js") return 0
    if (owner ~ /(^|[[:space:]])namespace[[:space:]]/) return 1
    if (owner ~ /(^|[[:space:]])class([[:space:]]|$)/) return member !~ /(^|[[:space:]])abstract[[:space:]]/
    if (owner ~ /Zod(Mini)?Object<\{$/) return member ~ /^[[:space:]]*[A-Za-z_$][A-Za-z0-9_$]*:[[:space:]]*Zod(Mini)?Optional</
    return 0
}

# The name of the function `line` declares, or "".
function function_name(line) {
    if (lang != "js" || !match(line, /^[[:space:]]*(export[[:space:]]+)?(declare[[:space:]]+)?function[[:space:]]+[A-Za-z_$][A-Za-z0-9_$]*/)) return ""
    line = substr(line, RSTART, RLENGTH)
    sub(/.*function[[:space:]]+/, "", line)
    return line
}
