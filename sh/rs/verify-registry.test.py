#!/usr/bin/env python3
"""Tests registry metadata checks without depending on the live workspace."""

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("verify-registry.py")
spec = importlib.util.spec_from_file_location("verify_registry", SCRIPT)
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)


class RegistryTest(unittest.TestCase):
    def test_relative_links_are_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "README.md"
            path.write_text("[local](README.md)")
            with self.assertRaises(SystemExit):
                module.check_readme(path, "test")

    def test_blob_images_are_rejected(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "README.md"
            path.write_text('<img src="https://github.com/moq-dev/moq/blob/main/logo.svg">')
            with self.assertRaises(SystemExit):
                module.check_readme(path, "test")

    def test_absolute_links_are_allowed(self):
        with tempfile.TemporaryDirectory() as temp:
            path = Path(temp) / "README.md"
            path.write_text("[docs](https://doc.moq.dev/lib/rs/moq-net)")
            module.check_readme(path, "test")


if __name__ == "__main__":
    unittest.main()
