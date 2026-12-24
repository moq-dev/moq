"""Reduce one row's scored frames to its GoPs, its pop ratios, and its grade.

A row is one encode of one clip: an encoder backend's output, or one transcode
rung's. `run.py` feeds each decoded frame's VMAF, size, type, and luma change
in; everything here is a pure function of those, so `analyze.test.py` pins the
pop metric and the grade without encoding anything.
"""

import math
import statistics

# How many frames before a frame its VMAF step is measured against.
STEP_WINDOW = 8

# The just-noticeable change each pop ratio's divisor is floored at, so content
# that barely changes between frames (a static screen, a flat color) grades its
# boundaries against what a viewer could see rather than dividing by zero:
# a step of two VMAF points, and a mean luma change of one 8-bit code.
VMAF_STEP_FLOOR = 2.0
FLICKER_FLOOR = 1.0

# A boundary on a scene cut is left out of the pop grade, since quality
# legitimately changes there. A cut is a source frame whose mean luma change
# from the one before is at least this many codes and this many times the
# clip's median change.
SCENE_CUT_CHANGE = 20.0
SCENE_CUT_RATIO = 4.0

# The summary keys a budget floors and ceils.
FLOORS = ("vmaf_mean", "vmaf_min")
CEILINGS = ("vmaf_pop", "flicker_pop")
# The ceilings only an on-demand row has, against the steady row: a cold encoder can open
# a whole GoP low, or starve a few frames after a keyframe no pop shows.
COLD = ("vmaf_drop", "vmaf_dip")

# How far below the worst measured night a floor sits, in VMAF points. OpenH264 and
# VMAF's integer features are deterministic, so this covers only what moves between
# toolchains, not run-to-run noise.
FLOOR_MARGIN = {"vmaf_mean": 0.5, "vmaf_min": 1.0}
# A ceiling is the worst measured pop ratio times this, plus CEILING_SLACK.
CEILING_SCALE = 1.1
CEILING_SLACK = 0.1


def frames(coded, decoded, vmaf, changes):
    """One record per decoded frame, in presentation order.

    `coded` is the track's coded frames (index, bytes, keyframe), `decoded` the
    index of each decoded picture, and `vmaf` and `changes` one entry per
    decoded picture in the same order.
    """
    if not (len(decoded) == len(vmaf) == len(changes)):
        raise ValueError(f"{len(decoded)} decoded frames, {len(vmaf)} VMAF scores, {len(changes)} luma changes")
    if not decoded:
        raise ValueError("no frame was decoded")
    if decoded != sorted(set(decoded)):
        raise ValueError("decoded frames are out of order or repeated")
    by_index = {frame["index"]: frame for frame in coded}
    # An encoder-skipped frame has no coded record; a coded frame with no picture was lost.
    lost = sorted(set(by_index) - set(decoded))
    if lost:
        raise ValueError(f"{len(lost)} coded frames decoded to no picture, first {lost[0]}")
    records = []
    for index, score, change in zip(decoded, vmaf, changes):
        frame = by_index.get(index)
        if frame is None:
            raise ValueError(f"decoded frame {index} was never coded")
        records.append(
            {
                "index": index,
                "type": "I" if frame["keyframe"] else "P",
                "bytes": frame["bytes"],
                "vmaf": score,
                "source_change": change["source_change"],
                "added_change": change["added_change"],
            }
        )
    if records[0]["type"] != "I":
        raise ValueError("the first decoded frame is not a keyframe")
    return records


def steps(records):
    """Each frame's VMAF step: its score against the mean of up to STEP_WINDOW frames before it."""
    result = [None]
    for i in range(1, len(records)):
        window = [record["vmaf"] for record in records[max(0, i - STEP_WINDOW) : i]]
        result.append(abs(records[i]["vmaf"] - statistics.fmean(window)))
    return result


def median_or_zero(values):
    return statistics.median(values) if values else 0.0


def gops(records):
    """Split the frames at each keyframe and grade every boundary after the first.

    Each boundary's `vmaf_pop` and `flicker_pop` divide its keyframe's VMAF step
    and added luma change by the median of the same quantity over the row's
    other (non-key) frames, each divisor floored at its just-noticeable change.
    """
    step = steps(records)
    others = [i for i, record in enumerate(records) if i > 0 and record["type"] == "P"]
    step_divisor = max(median_or_zero([step[i] for i in others]), VMAF_STEP_FLOOR)
    flicker_divisor = max(median_or_zero([records[i]["added_change"] for i in others]), FLICKER_FLOOR)
    source = [record["source_change"] for record in records[1:]]
    cut_threshold = max(SCENE_CUT_CHANGE, SCENE_CUT_RATIO * median_or_zero(source))

    starts = [i for i, record in enumerate(records) if record["type"] == "I"]
    result = []
    for n, start in enumerate(starts):
        end = starts[n + 1] if n + 1 < len(starts) else len(records)
        members = records[start:end]
        scores = [record["vmaf"] for record in members]
        gop = {
            "start": records[start]["index"],
            "end": members[-1]["index"] + 1,
            "frames": len(members),
            "bytes": sum(record["bytes"] for record in members),
            "vmaf_mean": statistics.fmean(scores),
            "vmaf_min": min(scores),
            "boundary": None,
        }
        if start > 0:
            change = records[start]["source_change"]
            gop["boundary"] = {
                "vmaf_step": step[start],
                "flicker": records[start]["added_change"],
                "vmaf_pop": step[start] / step_divisor,
                "flicker_pop": records[start]["added_change"] / flicker_divisor,
                "scene_cut": change >= cut_threshold,
            }
        result.append(gop)
    return result


def summary(records, groups):
    """The row's graded numbers: mean and minimum VMAF, and its worst counted pop ratios."""
    scores = [record["vmaf"] for record in records]
    counted = [gop["boundary"] for gop in groups if gop["boundary"] and not gop["boundary"]["scene_cut"]]
    return {
        "frames": len(records),
        "gops": len(groups),
        "boundaries": len(counted),
        "excluded": sum(1 for gop in groups if gop["boundary"] and gop["boundary"]["scene_cut"]),
        "bytes": sum(record["bytes"] for record in records),
        "vmaf_mean": statistics.fmean(scores),
        "vmaf_min": min(scores),
        "vmaf_pop": max((boundary["vmaf_pop"] for boundary in counted), default=0.0),
        "flicker_pop": max((boundary["flicker_pop"] for boundary in counted), default=0.0),
    }


def split(records, live):
    """A fetched run's frames, and its last fetched GoP on into the live ones from frame `live`."""
    starts = [i for i, record in enumerate(records) if record["type"] == "I"]
    joins = [n for n, i in enumerate(starts) if records[i]["index"] >= live]
    if not joins or joins[0] == 0:
        raise ValueError(f"no GoP on both sides of frame {live}")
    return records[: starts[joins[0]]], records[starts[joins[0] - 1] :]


def kbps(records, end, fps):
    """The row's bitrate from its first frame up to frame `end`, over the time skipped frames took too."""
    return sum(record["bytes"] for record in records) * 8 / 1000 * fps / (end - records[0]["index"])


def cold(groups, records, steady):
    """How far the row falls below the steady row, by GoP mean (`vmaf_drop`) and by frame (`vmaf_dip`).

    Each GoP records its own as `drop` and `dip`, over the frames both rows decoded, since
    either encoder may have skipped some. The run's first frame, the one with no
    `source_change`, counts only where it is the steady row's too: with no picture before it
    VMAF sees no motion, and scores it low. A splice opens later in its run, so all of it counts.
    """
    shown = {record["index"]: record for record in steady}
    for gop in groups:
        falls = [
            shown[record["index"]]["vmaf"] - record["vmaf"]
            for record in records
            if gop["start"] <= record["index"] < gop["end"]
            and record["index"] in shown
            and (shown[record["index"]]["source_change"] is None) == (record["source_change"] is None)
        ]
        if not falls:
            raise ValueError(f"the steady row shows none of the GoP at frame {gop['start']}")
        gop["drop"], gop["dip"] = statistics.fmean(falls), max(falls)
    return {f"vmaf_{fall}": max(0.0, *(gop[fall] for gop in groups)) for fall in ("drop", "dip")}


def ceilings(numbers):
    """The keys `numbers` are held under."""
    return CEILINGS + tuple(key for key in COLD if key in numbers)


def grade(numbers, budget):
    """The breaches of `budget` ({"floor": {...}, "ceiling": {...}}), as readable strings."""
    if budget is None:
        return ["no budget for this row"]
    breaches = []
    for key in FLOORS:
        floor = budget["floor"].get(key)
        if floor is None:
            breaches.append(f"no {key} floor")
        elif not math.isfinite(numbers[key]) or numbers[key] < floor:
            breaches.append(f"{key} {numbers[key]:.2f} < floor {floor}")
    for key in ceilings(numbers):
        ceiling = budget["ceiling"].get(key)
        if ceiling is None:
            breaches.append(f"no {key} ceiling")
        elif not math.isfinite(numbers[key]) or numbers[key] > ceiling:
            breaches.append(f"{key} {numbers[key]:.2f} > ceiling {ceiling}")
    return breaches


def budget(nights):
    """The budget a row's measured nights set: each floor the worst night less its margin,
    rounded down to 0.1, and each ceiling the worst night scaled, rounded up to 0.1."""
    if not nights:
        raise ValueError("a budget needs at least one measured night")
    return {
        "floor": {key: tenths(min(n[key] for n in nights) - FLOOR_MARGIN[key], math.floor) for key in FLOORS},
        "ceiling": {
            key: tenths(max(n[key] for n in nights) * CEILING_SCALE + CEILING_SLACK, math.ceil)
            for key in ceilings(nights[0])
        },
    }


def tenths(value, direction):
    """`value` rounded to 0.1 by `direction`, shedding float error first (2.0 * 1.1 + 0.1 is 2.3000000000000003)."""
    return direction(round(value * 10, 9)) / 10


def caught(numbers, budget):
    """Whether a row with an injected boundary step breaches its clean row's pop ceiling, as it must."""
    if budget is None:
        return False
    return any(numbers[key] > budget["ceiling"][key] for key in CEILINGS if key in budget["ceiling"])
