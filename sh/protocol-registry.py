#!/usr/bin/env python3
"""Compare draft registries and documented wire bounds with vectors/protocol."""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LITE = "drafts/draft-lcurley-moq-lite.md"
QMUX = "drafts/draft-lcurley-qmux-websocket.md"
INTEROP = "rs/moq-net/INTEROP.md"


def unique(pairs):
    result = {}
    for name, value in pairs:
        if name in result:
            raise ValueError(f"duplicate registry key {name}")
        result[name] = value
    return result


def table(text: str, heading: str) -> dict[str, int]:
    """Read the named section's one registry, including every data row."""
    section = re.split(rf"^#+ {re.escape(heading)}(?: \{{#[^}}]+\}})?$", text, flags=re.M)
    if len(section) != 2:
        raise ValueError(f"{LITE}: expected one {heading} section")
    body = re.split(r"^#+ ", section[1], maxsplit=1, flags=re.M)[0]
    tables = re.findall(r"(?:^[ \t]*\|.*\n?)+", body, re.M)
    if len(tables) != 1:
        raise ValueError(f"{LITE}: expected one {heading} table")
    rows = tables[0].splitlines()
    result: dict[str, int] = {}
    for row in rows[2:]:
        cells = row.strip().strip("|").split("|")
        if len(cells) < 3 or not re.fullmatch(r"`0x[0-9a-fA-F]+`", cells[0].strip()):
            raise ValueError(f"{LITE}: malformed {heading} row {row}")
        code = int(cells[0].strip().strip("`"), 16)
        name = re.sub(r"^\[([^]]+)\]\(#[^)]+\)$", r"\1", cells[1].strip().strip("`"))
        if name in result or code in result.values():
            raise ValueError(f"{LITE}: duplicate {heading} entry {name} ({code:#x})")
        result[name] = code
    return result


def check(root: Path) -> None:
    def load(name):
        return json.loads((root / f"vectors/protocol/{name}.json").read_text(), object_pairs_hook=unique)

    lite, lite08, ietf, qmux, loc = map(load, ("lite", "lite08", "ietf", "qmux", "loc"))
    # The draft specifies moq-lite-08 ahead of the code, which lite.json describes. What
    # lite08.json leaves out is the same in both.
    wip = lite | lite08
    draft = (root / LITE).read_text()
    for heading, key in [
        ("Session Error Codes", "sessionErrors"),
        ("Stream Error Codes", "streamErrors"),
        ("Bidirectional Streams", "bidi"),
        ("Unidirectional Streams", "uni"),
        ("SETUP", "setup"),
    ]:
        actual = table(draft, heading)
        expected = wip[key]
        for name in sorted(actual.keys() | expected.keys()):
            if actual.get(name) != expected.get(name):
                raise ValueError(f"{LITE}: {heading} {name}: got {actual.get(name)}, expected {expected.get(name)}")

    # These values appear in prose and wire diagrams, not in tables. Match their
    # context so an old changelog entry cannot satisfy a missing or edited bound.
    def require(path, text, *phrases):
        text = " ".join(text.split())
        for phrase in phrases:
            if phrase not in text:
                raise ValueError(f"{path}: expected {phrase!r}")

    latest = max(lite["versions"])
    legacy = lite["legacyBidi"]
    base = lite["versions"][latest] - int(latest.split("_")[1])
    require(
        LITE,
        draft,
        f"`{wip['alpn']}` for this draft",
        f"`CLIENT_SETUP` (`{legacy['ClientCompat']:#x}`)",
        f"`SERVER_SETUP` (`{legacy['ServerCompat']:#x}`)",
        f"version codes `{base:#x} + draft_num`",
        f"`Message Length <= {lite['limits']['MAX_MESSAGE_SIZE']:,}` bytes",
        f"Reason Phrase (s), ; <= {lite['limits']['MAX_REASON']:,} bytes",
        f"New Session URI (s), ; <= {lite['limits']['MAX_URI']:,} bytes",
    )
    # QMux's WebSocket binding delegates the parameter table to the IETF draft.
    ws = (root / QMUX).read_text()
    latest, records, bare = qmux["alpns"]
    require(
        QMUX,
        ws,
        f"`{latest}` for draft-ietf-quic-{latest}",
        f"draft-ietf-quic-{records} and later",
        f"without a Record layer (such as draft-ietf-quic-{bare})",
        f"`max_record_size` (default and minimum {qmux['limits']['DEFAULT_MAX_RECORD_SIZE']:,} bytes",
        f"`max_frame_size` (initially {qmux['limits']['MAX_FRAME_SIZE']} bytes",
    )
    bounds = ietf["mandatoryTrackProperty"]
    limits = ietf["limits"]
    size, remainder = divmod(limits["MAX_OBJECT_EXTENSIONS"], 1024)
    if remainder:
        raise ValueError("MAX_OBJECT_EXTENSIONS is not a whole number of KiB")
    require(
        INTEROP,
        (root / INTEROP).read_text(),
        f"object extension block larger than {size} KiB",
        f"control messages within {limits['MAX_CONTROL_MESSAGE_SIZE']} bytes",
        f"Mandatory Track Property (0x{bounds['first']:04X}-0x{bounds['last']:04X})",
        f"`ID_TIMESCALE` (`0x{ietf['trackProperties']['ID_TIMESCALE']:X}`)",
        f"TIMESTAMP_TIE` (`0x{ietf['objectProperties']['TIMESTAMP_TIE']:X}`,",
        f"LOC's `TIMESCALE` (`{loc['properties']['TIMESCALE']:#04x}`)",
        f"`TIMESTAMP` (`{loc['properties']['TIMESTAMP']:#04x}`) object property",
    )


if __name__ == "__main__":
    try:
        check(ROOT)
    except (ValueError, KeyError, OSError) as exc:
        sys.exit(f"protocol-registry: {exc}")
