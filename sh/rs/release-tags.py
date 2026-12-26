#!/usr/bin/env python3
"""Create the `<crate>-v<version>` tag of each published crate version that origin lacks.

Usage: python3 sh/rs/release-tags.py [CRATE@VERSION...]

release-plz tags a crate only in the run that publishes it, so a run that dies in between
leaves the version untagged for good, and the workflows its tag triggers never run. Checks
the workspace's publishable crates, skipping versions crates.io lacks, or only the versions
named, which must be published. Naming an old version of a crate whose tags ship binaries
rolls its users back (see RELEASE.md).

A tag points at the commit its `.crate` records, never at HEAD, so what a tag's workflows
build matches what crates.io serves. Fails unless every published version ends up tagged.
"""

import http.client
import io
import json
import subprocess
import sys
import tarfile
import time
import urllib.error
import urllib.request

INDEX = "https://index.crates.io"
CRATES = "https://static.crates.io/crates"
# Seconds before each attempt. Every missing tag shares them, so an outage costs one
# backoff rather than one per crate.
DELAYS = (0, 5, 15, 45)
TIMEOUT = 60


class Refused(Exception):
    """A version that must not be tagged, however often it is tried."""


def run(*args, stdin=None):
    done = subprocess.run(args, input=stdin, capture_output=True, text=True)
    if done.returncode != 0:
        raise OSError(f"`{' '.join(args[:2])}` failed: {done.stderr.strip()}")
    return done.stdout


def fetch(url):
    with urllib.request.urlopen(url, timeout=TIMEOUT) as response:
        return response.read()


def workspace():
    """The `(crate, version)` of each workspace crate that publishes."""
    metadata = json.loads(run("cargo", "metadata", "--no-deps", "--format-version", "1"))
    return [(p["name"], p["version"]) for p in metadata["packages"] if p["publish"] != []]


def tagged():
    """The tags on origin."""
    lines = run("git", "ls-remote", "--tags", "--refs", "origin").splitlines()
    return {line.split("\t")[1].removeprefix("refs/tags/") for line in lines}


def published(crate, version):
    name = crate.lower()
    folder = f"{len(name)}/{name[0]}" if len(name) == 3 else str(len(name))
    if len(name) > 3:
        folder = f"{name[:2]}/{name[2:4]}"
    try:
        index = fetch(f"{INDEX}/{folder}/{name}")
    except urllib.error.HTTPError as error:
        # crates.io has no such crate yet.
        if error.code in (404, 410):
            return False
        raise
    return any(json.loads(line)["vers"] == version for line in index.splitlines())


def commit(crate, version):
    """The commit the published version was packaged from."""
    package = fetch(f"{CRATES}/{crate}/{crate}-{version}.crate")
    with tarfile.open(fileobj=io.BytesIO(package), mode="r:gz") as tar:
        try:
            info = tar.extractfile(f"{crate}-{version}/.cargo_vcs_info.json")
        except KeyError:
            info = None
        git = json.load(info).get("git", {}) if info else {}
    sha = git.get("sha1")
    if not sha:
        raise Refused("its package records no commit")
    if git.get("dirty"):
        raise Refused(f"it was packaged from uncommitted changes on {sha}")
    if subprocess.run(["git", "cat-file", "-e", f"{sha}^{{commit}}"], capture_output=True).returncode != 0:
        raise Refused(f"this checkout lacks commit {sha}, which it was packaged from")
    return sha


def push(crate, version, tag):
    sha = commit(crate, version)
    tagger = run("git", "var", "GIT_COMMITTER_IDENT").strip()
    message = f"chore: Release package {crate} version {version}"
    # Written without a local ref, so a failed push leaves nothing behind.
    text = f"object {sha}\ntype commit\ntag {tag}\ntagger {tagger}\n\n{message}\n"
    made = run("git", "mktag", stdin=text).strip()
    # One push per tag: GitHub triggers no workflows for a push of more than three.
    run("git", "push", "--quiet", "origin", f"{made}:refs/tags/{tag}")
    print(f"{tag}: tagged {sha}")


def reconcile(versions, *, named):
    """Tag the published `versions` that lack one, returning why any still does."""
    pending = {f"{crate}-v{version}": (crate, version) for crate, version in versions}
    refused, failed = {}, {}
    for delay in DELAYS:
        time.sleep(delay)
        failed = {}
        try:
            present = tagged()
        except OSError as error:
            failed = dict.fromkeys(pending, str(error))
            print(f"cannot list origin's tags: {error}", file=sys.stderr)
            continue
        pending = {tag: version for tag, version in pending.items() if tag not in present}
        for tag, (crate, version) in list(pending.items()):
            try:
                if published(crate, version):
                    push(crate, version, tag)
                elif named:
                    raise Refused("crates.io has no such version")
                else:
                    # Never published, or so recently that the index still lags: look again.
                    continue
                del pending[tag]
            except Refused as error:
                refused[tag] = str(error)
                del pending[tag]
            except (OSError, http.client.HTTPException) as error:
                failed[tag] = str(error)
                print(f"{tag}: {error}", file=sys.stderr)
        if not pending:
            break
    for tag in pending.keys() - failed.keys():
        print(f"{tag}: not published")
    return refused | failed


def main():
    versions = [tuple(target.split("@")) for target in sys.argv[1:]]
    if any(len(version) != 2 or not all(version) for version in versions):
        sys.exit(__doc__)
    missing = reconcile(versions or workspace(), named=bool(versions))
    if missing:
        sys.exit("\n".join(["Still untagged:", *(f"  {tag}: {why}" for tag, why in missing.items())]))
    print("Every published version is tagged.")


if __name__ == "__main__":
    main()
