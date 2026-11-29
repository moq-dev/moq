"""The maven.moq.dev uploader keeps versions immutable and metadata append-only."""

import datetime as dt
import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("upload", Path(__file__).with_name("upload.py"))
upload = importlib.util.module_from_spec(spec)
spec.loader.exec_module(upload)

NOW = dt.datetime(2026, 11, 28, 12, 0, 0, tzinfo=dt.timezone.utc)


class Bucket:
    """An in-memory bucket with rclone's --immutable rule, recording the upload order."""

    def __init__(self):
        self.files = {}
        self.order = []

    def read(self, path):
        return self.files.get(path)

    def verify(self, local, directory):
        for path in sorted(local.iterdir()):
            if self.files.get(f"{directory}/{path.name}") != path.read_text():
                raise RuntimeError(f"differs: {directory}/{path.name}")

    def verify_held(self, local, directory):
        for key, data in self.files.items():
            if key.startswith(f"{directory}/"):
                staged = local / key.removeprefix(f"{directory}/")
                if not staged.is_file() or staged.read_text() != data:
                    raise RuntimeError(f"differs: {key}")

    def put_immutable(self, local, directory):
        for path in sorted(local.iterdir()):
            key = f"{directory}/{path.name}"
            data = path.read_text()
            if key in self.files and self.files[key] != data:
                raise RuntimeError(f"immutable file modified: {key}")
            self.files[key] = data
            self.order.append(key)

    def put(self, local, path):
        self.files[path] = local.read_text()
        self.order.append(path)


class UploadTest(unittest.TestCase):
    def setUp(self):
        scratch = ROOT / ".tmp"
        scratch.mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=scratch)
        self.addCleanup(directory.cleanup)
        self.scratch = Path(directory.name)
        self.bucket = Bucket()

    def stage(self, name, artifact, version, variants=(), signed=True, content="jar", depends=None):
        """A Gradle-like Kotlin Multiplatform root with its variants, under scratch/name.

        `depends` names an artifact each module's POM depends on, variant to variant."""
        root = self.scratch / name
        for suffix in ("", *(f"-{variant}" for variant in variants)):
            module = f"{artifact}{suffix}"
            directory = root / "dev/moq" / module / version
            directory.mkdir(parents=True)
            (directory.parent / "maven-metadata-local.xml").write_text("local")
            dependency = (
                f"<dependency><groupId>dev.moq</groupId><artifactId>{depends}{suffix}</artifactId></dependency>"
                if depends
                else ""
            )
            pom = f'<project xmlns="http://maven.apache.org/POM/4.0.0"><dependencies>{dependency}</dependencies></project>'
            files = {f"{module}-{version}.pom": pom, f"{module}-{version}.jar": content}
            available = [
                {"available-at": {"group": "dev.moq", "module": f"{artifact}-{v}", "version": version}}
                for v in variants
                if module == artifact
            ]
            files[f"{module}-{version}.module"] = json.dumps({"variants": available})
            for file, data in files.items():
                (directory / file).write_text(data)
                if signed:
                    (directory / f"{file}.asc").write_text(f"signature of {data}")
        return root

    def run_upload(self, root, reuse=()):
        upload.upload(root, self.bucket, set(reuse), NOW)

    def versions(self, artifact):
        return upload.listed(self.bucket.files[f"dev/moq/{artifact}/maven-metadata.xml"], self.publication(artifact))

    def publication(self, artifact):
        return upload.Publication("dev.moq", artifact, "", Path())

    def test_artifacts_go_before_metadata_and_the_root_last(self):
        self.run_upload(self.stage("a", "moq-ffi", "0.4.28", ["jvm", "android"]))
        order = self.bucket.order
        metadata = [key for key in order if "maven-metadata" in key]
        last_artifact = max(order.index(key) for key in order if "/0.4.28/" in key)
        self.assertTrue(all(order.index(key) > last_artifact for key in metadata))
        self.assertEqual(
            [key for key in metadata if key.endswith(".xml")],
            [
                "dev/moq/moq-ffi-android/maven-metadata.xml",
                "dev/moq/moq-ffi-jvm/maven-metadata.xml",
                "dev/moq/moq-ffi/maven-metadata.xml",
            ],
        )
        self.assertNotIn("dev/moq/moq-ffi/maven-metadata-local.xml", self.bucket.files)
        jar = "dev/moq/moq-ffi-jvm/0.4.28/moq-ffi-jvm-0.4.28.jar"
        self.assertEqual(self.bucket.files[f"{jar}.sha1"], upload.CHECKSUMS["sha1"](b"jar").hexdigest())
        self.assertIn(f"{jar}.asc.sha256", self.bucket.files)
        self.assertEqual(self.versions("moq-ffi"), ["0.4.28"])

    def test_metadata_keeps_every_version_and_tracks_the_newest_release(self):
        self.run_upload(self.stage("a", "moq-ffi", "0.4.29", ["jvm"]))
        self.run_upload(self.stage("b", "moq-ffi", "0.4.28", ["jvm"]))
        self.run_upload(self.stage("c", "moq-ffi", "0.5.0-rc.1", ["jvm"]))
        self.assertEqual(self.versions("moq-ffi-jvm"), ["0.4.28", "0.4.29", "0.5.0-rc.1"])
        text = self.bucket.files["dev/moq/moq-ffi/maven-metadata.xml"]
        self.assertIn("<latest>0.5.0-rc.1</latest>", text)
        self.assertIn("<release>0.4.29</release>", text)
        self.assertIn("<lastUpdated>20261128120000</lastUpdated>", text)

    def test_prereleases_order_numeric_identifiers_as_numbers(self):
        versions = ["0.5.0-rc.10", "0.5.0", "0.5.0-rc.9", "0.5.0-rc", "0.5.0-rc.a", "0.4.29"]
        self.assertEqual(
            sorted(versions, key=upload.version_key),
            ["0.4.29", "0.5.0-rc", "0.5.0-rc.9", "0.5.0-rc.10", "0.5.0-rc.a", "0.5.0"],
        )

    def test_a_dependency_is_listed_before_its_dependent(self):
        root = self.stage("a", "moq", "0.5.4", ["jvm"], depends="moq-ffi")
        self.stage("a", "moq-ffi", "0.4.29", ["jvm"])
        self.stage("a", "moq-api", "0.1.0")
        self.run_upload(root)
        roots = [
            key
            for key in self.bucket.order
            if key in ("dev/moq/moq-ffi/maven-metadata.xml", "dev/moq/moq-jvm/maven-metadata.xml")
        ]
        self.assertEqual(roots, ["dev/moq/moq-ffi/maven-metadata.xml", "dev/moq/moq-jvm/maven-metadata.xml"])

    def test_a_retry_after_the_metadata_finishes_the_rest(self):
        # The first attempt published moq-ffi, then died before its metadata
        # checksums and the wrapper.
        self.run_upload(self.stage("ffi", "moq-ffi", "0.4.29", ["jvm"]))
        for key in [key for key in self.bucket.files if key.endswith(".xml.sha1")]:
            del self.bucket.files[key]
        root = self.stage("a", "moq", "0.5.4", ["jvm"], depends="moq-ffi")
        self.stage("a", "moq-ffi", "0.4.29", ["jvm"])
        self.run_upload(root)
        self.assertEqual(self.versions("moq"), ["0.5.4"])
        self.assertIn("dev/moq/moq-ffi/maven-metadata.xml.sha1", self.bucket.files)

    def test_a_different_bundle_cannot_republish_a_version(self):
        self.run_upload(self.stage("a", "moq-ffi", "0.4.28", ["jvm"]))
        before = dict(self.bucket.files)
        with self.assertRaisesRegex(RuntimeError, "differs"):
            self.run_upload(self.stage("b", "moq-ffi", "0.4.28", ["jvm"], content="rebuilt"))
        self.assertEqual(self.bucket.files, before)

    def test_a_reused_wrapper_is_skipped_but_its_bindings_publish(self):
        self.run_upload(self.stage("a", "moq", "0.5.3", ["jvm"]))
        root = self.stage("b", "moq", "0.5.3", ["jvm"], content="rebuilt")
        self.stage("b", "moq-ffi", "0.4.28", ["jvm"])
        self.run_upload(root, reuse=["dev.moq:moq"])
        self.assertEqual(self.bucket.files["dev/moq/moq-jvm/0.5.3/moq-jvm-0.5.3.jar"], "jar")
        self.assertEqual(self.versions("moq-ffi"), ["0.4.28"])

    def test_a_reused_wrapper_regains_its_metadata_checksums(self):
        self.run_upload(self.stage("a", "moq", "0.5.3", ["jvm"]))
        xml = "dev/moq/moq/maven-metadata.xml"
        listed = self.bucket.files[xml]
        # The attempt that listed it died before the checksums.
        del self.bucket.files[f"{xml}.sha1"]
        self.run_upload(self.stage("b", "moq", "0.5.3", ["jvm"], content="rebuilt"), reuse=["dev.moq:moq"])
        self.assertEqual(self.bucket.files[xml], listed)
        self.assertEqual(self.bucket.files[f"{xml}.sha1"], upload.CHECKSUMS["sha1"](listed.encode()).hexdigest())
        self.assertEqual(self.bucket.files["dev/moq/moq-jvm/0.5.3/moq-jvm-0.5.3.jar"], "jar")

    def test_a_half_uploaded_wrapper_does_not_hold_back_its_bindings(self):
        # A wrapper-only publish uploaded the wrapper's first variant, then died.
        wrapper = self.stage("old", "moq", "0.5.4", ["jvm"], depends="moq-ffi")
        variant = upload.discover(wrapper)["dev.moq:moq-jvm"]
        self.bucket.put_immutable(variant.dir, "dev/moq/moq-jvm/0.5.4")
        # The next tag restages the same wrapper version with fresh signatures.
        staged = self.stage("a", "moq", "0.5.4", ["jvm"], content="rebuilt", depends="moq-ffi")
        self.stage("a", "moq-ffi", "0.4.29", ["jvm"])
        before = {key: data for key, data in self.bucket.files.items() if key.startswith("dev/moq/moq-jvm/")}
        with self.assertRaisesRegex(RuntimeError, "differs: dev/moq/moq-jvm/0.5.4/"):
            self.run_upload(staged, reuse=["dev.moq:moq"])
        self.assertEqual(self.versions("moq-ffi"), ["0.4.29"])
        # The new bundle added nothing to the wrapper, so rerunning the old one still fits.
        wrapper_files = {key: data for key, data in self.bucket.files.items() if key.startswith("dev/moq/moq")}
        self.assertEqual({key for key in wrapper_files if not key.startswith("dev/moq/moq-ffi")}, set(before))

    def test_a_retry_resumes_an_interrupted_upload(self):
        root = self.stage("a", "moq-ffi", "0.4.28", ["jvm"])
        # The first attempt uploaded the variant's files, then died.
        jvm = upload.discover(root)["dev.moq:moq-ffi-jvm"]
        for path in upload.artifacts(jvm):
            upload.write_checksums(path)
            upload.write_checksums(path.with_name(f"{path.name}.asc"))
        self.bucket.put_immutable(jvm.dir, "dev/moq/moq-ffi-jvm/0.4.28")
        self.run_upload(root)
        self.assertEqual(self.versions("moq-ffi"), ["0.4.28"])

    def test_a_different_bundle_cannot_replace_a_partial_upload(self):
        first = self.stage("a", "moq-ffi", "0.4.28", ["jvm"])
        jvm = upload.discover(first)["dev.moq:moq-ffi-jvm"]
        self.bucket.put_immutable(jvm.dir, "dev/moq/moq-ffi-jvm/0.4.28")
        with self.assertRaisesRegex(RuntimeError, "differs"):
            self.run_upload(self.stage("b", "moq-ffi", "0.4.28", ["jvm"], content="rebuilt"))
        self.assertNotIn("dev/moq/moq-ffi/maven-metadata.xml", self.bucket.files)

    def test_an_unsigned_file_uploads_nothing(self):
        root = self.stage("a", "moq-ffi", "0.4.28", ["jvm"])
        (root / "dev/moq/moq-ffi-jvm/0.4.28/moq-ffi-jvm-0.4.28.jar.asc").unlink()
        with self.assertRaisesRegex(upload.UploadError, "moq-ffi-jvm-0.4.28.jar is not signed"):
            self.run_upload(root)
        self.assertEqual(self.bucket.files, {})

    def test_a_missing_variant_uploads_nothing(self):
        root = self.stage("a", "moq-ffi", "0.4.28", ["jvm", "android"])
        for path in (root / "dev/moq/moq-ffi-android/0.4.28").iterdir():
            path.unlink()
        (root / "dev/moq/moq-ffi-android/0.4.28").rmdir()
        with self.assertRaisesRegex(upload.UploadError, "names dev.moq:moq-ffi-android:0.4.28, which is not staged"):
            self.run_upload(root)
        self.assertEqual(self.bucket.files, {})

    def test_metadata_for_another_artifact_is_refused(self):
        self.bucket.files["dev/moq/moq-ffi/maven-metadata.xml"] = (
            "<metadata><groupId>dev.moq</groupId><artifactId>moq</artifactId></metadata>"
        )
        with self.assertRaisesRegex(upload.UploadError, "describes another artifact"):
            self.run_upload(self.stage("a", "moq-ffi", "0.4.28"))

    def test_reuse_must_name_a_staged_root(self):
        with self.assertRaisesRegex(upload.UploadError, "--reuse names no staged root: dev.moq:moq-jvm"):
            self.run_upload(self.stage("a", "moq", "0.5.3", ["jvm"]), reuse=["dev.moq:moq-jvm"])


if __name__ == "__main__":
    unittest.main()
