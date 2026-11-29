#!/usr/bin/env python3
"""Upload a staged Maven repository to the maven-moq-dev bucket that maven.moq.dev serves.

Usage: infra/maven/upload.py DIR [--reuse GROUP:ARTIFACT]...

DIR is a Maven layout, such as Gradle's publishToMavenLocal output, holding one
version of each artifact. A Kotlin Multiplatform root, whose `.module` names its
variants with `available-at`, publishes together with those variants as one module.

A published version is immutable. Modules publish one at a time, each after
every staged module its POMs depend on, so a consumer never resolves a version
whose dependency is not listed yet. A module's artifact files go up first, with
the .md5, .sha1, .sha256 and .sha512 files computed here, and each must carry a
signature. A file the bucket already holds must match, as when a retry uploads
the same staged bundle again, or the upload fails. Then its maven-metadata.xml
files are merged, never dropping a version, and rewritten, variants before the
root. A version counts as published once its root's metadata lists it.

A module whose every metadata file already lists its version must match the
bucket's files exactly, as when a retry follows a failure after its metadata;
its metadata is then rewritten, finishing what the failed attempt left. --reuse
names a root to skip instead, rewriting only its metadata's checksums: the
wrapper's hand-kept version is usually already published, and a rebuild's fresh
signatures never match.

Environment:
  MAVEN_BUCKET  rclone destination (default b2:maven-moq-dev)
  MAVEN_B2_ACCESS_KEY_ID, MAVEN_B2_SECRET_ACCESS_KEY  the default b2: remote's write key
"""

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from dataclasses import dataclass
from pathlib import Path

CHECKSUMS = {"md5": hashlib.md5, "sha1": hashlib.sha1, "sha256": hashlib.sha256, "sha512": hashlib.sha512}
METADATA = "maven-metadata.xml"
VERSION = re.compile(r"^(\d+)\.(\d+)\.(\d+)(?:-([0-9A-Za-z.-]+))?$")
# Artifacts never change once uploaded; metadata gains each new version.
IMMUTABLE = "public, max-age=31536000, immutable"
MUTABLE = "public, max-age=300"


class UploadError(Exception):
    pass


@dataclass(frozen=True)
class Publication:
    group: str
    artifact: str
    version: str
    dir: Path

    @property
    def coord(self):
        return f"{self.group}:{self.artifact}"

    @property
    def path(self):
        """The artifact's directory in the repository, such as dev/moq/moq-ffi."""
        return f"{self.group.replace('.', '/')}/{self.artifact}"


def version_key(version):
    match = VERSION.match(version)
    if not match:
        raise UploadError(f"not a release version: {version}")
    major, minor, patch, pre = match.groups()
    # A prerelease sorts before its release; within one, numeric identifiers
    # compare as numbers and before alphanumeric ones, as SemVer orders them.
    parts = pre.split(".") if pre else []
    identifiers = tuple((0, int(part), "") if part.isdigit() else (1, 0, part) for part in parts)
    return (int(major), int(minor), int(patch), pre is None, identifiers)


def discover(root):
    """Every staged publication, found by its POM."""
    publications = {}
    for pom in sorted(root.rglob("*.pom")):
        version_dir = pom.parent
        artifact_dir = version_dir.parent
        artifact, version = artifact_dir.name, version_dir.name
        if pom.name != f"{artifact}-{version}.pom":
            raise UploadError(f"{pom} is not where its artifact and version say")
        version_key(version)
        group = ".".join(artifact_dir.parent.relative_to(root).parts)
        publication = Publication(group, artifact, version, version_dir)
        if publication.coord in publications:
            raise UploadError(f"{root} stages more than one version of {publication.coord}")
        if any(path.is_dir() for path in version_dir.iterdir()):
            raise UploadError(f"{version_dir} holds a directory")
        publications[publication.coord] = publication
    if not publications:
        raise UploadError(f"no publications under {root}")
    return publications


def dependencies(publication):
    """The group:artifact coordinates the publication's POM depends on."""
    pom = ET.parse(publication.dir / f"{publication.artifact}-{publication.version}.pom").getroot()
    return {
        f"{dependency.findtext('{*}groupId')}:{dependency.findtext('{*}artifactId')}"
        for dependency in pom.iterfind(".//{*}dependencies/{*}dependency")
    }


def modules(publications):
    """Each root with its variants, variants first, so the root's metadata goes last.

    A module follows every staged module it depends on."""
    variants = {}
    for publication in publications.values():
        module = publication.dir / f"{publication.artifact}-{publication.version}.module"
        if not module.is_file():
            continue
        for variant in json.loads(module.read_text()).get("variants", []):
            at = variant.get("available-at")
            if at is None:
                continue
            coord = f"{at['group']}:{at['module']}"
            staged = publications.get(coord)
            if staged is None or staged.version != at["version"]:
                raise UploadError(
                    f"{publication.coord}:{publication.version} names {coord}:{at['version']}, which is not staged"
                )
            variants.setdefault(publication.coord, set()).add(coord)
    claimed = set().union(*variants.values())
    grouped = {
        root: [*(publications[coord] for coord in sorted(variants.get(root, ()))), publications[root]]
        for root in sorted(publications)
        if root not in claimed
    }
    owner = {publication.coord: root for root, module in grouped.items() for publication in module}
    needs = {
        root: {owner[dep] for publication in module for dep in dependencies(publication) if dep in owner} - {root}
        for root, module in grouped.items()
    }
    ordered = []
    while needs:
        ready = [root for root, deps in needs.items() if deps <= set(ordered)]
        if not ready:
            raise UploadError(f"staged modules depend on each other: {', '.join(sorted(needs))}")
        ordered.append(ready[0])
        del needs[ready[0]]
    return [grouped[root] for root in ordered]


def listed(text, publication):
    """The versions a maven-metadata.xml lists, refusing one for another artifact."""
    if text is None:
        return []
    metadata = ET.fromstring(text)
    if (metadata.findtext("groupId"), metadata.findtext("artifactId")) != (publication.group, publication.artifact):
        raise UploadError(f"{publication.path}/{METADATA} describes another artifact")
    return [version.text for version in metadata.findall("versioning/versions/version")]


def merge(text, publication, now):
    """The metadata with the publication's version added, keeping every listed one."""
    versions = listed(text, publication)
    if publication.version not in versions:
        versions.append(publication.version)
    versions.sort(key=version_key)
    metadata = ET.Element("metadata")
    ET.SubElement(metadata, "groupId").text = publication.group
    ET.SubElement(metadata, "artifactId").text = publication.artifact
    versioning = ET.SubElement(metadata, "versioning")
    ET.SubElement(versioning, "latest").text = versions[-1]
    releases = [version for version in versions if VERSION.match(version).group(4) is None]
    if releases:
        ET.SubElement(versioning, "release").text = releases[-1]
    listing = ET.SubElement(versioning, "versions")
    for version in versions:
        ET.SubElement(listing, "version").text = version
    ET.SubElement(versioning, "lastUpdated").text = now.strftime("%Y%m%d%H%M%S")
    ET.indent(metadata)
    return '<?xml version="1.0" encoding="UTF-8"?>\n' + ET.tostring(metadata, encoding="unicode") + "\n"


def write_checksums(path):
    data = path.read_bytes()
    for name, hasher in CHECKSUMS.items():
        path.with_name(f"{path.name}.{name}").write_text(hasher(data).hexdigest())


def artifacts(publication):
    """The files a consumer downloads, each of which must carry a signature."""
    files = []
    for path in sorted(publication.dir.iterdir()):
        if path.suffix in (".asc", *(f".{name}" for name in CHECKSUMS)) or path.name.startswith("maven-metadata"):
            continue
        if not path.with_name(f"{path.name}.asc").is_file():
            raise UploadError(f"{path} is not signed")
        files.append(path)
    return files


class Rclone:
    """The bucket, through rclone."""

    def __init__(self, remote):
        self.remote = remote.rstrip("/")

    def run(self, *args):
        return subprocess.run(["rclone", *args], check=True, text=True, stdout=subprocess.PIPE).stdout

    def read(self, path):
        """A file's text, or None if the bucket lacks it."""
        # Recursive from the bucket root, which lists empty rather than failing
        # when the artifact has no directory yet; the filter keeps rclone from
        # walking anything else.
        if not self.run("lsf", "-R", "--files-only", "--include", f"/{path}", self.remote).strip():
            return None
        return self.run("cat", f"{self.remote}/{path}")

    def verify(self, local, directory):
        """Fail unless the bucket holds each of the directory's files unchanged."""
        self.run("check", str(local), f"{self.remote}/{directory}", "--one-way")

    def verify_held(self, local, directory):
        """Fail unless each file the bucket already holds in the directory matches the local one."""
        # Listed from the bucket root, which lists empty rather than failing
        # when the directory does not exist yet.
        if self.run("lsf", "-R", "--files-only", "--include", f"/{directory}/**", self.remote).strip():
            self.run("check", f"{self.remote}/{directory}", str(local), "--one-way")

    def put_immutable(self, local, directory):
        """Upload a directory's files, refusing to replace a different one."""
        self.run(
            "copy",
            str(local),
            f"{self.remote}/{directory}",
            "--immutable",
            "--checksum",
            "--header-upload",
            f"Cache-Control: {IMMUTABLE}",
        )

    def put(self, local, path):
        self.run(
            "copyto", str(local), f"{self.remote}/{path}", "--checksum", "--header-upload", f"Cache-Control: {MUTABLE}"
        )


def upload(root, bucket, reuse, now):
    publications = discover(root)
    grouped = modules(publications)
    unknown = set(reuse) - {module[-1].coord for module in grouped}
    if unknown:
        raise UploadError(f"--reuse names no staged root: {', '.join(sorted(unknown))}")

    metadata = {coord: bucket.read(f"{publication.path}/{METADATA}") for coord, publication in publications.items()}
    pending = []
    published = set()
    skipped = set()
    for module in grouped:
        root_publication = module[-1]
        if all(publication.version in listed(metadata[publication.coord], publication) for publication in module):
            if root_publication.coord in reuse:
                print(f"{root_publication.coord}:{root_publication.version} is already published; skipping it")
                skipped.add(root_publication.coord)
                continue
            published.add(root_publication.coord)
        pending.append(module)

    for module in pending:
        for publication in module:
            for path in artifacts(publication):
                write_checksums(path)
                write_checksums(path.with_name(f"{path.name}.asc"))
    # One module at a time, in dependency order, so a module that cannot upload,
    # such as a wrapper an earlier attempt left half-uploaded, never holds back
    # the modules it depends on.
    with tempfile.TemporaryDirectory() as scratch:
        for module in grouped:
            reused = module[-1].coord in skipped
            # Before writing anything, so a different bundle over a half-uploaded
            # module adds none of its files, and a rerun of the original still fits.
            if not reused and module[-1].coord not in published:
                for publication in module:
                    bucket.verify_held(publication.dir, f"{publication.path}/{publication.version}")
            for publication in [] if reused else module:
                directory = f"{publication.path}/{publication.version}"
                if module[-1].coord in published:
                    print(f"checking {publication.coord}:{publication.version}, which is already published")
                    bucket.verify(publication.dir, directory)
                else:
                    print(f"uploading {publication.coord}:{publication.version}")
                    bucket.put_immutable(publication.dir, directory)
            for publication in module:
                local = Path(scratch) / publication.path / METADATA
                local.parent.mkdir(parents=True, exist_ok=True)
                # A skipped module's metadata stays as it is, but its checksums
                # are rewritten in case the attempt that listed it died first.
                text = metadata[publication.coord] if reused else merge(metadata[publication.coord], publication, now)
                local.write_text(text)
                write_checksums(local)
                if not reused:
                    bucket.put(local, f"{publication.path}/{METADATA}")
                for name in CHECKSUMS:
                    bucket.put(local.with_name(f"{METADATA}.{name}"), f"{publication.path}/{METADATA}.{name}")
            if not reused:
                print(f"published {module[-1].coord}:{module[-1].version}")


def configure(remote):
    """Point rclone's b2: remote at the bucket's region with the write key."""
    if not remote.startswith("b2:"):
        return
    for name in ("MAVEN_B2_ACCESS_KEY_ID", "MAVEN_B2_SECRET_ACCESS_KEY"):
        if not os.environ.get(name):
            raise UploadError(f"{name} is required")
    os.environ.update(
        RCLONE_CONFIG_B2_TYPE="s3",
        RCLONE_CONFIG_B2_PROVIDER="Other",
        RCLONE_CONFIG_B2_ENDPOINT="https://s3.us-east-005.backblazeb2.com",
        RCLONE_CONFIG_B2_REGION="us-east-005",
        RCLONE_CONFIG_B2_ACCESS_KEY_ID=os.environ["MAVEN_B2_ACCESS_KEY_ID"],
        RCLONE_CONFIG_B2_SECRET_ACCESS_KEY=os.environ["MAVEN_B2_SECRET_ACCESS_KEY"],
        # The key writes files but cannot create buckets, which rclone tries first.
        RCLONE_CONFIG_B2_NO_CHECK_BUCKET="true",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("dir", type=Path)
    parser.add_argument("--reuse", action="append", default=[], metavar="GROUP:ARTIFACT")
    args = parser.parse_args()
    remote = os.environ.get("MAVEN_BUCKET", "b2:maven-moq-dev")
    try:
        configure(remote)
        upload(args.dir, Rclone(remote), set(args.reuse), dt.datetime.now(dt.timezone.utc))
    except UploadError as error:
        sys.exit(f"error: {error}")
    except subprocess.CalledProcessError as error:
        # rclone already printed why, such as an immutable file that differs.
        sys.exit(f"error: rclone {error.cmd[1]} exited {error.returncode}")


if __name__ == "__main__":
    main()
