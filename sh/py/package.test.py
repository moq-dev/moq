#!/usr/bin/env python3
"""The wrapper's release floor tracks the moq-ffi it ships against."""

import importlib.util
import re
import sys
import unittest
from pathlib import Path

spec = importlib.util.spec_from_file_location("package", Path(__file__).with_name("package.py"))
package = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = package
spec.loader.exec_module(package)

SAMPLE = '[project]\ndependencies = ["moq-ffi ~= 0.22.0"]\n'


class RaiseFloor(unittest.TestCase):
    def test_sets_patch_floor(self):
        self.assertEqual(package.raise_floor(SAMPLE, "0.22.5"), '[project]\ndependencies = ["moq-ffi ~= 0.22.5"]\n')

    def test_keeps_equal_floor(self):
        self.assertEqual(package.raise_floor(SAMPLE, "0.22.0"), SAMPLE)

    def test_refuses_other_minor_or_lower_patch(self):
        for ffi in ("0.21.9", "0.23.0", "1.22.0"):
            with self.subTest(ffi=ffi), self.assertRaises(ValueError):
                package.raise_floor(SAMPLE, ffi)
        with self.assertRaises(ValueError):
            package.raise_floor(SAMPLE.replace("0.22.0", "0.22.3"), "0.22.2")

    def test_refuses_malformed_version(self):
        for ffi in ("0.22", "0.22.5-rc.1", "v0.22.5", ""):
            with self.subTest(ffi=ffi), self.assertRaises(ValueError):
                package.raise_floor(SAMPLE, ffi)

    def test_refuses_missing_requirement(self):
        with self.assertRaises(ValueError):
            package.raise_floor('[project]\ndependencies = ["moq-ffi >= 0.22"]\n', "0.22.5")

    def test_checked_in_manifest(self):
        text = package.PYPROJECT.read_text()
        (floor,) = re.findall(r'"moq-ffi ~= (\d+\.\d+)\.\d+"', text)
        self.assertIn(f'"moq-ffi ~= {floor}.7"', package.raise_floor(text, f"{floor}.7"))


if __name__ == "__main__":
    unittest.main()
