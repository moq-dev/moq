#!/usr/bin/env python3
"""Run every Rust source ratchet in one tree walk.

Each ratchet holds a file's count of something the rules forbid to its list beside this script,
`sh/rs/<name>.allow`, as `ratchet` in sh/rs/spawn.py describes: more than the count fails, fewer
fails, and so does a row without a reason. sh/rs/spawn.py and sh/rs/interval.py define two of
them; the rest are here:

- `version-branch`: a comparison with, or a pattern on, a MoQ or QMux protocol version (a
  `Version::` or `Draft::` of `moq_net` or `qmux`, or a `"moq-lite-"` or `"moq-transport-"`
  string) or a call to `is_lite()`, outside the crates that implement them. Printing, passing,
  or listing a version is fine, and so is asking for a capability (`has_request_path()`).
- `error-branch`: a comparison with, or a pattern on, a variant of a type named `*Error`,
  `Self::` in that type's own impls included. Building an error is fine, and so is matching one
  to print it (a `Display` or `Debug` impl) or to convert it (a `From` or `TryFrom` impl whose
  target is an error, status, or code). `// scan:allow(error-branch, edge|wire|api|test): <reason>`
  on the line before one pure mapping function or expression exempts it, and fails once nothing
  there needs it.
- `tokio-sync`: a `tokio::sync` path or import, or a `select!`.
- `size-of`: a comparison of `size_of::<T>()` with a nonzero number. Zero, another type's size,
  and arithmetic on a count (`len * size_of::<T>()`) are fine.
- `host-time`: kio clock escapes outside the clock implementation. Tests on real sockets need them.
- `reqwest-client`: requests or client constructions without a response timeout.
- `pin-in-kio-wait`: a pin! inside a wait callback, recreated on each poll.

Branch, host-time and reqwest checks include binaries. Spawn, interval, tokio-sync and pin checks
apply only to libraries. Only the size check includes tests. The checks read text, not types: a
pattern on a variant imported by its bare name goes unseen, as does a version or size passed
through a variable.

Run from `just rs check`; `--write` rewrites the counts, keeping each listed file's reason.
"""

import argparse
import re
import sys
from bisect import bisect_right
from functools import cached_property
from pathlib import Path
from typing import NamedTuple

from interval import ALLOW as INTERVAL_ALLOW
from interval import HEADER as INTERVAL_HEADER
from interval import USE, imports
from interval import calls as interval_calls
from spawn import (
    ALLOW as SPAWN_ALLOW,
)
from spawn import (
    HEADER as SPAWN_HEADER,
)
from spawn import (
    JOIN_SET,
    LITERAL,
    SPAWN,
    code,
    is_library,
    non_test_files,
    ratchet,
    read_allow,
)


class Ratchet(NamedTuple):
    allow: Path
    header: str
    noun: str
    fix: str


def header(name: str, *lines: str) -> str:
    return "".join(
        f"# {line}\n"
        for line in (
            *lines,
            f"Each row is `<file> <count> <why it stays>`, which sh/rs/scan.py holds to its count ({name}).",
            "Remove one and lower its count. `python3 sh/rs/scan.py --write` rewrites the counts, keeping reasons.",
        )
    )


RATCHETS = {
    "spawn": Ratchet(
        SPAWN_ALLOW,
        SPAWN_HEADER,
        "raw tokio spawns",
        "run the work as a `kio::Tasks` child its owner polls, or spawn at a binary's edge",
    ),
    "interval": Ratchet(
        INTERVAL_ALLOW,
        INTERVAL_HEADER,
        "interval timers",
        "learn of the change through MoQ (a track, announcement, or session verdict), and ask before polling",
    ),
    "version-branch": Ratchet(
        Path("sh/rs/version-branch.allow"),
        header(
            "version-branch",
            "Protocol version branches left in non-test code outside moq-net, moq-wire*, and qmux.",
            "Other crates may report a version, never branch on it: ask moq-net for the capability.",
        ),
        "protocol version branches",
        "ask `moq_net::Version` for the capability instead of branching on the version",
    ),
    "error-branch": Ratchet(
        Path("sh/rs/error-branch.allow"),
        header(
            "error-branch",
            "Patterns on error variants left in non-test code. Errors are opaque failures: protocol and",
            "recovery control flow never branches on one. Every row is `debt:`, which predates this list:",
            "return a typed outcome, never add one. A boundary stays out of the list. A `From` or `TryFrom`",
            "impl to an error, status, or code is exempt, and a comment on the line before exempts",
            "one pure mapping function, `match`, `if let`, `let`, or `matches!`:",
            "`// scan:allow(error-branch, <kind>): <reason>`, whose kind is",
            "- `edge`: maps errors to an HTTP status, an FFI code, or another type's error.",
            "- `wire`: maps errors to or from the protocol's own codes.",
            "- `api`: reads the result of a foreign API, such as a full channel.",
            "- `test`: asserts on an error in a proof or fuzz target the scan can't tell is one.",
            "Any other kind, a missing reason, or an unused comment fails.",
        ),
        "error variant patterns",
        "treat the error as opaque, and return a typed outcome where the caller must tell cases apart; "
        "mark a real boundary with `// scan:allow(error-branch, edge|wire|api|test): <reason>`",
    ),
    "tokio-sync": Ratchet(
        Path("sh/rs/tokio-sync.allow"),
        header(
            "tokio-sync",
            "`tokio::sync` paths and `select!` left in library code, which waits and shares state through `kio`.",
            "Every row predates this list unless its reason says otherwise.",
        ),
        "`tokio::sync` or `select!` uses",
        "share state and wait through `kio`",
    ),
    "size-of": Ratchet(
        Path("sh/rs/size-of.allow"),
        header(
            "size-of",
            "Struct sizes compared with a number, tests included. A budget on our own type breaks unrelated",
            "changes, so only a layout someone else defines may be added.",
        ),
        "hardcoded `size_of` budgets",
        "compare with zero or another type's size, or drop the assertion",
    ),
    "host-time": Ratchet(
        Path("sh/rs/host-time.allow"),
        header(
            "host-time",
            "Calls to kio::clock::host_time() in non-test code outside kio's clock implementation.",
        ),
        "host-time calls",
        "use kio::clock::now() or a simulated clock unless the host boundary is essential",
    ),
    "reqwest-client": Ratchet(
        Path("sh/rs/reqwest-client.allow"),
        header(
            "reqwest-client",
            "Untimed reqwest clients and requests in non-test Rust code.",
            "Each client must have a request timeout, or a scoped allow comment must explain why its caller bounds it.",
        ),
        "untimed reqwest clients",
        "add `.timeout(...)` to bound stalled responses, or add a scoped allow comment with the caller's deadline",
    ),
    "pin-in-kio-wait": Ratchet(
        Path("sh/rs/pin-in-kio-wait.allow"),
        header(
            "pin-in-kio-wait",
            "pin! calls inside kio::wait or kio::wait_until closures.",
        ),
        "pin! calls inside kio waits",
        "poll the future outside the wait closure",
    ),
}

# Crates that implement the protocols, and so branch on their versions.
PROTOCOL = re.compile(r"rs/(?:moq-net|moq-wire[^/]*|qmux)/")

BRACKET = re.compile(r"[(\[{}\])]")
# Where a pattern starts, or the `match` whose arms do.
PATTERN = re.compile(r"\bmatches!\s*[(\[{]|\blet\b|\bmatch\b")
GUARD = re.compile(r"\bif\b")
COMMA, ARROW, ASSIGN, BODY = (re.compile(rf"{stop}|[(\[{{}}\])]") for stop in (",", "=>", "[=;]", "(?=[{;])"))
# What may stand between a comparison and the operand it compares.
WRAPPED = r"(?:[&*(]|\b(?:Some|Ok|Err)\s*\()"
COMPARED_AFTER = re.compile(rf"[!=]=\s*(?:{WRAPPED}\s*)*$")
COMPARED_BEFORE = re.compile(r"[\s)]*[!=]=")


def until(text: str, start: int, stop: re.Pattern) -> int:
    """Where `stop` first matches outside brackets opened since `start`, else the bracket closing
    the one `start` is in, else the end."""
    depth, at = 0, start
    while found := (stop if depth == 0 else BRACKET).search(text, at):
        at = found.end()
        char = found.group()
        if char and char in "([{":
            depth += 1
        elif char and char in ")]}":
            if depth == 0:
                return found.start()
            depth -= 1
        elif depth == 0:
            return found.start()
    return len(text)


def patterns(text: str):
    """The span of each refutable pattern in `text`, guards excluded: a `let`, a `matches!`, or a
    `match` arm."""
    for found in PATTERN.finditer(text):
        spans = []
        if found.group() == "let":
            spans.append((found.end(), until(text, found.end(), ASSIGN)))
        elif found.group() != "match":
            start = until(text, found.end(), COMMA) + 1
            spans.append((start, until(text, start, COMMA)))
        else:
            at = until(text, found.end(), BODY) + 1
            while text.startswith("=>", end := until(text, at, ARROW)):
                spans.append((at, end))
                body = re.compile(r"\s*").match(text, end + 2).end()
                if text.startswith("{", body):
                    at = until(text, body + 1, BRACKET) + 1
                    at = re.compile(r"\s*,?").match(text, at).end()
                else:
                    at = until(text, body, COMMA)
                    if not text.startswith(",", at):
                        break
                    at += 1
        for start, end in spans:
            guard = GUARD.search(text, start, end)
            yield start, guard.start() if guard else end


class Branches:
    """The patterns and comparisons of one file's code, which tell a branch from other uses."""

    def __init__(self, text: str):
        self.text = text

    @cached_property
    def spans(self) -> list[tuple[int, int]]:
        return sorted(patterns(self.text))

    @cached_property
    def starts(self) -> list[int]:
        return [start for start, _ in self.spans]

    def on(self, start: int, end: int) -> bool:
        """Whether the value written at `start..end` is matched or compared."""
        # Patterns never overlap: a nested one sits in an arm's body or a guard.
        at = bisect_right(self.starts, start) - 1
        if at >= 0 and start < self.spans[at][1]:
            return True
        if COMPARED_AFTER.search(self.text, max(0, start - 64), start):
            return True
        if self.text.startswith("(", end):
            end = until(self.text, end + 1, BRACKET) + 1
        return COMPARED_BEFORE.match(self.text, end) is not None


VERSION_STRING = re.compile(r"b?r?#*\"(?:moq-lite|moq-transport)-")
VERSION_PREFIX = re.compile(r"\bstarts_with\s*\(\s*$")
VERSION_PATH = re.compile(r"(?<![\w:])((?:::\s*)?(?:\w+\s*::\s*)+)[A-Z]\w*")
VERSION_FAMILY = re.compile(r"\.\s*is_lite\s*\(|\bVersion\s*::\s*is_lite\b")
VERSION_TYPES = {"Version", "Draft"}
VERSION_CRATES = {"moq_net", "qmux"}

HOST_TIME = re.compile(r"\bclock\s*::\s*host_time\s*\(")
# A call's generic arguments, whose own `->` closes nothing.
TURBOFISH = r"(?:::\s*<[^{}]*?(?<!-)>\s*)?"
# A name used on its own: not the end of a path, a method, or a definition.
BARE = r"(?<![\w.:])(?<!fn )"
REQWEST_METHOD = re.compile(rf"\s*\.\s*(\w+)\s*{TURBOFISH}\(")
REQWEST_ALLOW = re.compile(r"//\s*scan:allow\(reqwest-client\):\s*(\S.*)")
PIN = re.compile(r"\bpin\s*!\s*[(\[{]")
KIO_WAITS = ("wait", "wait_until")
ATTRIBUTE = re.compile(r"#\s*\[")
SPACE = re.compile(r"\s*")


class MarkerError(ValueError):
    """A `scan:allow` marker that is malformed, too broad, or unused."""


def marker_target(text: str, whole: str, at: int) -> int:
    """Where the code a marker ending at `at` covers starts, past any attributes on it. `whole` is
    `text` with its test-only items, which a marker never covers or reaches past."""
    at = SPACE.match(whole, at).end()
    while attribute := ATTRIBUTE.match(whole, at):
        at = SPACE.match(whole, until(whole, attribute.end(), BRACKET) + 1).end()
    if text[at : at + 1] != whole[at : at + 1]:
        raise MarkerError("is unused: test code needs none")
    return at


def imported(text: str, crate: str, names: tuple[str, ...]) -> dict[str, list[str]]:
    """What `text` calls `crate` itself (under "") and each of its `names`, globs and renames included."""
    found: dict[str, list[str]] = {name: [] for name in ("", *names)}
    for tree in USE.findall(text):
        for path, name in imports(tree):
            if path == (crate,):
                found[""].append(name)
            elif path == (crate, "*"):
                for each in names:
                    found[each].append(each)
            elif path[:1] == (crate,) and len(path) == 2 and path[1] in names:
                found[path[1]].append(name)
    return found


def spelled(crate: str, name: str, names: dict[str, list[str]]) -> str:
    """A pattern for every way a file with `imported` `names` can write `crate::name`."""
    crates = "".join(rf"|{BARE}{alias}" for alias in names[""])
    return rf"(?:(?:\b{crate}{crates})\s*::\s*{name}\b" + "".join(rf"|{BARE}{alias}\b" for alias in names[name]) + ")"


def host_time(text: str) -> int:
    # `clock` may be imported, or inherited via `use super::*`.
    count = len(HOST_TIME.findall(text))
    for tree in USE.findall(text):
        for path, name in imports(tree):
            if path == ("kio", "clock", "host_time"):
                count += len(re.findall(rf"(?<![\w.:]){name}\s*\(", text))
    return count


def timed_builder(text: str, start: int) -> bool:
    """Only methods on this builder count, up to build(), skipping nested arguments."""
    at = until(text, start, BRACKET) + 1
    while method := REQWEST_METHOD.match(text, at):
        if method[1] == "timeout":
            return True
        if method[1] == "build":
            break
        at = until(text, method.end(), BRACKET) + 1
    return False


def reqwest_clients(text: str, raw: str) -> int:
    """Count untimed calls. A marker covers one constructor in the statement after it."""
    names = imported(text, "reqwest", ("Client", "ClientBuilder", "get"))
    client, builder, get = (spelled("reqwest", name, names) for name in ("Client", "ClientBuilder", "get"))
    constructor = re.compile(
        rf"{client}\s*::\s*(?:new|default|(?P<builder>builder))\s*\("
        rf"|(?P<type>{builder}|\bClientBuilder)\s*::\s*(?:new|default)\s*\(|{get}\s*{TURBOFISH}\("
    )
    hits = {
        found.start()
        for found in constructor.finditer(text)
        if not ((found["builder"] or found["type"]) and timed_builder(text, found.end()))
    }
    if "scan:allow(reqwest-client" in raw:
        whole = code(raw)
        for comment in LITERAL.finditer(raw):
            if not comment.group().startswith("//") or "scan:allow(reqwest-client" not in comment.group():
                continue
            line = raw.count("\n", 0, comment.start()) + 1
            if not REQWEST_ALLOW.fullmatch(comment.group()):
                raise MarkerError(f"line {line}: scan:allow(reqwest-client) needs a reason")
            try:
                at = marker_target(text, whole, comment.end())
            except MarkerError as err:
                raise MarkerError(f"line {line}: scan:allow(reqwest-client) {err}") from None
            found = constructor.search(text, at, until(text, at, SEMICOLON))
            if not found or found.start() not in hits or not same_statement(text, at, found.start()):
                raise MarkerError(f"line {line}: scan:allow(reqwest-client) is unused")
            hits.remove(found.start())
    return len(hits)


def same_statement(text: str, start: int, end: int) -> bool:
    """Whether `end` is on the line at `start`, or on a later one without entering a block or
    passing to the next field, arm, or argument."""
    between = text[start:end]
    return "\n" not in between or ("{" not in between and until(text, start, COMMA) >= end)


def pin_in_kio_wait(text: str) -> int:
    names = imported(text, "kio", KIO_WAITS)
    wait = re.compile(rf"(?:{'|'.join(spelled('kio', name, names) for name in KIO_WAITS)})\s*{TURBOFISH}\(")
    count = 0
    end = 0
    for found in wait.finditer(text):
        if found.start() >= end:
            end = until(text, found.end(), BRACKET)
            count += len(PIN.findall(text, found.end(), end))
    return count


def version_branches(text: str, raw: str, branches: Branches) -> int:
    """How often `text` (code without its tests, blanked from `raw`) branches on a version."""
    count = len(VERSION_FAMILY.findall(text)) if "is_lite" in text else 0
    for found in LITERAL.finditer(raw if '"moq-' in raw else ""):
        if not VERSION_STRING.match(found.group()):
            continue
        # `code` keeps the `b` of a plain byte string.
        start = found.start() - text.startswith("b", found.start() - 1)
        if VERSION_PREFIX.search(text, max(0, start - 64), start) or branches.on(start, found.end()):
            count += 1
    # A `Version` that is neither imported from nor spelled through a protocol crate is another
    # protocol's, such as HTTP's or QUIC's.
    if not any(name in text for name in VERSION_TYPES):
        return count
    names = {name: path for tree in USE.findall(text) for path, name in imports(tree)}
    for found in VERSION_PATH.finditer(text):
        path = tuple(re.findall(r"\w+", found[1]))
        path = names.get(path[0], path[:1]) + path[1:]
        if path[-1] in VERSION_TYPES and VERSION_CRATES & set(path) and branches.on(found.start(), found.end()):
            count += 1
    return count


ERROR = re.compile(r"Error\s*::\s*([A-Z]\w*)")
# The rest of the path before an `ERROR`, which is slow to look for from the front.
PREFIX = re.compile(r"(?:::\s*)?(?:\w+\s*::\s*)*\w*$")
SELF = re.compile(r"\bSelf\s*::\s*[A-Z]\w*")
IMPL = re.compile(r"\bimpl\b([^{;]*)\{")
OWN = re.compile(r"(?:^|\bfor\b|[>\s])\s*(?:\w+\s*::\s*)*\w*Error\s*(?:<[^{]*>)?\s*(?:\bwhere\b.*)?$", re.S)
PRINT = re.compile(r"\b(?:Display|Debug)\s+for\b")
# A conversion to an error, an HTTP or FFI status, or a wire code. The source type doesn't count: a
# `From<Error> for bool` is a predicate.
CONVERSION = re.compile(
    r"\b(?:Try)?From\s*<.*>\s*for\s+(?:::\s*)?(?:\w+\s*::\s*)*\w*(?:Error|Status|Code)\s*(?:<.*>)?\s*(?:\bwhere\b.*)?$",
    re.S,
)
HELPER = re.compile(r"\bfn\s+(?!(?:try_)?from\b)")
MARKER = re.compile(r"//\s*scan:allow\(error-branch,\s*(\w+)\):(.*)")
MARKER_KINDS = ("edge", "wire", "api", "test")
FUNCTION = re.compile(r"(?:(?:pub(?:\s*\([^)]*\))?|async|unsafe|const|default)\s+)*fn\b")
EXPRESSION = re.compile(r"(matches!\s*[(\[{])|(match|if(?=\s+let)|let)\b")
# What a pure mapping function never does: wait, return early on an error, loop, lock, use a
# channel, or change what it is given.
IMPURE = re.compile(
    r"\basync\b|\.\s*await\b|\?|\bready!|\b(?:loop|while|for)\b|&\s*(?:'\w+\s+)?mut\b"
    r"|\.\s*(?:lock|borrow_mut|try_send|try_push|try_recv|recv_timeout|take)\s*\("
)
BLOCK = re.compile(r"(?:pub(?:\s*\([^)]*\))?\s+)?(?:unsafe\s+)?(?:impl|mod|trait|extern|macro_rules)\b")
SEMICOLON = re.compile(r"[;(\[{}\])]")


def marked_scope(text: str, at: int) -> tuple[int, int]:
    """The one pure mapping function at `at`, or the first expression on its line, which a marker
    before it covers."""
    if FUNCTION.match(text, at):
        start = until(text, at, BODY)
        if not text.startswith("{", start):
            raise MarkerError("covers a function without a body")
        end = until(text, start + 1, BRACKET)
        if IMPURE.search(text, at, end):
            raise MarkerError("covers a function that does more than map; move it to the expression inside")
        return at, end
    line = text.find("\n", at)
    found = EXPRESSION.search(text, at, line if line >= 0 else len(text))
    if not found or BLOCK.match(text, at):
        raise MarkerError("must sit right before one pure mapping function, `match`, `if let`, `let`, or `matches!`")
    at = found.start()
    if found[1]:
        return at, until(text, found.end(), BRACKET)
    if found[2] == "match":
        return at, until(text, until(text, found.end(), BODY) + 1, BRACKET)
    if found[2] == "if":
        # The condition alone: its body is other code. The pattern may hold braces of its own.
        return at, until(text, until(text, found.end(), ASSIGN), BODY)
    # An attribute, which ends in `]`, can only precede a statement.
    if text[:at].rstrip()[-1:] in ("", ";", "{", "}", "]"):
        return at, until(text, at, SEMICOLON)
    # A `let` within a condition has no `;` of its own.
    return at, until(text, at, ASSIGN)


def marked(raw: str, text: str, hits: list[tuple[int, int]]) -> list[tuple[int, int]]:
    """The scopes that the `scan:allow` markers in `raw` exempt, each holding one of `hits`."""
    if "scan:allow" not in raw:
        return []
    scopes, problems = [], []
    # `text` without its test-only items blanked, to tell a marker inside one.
    whole = code(raw)
    for comment in LITERAL.finditer(raw):
        if not comment.group().startswith("//") or "scan:allow(error-branch" not in comment.group():
            continue
        try:
            found = MARKER.fullmatch(comment.group().rstrip())
            if not found:
                raise MarkerError("must read `// scan:allow(error-branch, edge|wire|api|test): <reason>`")
            if found[1] not in MARKER_KINDS:
                raise MarkerError(f"kind `{found[1]}` is not one of {', '.join(MARKER_KINDS)}; debt stays in the list")
            if not found[2].strip():
                raise MarkerError("needs a reason")
            start, end = marked_scope(text, marker_target(text, whole, comment.end()))
            if not any(start <= hit < end for hit, _ in hits):
                raise MarkerError("is unused: nothing it covers branches on an error variant")
            scopes.append((start, end))
        except MarkerError as err:
            problems.append(f"line {raw.count(chr(10), 0, comment.start()) + 1}: scan:allow {err}")
    if problems:
        raise MarkerError("\n".join(problems))
    return scopes


def error_branches(text: str, branches: Branches, raw: str) -> int:
    """How often `text` (code without its tests, blanked from `raw`) branches on an error variant."""
    own, exempt = [], []
    for found in IMPL.finditer(text) if "Error" in text else ():
        span = found.end(), until(text, found.end(), BRACKET)
        if OWN.search(found[1]):
            own.append(span)
            if PRINT.search(found[1]):
                exempt.append(span)
        if CONVERSION.search(found[1]) and not HELPER.search(text, *span):
            exempt.append(span)

    def within(at: int, spans: list[tuple[int, int]]) -> bool:
        return any(start <= at < end for start, end in spans)

    # An all-caps name is a constant, such as a message's `RequestError::ID`.
    variants = [
        (PREFIX.search(text, max(0, found.start() - 128), found.start()).start(), found.end())
        for found in ERROR.finditer(text)
        if not found[1].isupper()
    ]
    for start, end in own:
        variants += [found.span() for found in SELF.finditer(text, start, end)]
    hits = [span for span in variants if branches.on(*span) and not within(span[0], exempt)]
    scopes = marked(raw, text, hits)
    return sum(not within(start, scopes) for start, _ in hits)


TOKIO_SYNC = re.compile(r"\btokio\s*::\s*sync\b")
SELECT = re.compile(r"\bselect!")


def tokio_sync(text: str) -> int:
    """How many imports and paths of `tokio::sync`, and `select!`s, `text` has."""
    if "tokio" not in text and "select!" not in text:
        return 0
    uses = sum(path[:2] == ("tokio", "sync") for tree in USE.findall(text) for path, _ in imports(tree))
    return uses + len(TOKIO_SYNC.findall(USE.sub("", text))) + len(SELECT.findall(text))


# A nonzero number, or arithmetic on numbers alone.
NUMBER = r"(?!0[\d_]*(?:[ui]\w+)?\b(?!\s*[*+/-]))\d\w*(?:\s*(?:[*+/-]|<<)\s*\d\w*)*"
CAST = r"(?:\s+as\s+\w+)?"
SIZE = r"(?:\w+\s*::\s*)*size_of(?:_val)?\s*(?:::\s*<[^{}]*?>\s*\(\s*\)|\([^(){};]*\))" + CAST
ENDS = r"(?=\s*(?:[,;)}{&|]|$))"
BUDGET = re.compile(
    # `size_of::<T>() <= 64`, not `len * size_of::<T>() <= 64`.
    rf"(?:(?<=[^\s*/+-])|(?<=^))\s*(?<![\w:])(?:{SIZE}\s*(?:<=|<|==)\s*{NUMBER}{ENDS}"
    # `64 >= size_of::<T>()`, not `64 >= size_of::<T>() * len`.
    rf"|(?<![\w.]){NUMBER}\s*(?:>=|>|==)\s*{SIZE}{ENDS})"
    rf"|\b\w*assert_eq!\s*\(\s*(?:{SIZE}\s*,\s*{NUMBER}|{NUMBER}\s*,\s*{SIZE}){ENDS}"
)


# A name for a type's size, which reads as the size itself.
NAMED = re.compile(rf"\blet\s+(\w+)\s*(?::\s*\w+\s*)?=\s*{SIZE}\s*;")


def size_budgets(text: str) -> int:
    """How often `text` (code) compares a type's size with a nonzero number."""
    for found in reversed(list(NAMED.finditer(text))):
        # The name lasts until its block ends. A field or method of the same name is another value.
        end = until(text, found.end(), BRACKET)
        block = re.sub(rf"(?<![\w.]){found[1]}\b", "size_of::<()>()", text[found.end() : end])
        text = text[: found.end()] + block + text[end:]
    return len(BUDGET.findall(text))


def counts(root: Path) -> dict[str, dict[str, int]]:
    """Each ratchet's count for every file that has one."""
    found: dict[str, dict[str, int]] = {name: {} for name in RATCHETS}

    def add(name: str, rel: Path, count: int):
        if count:
            found[name][rel.as_posix()] = count

    problems = []
    for rel, text in non_test_files(root, None):
        raw = (root / rel).read_text(errors="replace")
        if is_library(root, rel):
            spawns = {match.end() for match in SPAWN.finditer(text)} if "spawn" in text else set()
            if "JoinSet" in text:
                spawns |= {match.end() for match in JOIN_SET.finditer(text)}
            add("spawn", rel, len(spawns))
            add("interval", rel, interval_calls(text))
            add("tokio-sync", rel, tokio_sync(text))
            if "pin" in text:
                add("pin-in-kio-wait", rel, pin_in_kio_wait(text))
        if "host_time" in text and rel.parts[:4] != ("rs", "kio", "src", "clock"):
            add("host-time", rel, host_time(text))
        branches = Branches(text)
        try:
            add("error-branch", rel, error_branches(text, branches, raw))
            if "reqwest" in raw or "ClientBuilder" in text:
                add("reqwest-client", rel, reqwest_clients(text, raw))
        except MarkerError as err:
            problems += [f"error: {rel}: {line}" for line in str(err).splitlines()]
        if not PROTOCOL.match(rel.as_posix()):
            add("version-branch", rel, version_branches(text, raw, branches))
    if problems:
        raise SystemExit("\n".join(problems))
    for path in sorted(root.glob("rs/**/*.rs")):
        rel = path.relative_to(root)
        if "target" in rel.parts:
            continue
        raw = path.read_text(errors="replace")
        if "size_of" in raw:
            add("size-of", rel, size_budgets(code(raw)))
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[2])
    parser.add_argument("--write", action="store_true", help="rewrite the lists to the current counts")
    args = parser.parse_args()
    found = counts(args.root)
    status = 0
    error_allow = args.root / RATCHETS["error-branch"].allow
    if error_allow.is_file():
        for file, entry in read_allow(error_allow).items():
            if entry.reason and not entry.reason.startswith("debt:"):
                print(
                    f"error: {error_allow.name}: {file}: only `debt:` is listed; mark the rest inline", file=sys.stderr
                )
                status = 1
    for name, rule in RATCHETS.items():
        current = found[name]
        status |= ratchet(
            name,
            rule.allow,
            rule.header,
            lambda _, current=current: current,
            rule.noun,
            rule.fix,
            current=current,
            root=args.root,
            write=args.write,
        )
    return status


if __name__ == "__main__":
    sys.exit(main())
