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
# in a zod object. A new overload of a function the baseline declares in the same
# namespace breaks, since `Parameters` and `ReturnType` read the last one. Every
# other added line breaks, such as a required property of an interface or a field
# of a C struct. For JS, a removed line whose replacement only appends optional
# parameters to the same function, method, or constructor reads as unchanged.
/^(@@|\\)/ { next }
{ lines[++n] = $0 }
END {
    if (lang == "js") pair_extensions()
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

# Replace each removed line whose paired added line only appends optional parameters with that
# added line, unchanged. A run of removed lines pairs in order with an equally long run of added
# lines right after it.
function pair_extensions(   i, j, k, removed, added, gone, kept, m) {
    i = 1
    while (i <= n) {
        for (j = i; j <= n && substr(lines[j], 1, 1) == "-"; j++);
        removed = j - i
        for (added = 0; j + added <= n && substr(lines[j + added], 1, 1) == "+"; added++);
        if (removed && removed == added)
            for (k = 0; k < removed; k++)
                if (extends(substr(lines[i + k], 2), substr(lines[j + k], 2))) {
                    gone[i + k] = 1
                    lines[j + k] = " " substr(lines[j + k], 2)
                }
        i = j + added > i ? j + added : i + 1
    }
    for (i = 1; i <= n; i++) if (!(i in gone)) kept[++m] = lines[i]
    for (n = 0; n < m; ) { n++; lines[n] = kept[n] }
}

# Whether the signature `new` is `old` with only optional parameters appended.
function extends(old, new,   head, params, tail, extra) {
    if (!signature(old)) return 0
    head = sig_head; params = sig_params; tail = sig_tail
    if (!signature(new) || sig_head != head || sig_tail != tail) return 0
    if (head !~ /^[[:space:]]*(((export|declare|static|public|protected|private|abstract|async|function)[[:space:]]+)*[A-Za-z_$][A-Za-z0-9_$]*(<.*>)?\??)$/) return 0
    if (params ~ /^[[:space:]]*$/) extra = sig_params
    else if (index(sig_params, params ",") == 1) extra = substr(sig_params, length(params) + 2)
    else return 0
    return optional_params(extra)
}

# Split `line` into `sig_head`, the parameter list `sig_params` inside its first balanced
# parentheses, and `sig_tail` after them. False when it has none.
function signature(line,   i, c, d) {
    if (!(i = index(line, "("))) return 0
    sig_head = substr(line, 1, i - 1)
    for (d = 0; i <= length(line); i++) {
        c = substr(line, i, 1)
        if (c == "(") d++
        else if (c == ")" && !--d) break
    }
    if (d) return 0
    sig_params = substr(line, length(sig_head) + 2, i - length(sig_head) - 2)
    sig_tail = substr(line, i + 1)
    return 1
}

# Whether every top-level comma-separated parameter in `list` is optional (`name?: T`).
function optional_params(list,   i, c, d, start) {
    if (list ~ /^[[:space:]]*$/) return 0
    list = list ","
    for (i = start = 1; i <= length(list); i++) {
        c = substr(list, i, 1)
        if (c ~ /[[({<]/) d++
        else if (c ~ /[])}]/ || (c == ">" && substr(list, i - 1, 1) != "=")) d--
        else if (c == "," && !d) {
            if (substr(list, start, i - start) !~ /^[[:space:]]*[A-Za-z_$][A-Za-z0-9_$]*\?:/) return 0
            start = i + 1
        }
    }
    return 1
}
