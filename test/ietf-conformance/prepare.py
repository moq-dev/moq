#!/usr/bin/env python3
"""Stage the pinned upstream suite with the relay's explicit scope."""

import sys
from pathlib import Path

# FETCHes ending with the track's last group. Moxygen's origin never ends that group in the
# track's life, so it is the live group, whose end a relay refuses to promise: see "History is
# served in ranges" in rs/moq-net/INTEROP.md.
LIVE_EDGE_FETCHES = (
    "FETCH with ONE_SUBGROUP_PER_GROUP",
    "FETCH specific range",
    "FETCH with large objects",
    "FETCH with end of group markers",
    "FETCH with extensions",
    "FETCH range A-E, B-D cached",
    "FETCH range A-E cached, end of group markers",
)


def prepare(source: str) -> str:
    selection = '    local args=("$@")  # SC2124: assign as array\n\n    section_enabled || return 0\n'
    if source.count(selection) != 1:
        raise ValueError("upstream run_test selection changed")
    for name in LIVE_EDGE_FETCHES:
        if source.count(f'run_test "{name}"') != 1:
            raise ValueError(f"upstream FETCH case changed: {name}")
    live_edge = "|".join(f'"{name}"' for name in LIVE_EDGE_FETCHES)
    source = source.replace(
        selection,
        selection
        + """    # Nonzero subgroups and Moxygen's datagram status/property contract are
    # outside the relay model. Preserve every selected stream case unchanged.
    for argument in "${args[@]}"; do
        case "$argument" in
            --forwarding_preference=1|--forwarding_preference=2)
                echo "EXCLUDED (nonzero subgroup): $test_name"
                return 0
                ;;
            --forwarding_preference=0) ;;
            --forwarding_preference=3)
                echo "EXCLUDED (datagram delivery): $test_name"
                return 0
                ;;
            --forwarding_preference=*)
                echo "unknown upstream forwarding preference: $argument" >&2
                exit 1
                ;;
        esac
    done
    case "$test_name" in
        LIVE_EDGE)
            echo "EXCLUDED (FETCH through the live edge): $test_name"
            return 0
            ;;
    esac
""".replace("LIVE_EDGE", live_edge),
        1,
    )
    status = '    local exit_code="$2"\n'
    if source.count(status) != 1:
        raise ValueError("upstream verdict status changed")
    return source.replace(
        status,
        status
        + """
    # A success line before a crash is still a failed client.
    if [ "$exit_code" -ne 0 ]; then
        echo "Client exited with status $exit_code"
        return 0
    fi
""",
        1,
    )


if __name__ == "__main__":
    Path(sys.argv[2]).write_text(prepare(Path(sys.argv[1]).read_text()))
