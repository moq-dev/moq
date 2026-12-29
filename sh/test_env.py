"""Subprocess environments for tooling test fixtures."""

import os
import shutil
from pathlib import Path


def real_tool(name):
    """The path of a tool to link into a fixture's own PATH.

    Claude Code puts ~/.claude/rm-guard/<hash>/rm first on PATH. Linked alone into a fixture it
    finds no rm to run on NixOS, which has no /bin/rm.
    """
    entries = os.environ["PATH"].split(os.pathsep)
    return shutil.which(name, path=os.pathsep.join(e for e in entries if Path(e).parent.name != "rm-guard"))


def dispatch_env(**overrides):
    """Keep the caller's gate and Actions settings out of a dispatcher fixture."""
    env = dict(os.environ)
    for key in (
        "CI_STRICT",
        "IN_MOQ_DEV_SHELL",
        "IN_MOQ_NARROW_SHELL",
        "ALLOW_HOST_TOOLCHAIN",
        "CHECK_NVIDIA",
        "CHECK_JOBS",
        "CHECK_MODULES",
        "CHECK_FAIL_FAST",
        "CHECK_PARALLEL_RUST",
        "CHECK_TIMES",
        "CHECK_RERUN",
        "QUEST_WORKERS",
        "QUEST_LAND_BASE",
        "GITHUB_BASE_REF",
        "GITHUB_ACTIONS",
        "GITHUB_STEP_SUMMARY",
        "NEXTEST_PROFILE",
    ):
        env.pop(key, None)
    env.update(overrides)
    return env
