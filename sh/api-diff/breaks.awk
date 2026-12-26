# Exits 0 when a full-context diff on stdin breaks its baseline, 1 when it only adds.
#
# usage: awk -v lang=js|ffi -f breaks.awk
#
# A removed line breaks, which includes a changed one, such as a narrowed type or a
# rename. A line's declaration is the nearest line above it indented less, so an
# added line inside a declaration the baseline has is judged by that declaration;
# a whole new declaration only adds. Inside an existing declaration, an optional
# TypeScript property or method (`name?: T`, `name?(): T`) adds, since no caller must pass it. For JS, so
# does a new declaration in a namespace, a new function-valued property or method on an exported `const`
# object literal (`export const X: { ... }`, leaving literal-valued enum objects like `MissedTickBehavior`
# guarded against union widening), a new member of a class other than an
# abstract one, which every subclass must implement, and a zod `ZodOptional` field
# in a zod object. A new overload of a JS function the baseline declares in the
# same namespace breaks, since `Parameters` and `ReturnType` read the last one. For
# FFI, a method of a UniFFI object adds, since no one implements its bindings by
# hand, other than one UniFFI derives from a Rust trait (`eq`, `hash`, `to_string`,
# ...), which becomes a protocol conformance or dunder method in the bindings. A
# foreign trait's method breaks, since users implement it: UniFFI declares it pure
# `virtual`, a bare `virtual` line plus one ending `= 0;`. Every other added line
# breaks, such as a required property of an interface or a C struct field, function
# pointers included. For JS, a removed line whose replacement only appends optional
# parameters to the same function, method, or constructor reads as unchanged, as does
# one that adds union members to a parameter's type, unless it is an interface's, an
# object type's, or an abstract one, whose implementers would receive them; like a
# new class member, this accepts that `Parameters` widens and that a subclass override
# with its own extra parameter may clash. In the same places, so does one that
# intersects a parameter's `Pick` of literal keys with an object of optional
# properties outside those keys. Likewise a `readonly` property replaced by a
# getter of the same type reads as unchanged, so a new setter beside it only adds,
# accepting that a subclass redeclaring the property as a field no longer compiles.
/^(@@|\\)/ { next }
{ lines[++n] = $0 }
END {
    if (lang == "js") pair_extensions()
    if (lang == "ffi") {
        records("+")
        records("-")
    }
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

# UniFFI emits records in dependency order. A new use can move a whole record
# earlier in namespace moq. Match only identical plain records in that scope.
# Walk each side separately since a new declaration can share the old one's
# closing brace in the diff.
function records(side,   i, j, prefix, body, scope, start, record) {
    for (i = 1; i <= n; i++) {
        prefix = substr(lines[i], 1, 1)
        if (prefix != side && prefix != " ") continue
        body = substr(lines[i], 2)
        if (body == "namespace moq {") scope = 1
        else if (!scope) continue
        else if (body ~ /^#/) scope = 0  # Stop guessing namespace depth across conditional compilation.
        else if (body ~ /^namespace /) scope++
        else if (body == "}") scope--
        if (scope == 1 && prefix == side && body ~ /^struct [a-zA-Z0-9_]+ \{$/) {
            start = i
            record = body
        } else if (start && body ~ /^ +[^{}]+;$/) {
            record = record "\n" body
        } else {
            if (start && body == "};") {
                if (side == "+") added[record] = 1
                else if (record in added) {
                    for (j = start; j <= i; j++) if (substr(lines[j], 1, 1) == "-") lines[j] = ""
                    delete added[record]
                }
            }
            start = 0
        }
    }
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
    if (member ~ /^[[:space:]]*(readonly[[:space:]]+)?[A-Za-z_$][A-Za-z0-9_$]*\?[:(<]/) return 1
    if (lang == "ffi" && owner == "namespace uniffi {" && member ~ /^ +struct FfiConverter[A-Za-z0-9_]+;$/) return 1
    # A whole C++ method declaration, unlike a `(*` field, a field whose type or attribute has a
    # call, a pure virtual `= 0;` one, or one derived from a Rust trait.
    if (lang == "ffi") return member ~ /^[^=(]*[A-Za-z0-9_]\(.*\)[[:space:]]*(const[[:space:]]*)?;[[:space:]]*$/ &&
        member !~ /\([[:space:]]*\*|[[:space:]](eq|ne|hash|cmp|to_string|to_debug_string)\(/
    if (lang != "js") return 0
    if (owner ~ /(^|[[:space:]])namespace[[:space:]]/) return 1
    if (owner ~ /^[[:space:]]*(export[[:space:]]+)?(declare[[:space:]]+)?const[[:space:]]+[A-Za-z_$][A-Za-z0-9_$]*:[[:space:]]*\{$/)
        return member ~ /^[[:space:]]*(readonly[[:space:]]+)?[A-Za-z_$][A-Za-z0-9_$]*([[:space:]]*(<[^>]*>)?\(.*\)[[:space:]]*:|[[:space:]]*:[[:space:]]*(<[^>]*>)?\((.*=>|[A-Za-z_$][A-Za-z0-9_$]*\??:[[:space:]]*\{$))/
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

# Blank each removed line that an added line in the same changed run only extends, and mark that
# added line unchanged. `enter` skips the blank line.
function pair_extensions(   i, j, k, end, paired, old, new) {
    for (i = 1; i <= n; i = end > i ? end : i + 1) {
        for (j = i; j <= n && substr(lines[j], 1, 1) == "-"; j++);
        for (end = j; end <= n && substr(lines[end], 1, 1) == "+"; end++);
        for (k = i; k < j; k++)
            for (paired = j; paired < end; paired++) {
                if (substr(lines[paired], 1, 1) != "+") continue
                old = substr(lines[k], 2)
                new = fold(paired, end)
                if (extends(old, new, widenable(k)) || accessor(old, new)) {
                    lines[k] = ""
                    lines[paired] = " " new
                    while (fold_end > paired) lines[fold_end--] = ""
                    break
                }
            }
    }
}

# The added line `i`, joined through `fold_end` with the object of one-line properties its
# intersection opens, or alone when the added run ending before `end` does not close one.
function fold(i, end,   j, line, member) {
    fold_end = i
    line = substr(lines[i], 2)
    if (line !~ / & \{$/) return line
    for (j = i + 1; j < end; j++) {
        member = substr(lines[j], 2)
        sub(/^[[:space:]]+/, "", member)
        if (member ~ /^}/) {
            fold_end = j
            return line " " member
        }
        if (member !~ /^[^{}]*;$/) break
        line = line " " member
    }
    return substr(lines[i], 2)
}

# Whether `new` is the `readonly` property `old` as a getter of the same type.
function accessor(old, new,   expected) {
    if (old !~ /^[[:space:]]*readonly[[:space:]]+[A-Za-z_$][A-Za-z0-9_$]*:[[:space:]]/) return 0
    expected = old
    sub(/readonly[[:space:]]+/, "get ", expected)
    sub(/:/, "():", expected)
    return new == expected
}

# Whether the removed line `k` may widen its parameters' unions: a function, or a concrete
# member of a class, whose callers pass the arguments rather than receive them.
function widenable(k,   j, width, owner) {
    if (lines[k] ~ /(^|[[:space:]])abstract[[:space:]]/) return 0
    match(substr(lines[k], 2), /^[[:space:]]*/)
    width = RLENGTH
    for (j = k - 1; j >= 1; j--) {
        if (substr(lines[j], 1, 1) == "+" || substr(lines[j], 2) ~ /^[[:space:]]*$/) continue
        match(substr(lines[j], 2), /^[[:space:]]*/)
        if (RLENGTH < width) { owner = substr(lines[j], 2); break }
    }
    return owner == "" || owner ~ /(^|[[:space:]])(namespace|class)([[:space:]]|$)/
}

# Whether every call the signature `old` accepts fits `new`: the same head and tail, each
# parameter unchanged or, when `widen`, a union with more members, then only optional ones.
function extends(old, new, widen,   head, params, tail, olds, news, count, i) {
    if (!signature(old)) return 0
    head = sig_head; params = sig_params; tail = sig_tail
    if (!signature(new) || sig_head != head || sig_tail != tail) return 0
    if (head !~ /^[[:space:]]*(((export|declare|static|public|protected|private|abstract|async|function)[[:space:]]+)*[A-Za-z_$][A-Za-z0-9_$]*(<.*>)?\??)$/) return 0
    count = split_top(params, olds, ",")
    if (split_top(sig_params, news, ",") < count) return 0
    for (i = 1; i <= count; i++)
        if (olds[i] != news[i] && !(widen && widens(olds[i], news[i]))) return 0
    for (; i in news; i++)
        if (news[i] !~ /^[A-Za-z_$][A-Za-z0-9_$]*\?:/) return 0
    return 1
}

# Whether the parameter `new` is `old` with members added to its type's top-level union, or
# with optional properties `intersects` allows. An unparenthesized function type fails, since
# its arrow's return type would read as that union.
function widens(old, new,   name, olds, news, have, count, i) {
    if (!match(old, /^[A-Za-z_$][A-Za-z0-9_$]*\??:/)) return 0
    name = substr(old, 1, RLENGTH)
    old = substr(old, RLENGTH + 1)
    if (substr(new, 1, RLENGTH) != name) return 0
    new = substr(new, RLENGTH + 1)
    if (intersects(old, new)) return 1
    if (split_top(old, olds, "=") > 1 || split_top(new, news, "=") > 1) return 0
    count = split_top(old, olds, "|")
    for (i = split_top(new, news, "|"); i; i--) have[news[i]] = 1
    for (i = 1; i <= count; i++) if (!(olds[i] in have)) return 0
    return 1
}

# Whether the type `new` is `old`, a `Pick` of literal keys, intersected with an object of only
# optional properties. One naming a picked key fails, since it could narrow that key's type.
function intersects(old, new,   head, name) {
    if (old !~ /^[[:space:]]*Pick<[A-Za-z_$][A-Za-z0-9_$.]*(<[^<>]*>)?, "[^"]*"( \| "[^"]*")*>$/) return 0
    head = old " & { "
    if (index(new, head) != 1) return 0
    new = substr(new, length(head) + 1)
    while (match(new, /^[A-Za-z_$][A-Za-z0-9_$]*\?: [^{};]*; /)) {
        name = substr(new, 1, index(new, "?") - 1)
        if (index(old, "\"" name "\"")) return 0
        new = substr(new, RLENGTH + 1)
    }
    return new == "}"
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

# Split `list` at each `sep` outside brackets into trimmed, nonempty `out[1..]`, returning the count.
function split_top(list, out, sep,   i, c, d, start, piece, count) {
    list = list sep
    for (i = start = 1; i <= length(list); i++) {
        c = substr(list, i, 1)
        if (c ~ /[[({<]/) d++
        else if (c ~ /[])}]/ || (c == ">" && substr(list, i - 1, 1) != "=")) d--
        else if (c == sep && !d) {
            piece = substr(list, start, i - start)
            gsub(/^[[:space:]]+|[[:space:]]+$/, "", piece)
            if (piece != "") out[++count] = piece
            start = i + 1
        }
    }
    return count
}
