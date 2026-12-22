#!/usr/bin/env python3
"""Print the version bumps release-plz proposes for a commit, without touching this checkout."""

import argparse
import os
import signal
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def git(root, *args, env=None):
    return subprocess.run(["git", *args], cwd=root, env=env, check=True, text=True, stdout=subprocess.PIPE).stdout


def audit(root, rev, options):
    # A caller such as a Git hook exports GIT_DIR and GIT_INDEX_FILE, which would
    # point every git command in the clone back at the caller's checkout.
    env = dict(os.environ)
    for name in git(root, "rev-parse", "--local-env-vars").split():
        env.pop(name, None)
    commit = git(root, "rev-parse", "--verify", "--end-of-options", f"{rev}^{{commit}}", env=env).strip()
    scratch = root / ".tmp"
    scratch.mkdir(exist_ok=True)
    patch = scratch / "release-audit.patch"
    patch.unlink(missing_ok=True)
    with tempfile.TemporaryDirectory(dir=scratch, prefix="release-audit-") as temporary:
        # release-plz checks out old commits, and a linked worktree or a copy of one
        # shares its HEAD and index with the caller. A clone has its own, and only
        # tracked files, so none of the dev shell's /nix/store symlinks.
        clone = Path(temporary) / "repo"
        git(root, "clone", "--quiet", "--no-checkout", str(root), str(clone), env=env)
        # Truncated history hides commits from release-plz, which then proposes the wrong bumps.
        # A clone of a linked worktree doesn't inherit the shallow marker, so walk the history too.
        shallow = git(clone, "rev-parse", "--is-shallow-repository", env=env).strip() == "true"
        walk = ["git", "rev-list", "--count", commit]
        if shallow or subprocess.run(walk, cwd=clone, env=env, capture_output=True).returncode:
            raise ValueError("this repository's history is truncated; run git fetch --unshallow")
        git(clone, "checkout", "--quiet", "-B", "release-audit", commit, env=env)
        url = "https://github.com/moq-dev/moq"
        subprocess.run(["release-plz", "update", "--repo-url", url, *options], cwd=clone, env=env, check=True)
        # Stage first: release-plz creates a crate's first changelog untracked.
        git(clone, "add", "--all", env=env)
        patch.write_text(git(clone, "diff", "--cached", "HEAD", env=env))
    print(f"release audit of {commit}: proposed versions and changelogs are in {patch}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("rev", nargs="?", default="HEAD", help="commit to audit (default: HEAD)")
    parser.add_argument("options", nargs="*", help="release-plz update options, after `REV --`")
    parser.add_argument("--root", type=Path, default=ROOT, help=argparse.SUPPRESS)
    args = parser.parse_args()
    # Unwind on termination too, so the clone is removed.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(128 + signal.SIGTERM))
    try:
        audit(args.root.resolve(), args.rev, args.options)
    except (ValueError, OSError, subprocess.CalledProcessError) as error:
        print(f"release audit: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
