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

NOW = dt.datetime(2026, 11, 28, 12, 0, 0, tzinfo=dt.UTC)


class Bucket:
    """An in-memory bucket with rclone's --immutable rule, recording the upload order."""

    def __init__(self):
        self.files = {}
        self.order = []

    def read(self, path):
        return self.files.get(path)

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

    def stage(self, name, artifact, version, variants=(), signed=True, content="jar"):
        """A Gradle-like Kotlin Multiplatform root with its variants, under scratch/name."""
        root = self.scratch / name
        for module in (artifact, *(f"{artifact}-{variant}" for variant in variants)):
            directory = root / "dev/moq" / module / version
            directory.mkdir(parents=True)
            (directory.parent / "maven-metadata-local.xml").write_text("local")
            files = {f"{module}-{version}.pom": "pom", f"{module}-{version}.jar": content}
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

    def test_a_published_version_is_refused(self):
        self.run_upload(self.stage("a", "moq-ffi", "0.4.28", ["jvm"]))
        before = dict(self.bucket.files)
        with self.assertRaisesRegex(upload.UploadError, "dev.moq:moq-ffi:0.4.28 is already published"):
            self.run_upload(self.stage("b", "moq-ffi", "0.4.28", ["jvm"]))
        self.assertEqual(self.bucket.files, before)

    def test_a_reused_wrapper_is_skipped_but_its_bindings_publish(self):
        self.run_upload(self.stage("a", "moq", "0.5.3", ["jvm"]))
        root = self.stage("b", "moq", "0.5.3", ["jvm"], content="rebuilt")
        self.stage("b", "moq-ffi", "0.4.28", ["jvm"])
        self.run_upload(root, reuse=["dev.moq:moq"])
        self.assertEqual(self.bucket.files["dev/moq/moq-jvm/0.5.3/moq-jvm-0.5.3.jar"], "jar")
        self.assertEqual(self.versions("moq-ffi"), ["0.4.28"])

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
        with self.assertRaisesRegex(RuntimeError, "immutable file modified"):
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
