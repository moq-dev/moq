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
# in a zod object. A new overload of a JS function the baseline declares in the
# same namespace breaks, since `Parameters` and `ReturnType` read the last one. For
# FFI, a method of a UniFFI object adds, since no one implements its bindings by
# hand, other than one UniFFI derives from a Rust trait (`eq`, `hash`, `to_string`,
# ...), which becomes a protocol conformance or dunder method in the bindings. A
# foreign trait's method breaks, since users implement it: UniFFI declares it pure
# `virtual`, a bare `virtual` line plus one ending `= 0;`. Every other added line
# breaks, such as a required property of an interface or a C struct field, function
# pointers included.
/^(@@|\\)/ { next }
{ lines[++n] = $0 }
END {
    # First the functions the baseline declares, each keyed by its enclosing declarations and name.
    for (i = 1; i <= n; i++) {
        if (!enter(i)) continue
        if ((name = function_name(line)) != "") {
            key[i] = path() SUBSEP name
            if (mark != "+") declared[key[i]] = 1
        }
        push()
    }
    depth = 0
    for (i = 1; i <= n; i++) {
        if (substr(lines[i], 1, 1) == "-") exit 0
        if (!enter(i)) continue
        # A closing bracket ends the added line it lines up with, such as an optional property's inline object type.
        closes = sibling == "+" && line ~ /^[[:space:]]*[]})]/
        if (mark == "+" && (!depth || parent[depth] == " ") && !closes) {
            if (i in key && key[i] in declared) exit 0
            if (depth && !adds(text[depth], line)) exit 0
        }
        push()
    }
    exit 1
}

# Read line `i` into `mark` and `line`, and close the declarations it is not inside, noting in
# `sibling` the mark of one it lines up with. False for a blank line.
function enter(i) {
    mark = substr(lines[i], 1, 1)
    line = substr(lines[i], 2)
    if (line ~ /^[[:space:]]*$/) return 0
    match(line, /^[[:space:]]*/)
    width = RLENGTH
    sibling = ""
    while (depth && indent[depth] >= width) { if (indent[depth] == width) sibling = parent[depth]; depth-- }
    return 1
}

# Open the line `enter` read as a declaration that later lines may sit inside.
function push() {
    indent[++depth] = width
    parent[depth] = mark
    text[depth] = line
}

# The declarations enclosing the line `enter` read, as one key.
function path(   j, joined) {
    for (j = 1; j <= depth; j++) joined = joined SUBSEP text[j]
    return joined
}

# Whether `member`, added inside the unchanged declaration `owner`, only adds.
function adds(owner, member) {
    if (member ~ /^[[:space:]]*(readonly[[:space:]]+)?[A-Za-z_$][A-Za-z0-9_$]*\?:/) return 1
    # A whole C++ method declaration, unlike a `(*` field, a field whose type or attribute has a
    # call, a pure virtual `= 0;` one, or one derived from a Rust trait.
    if (lang == "ffi") return member ~ /^[^=(]*[A-Za-z0-9_]\(.*\)[[:space:]]*(const[[:space:]]*)?;[[:space:]]*$/ &&
        member !~ /\([[:space:]]*\*|[[:space:]](eq|ne|hash|cmp|to_string|to_debug_string)\(/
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
