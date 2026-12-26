"""Check which versions siblings.py takes a Cargo requirement to accept."""

import unittest

from siblings import admits


class Admits(unittest.TestCase):
    def test_requirements(self):
        for requirement, accepted, refused in (
            ("^0.1.2", ["0.1.2", "0.1.9"], ["0.1.1", "0.2.0", "1.1.2"]),
            ("^1.2", ["1.2.0", "1.9.0"], ["1.1.9", "2.0.0"]),
            ("^0.0.3", ["0.0.3"], ["0.0.4"]),
            ("^0.0", ["0.0.9"], ["0.1.0"]),
            ("^0", ["0.9.0"], ["1.0.0"]),
            ("^0.1.2-rc.1", ["0.1.2"], ["0.2.0"]),
            ("~1.2.3", ["1.2.9"], ["1.2.2", "1.3.0"]),
            ("~1", ["1.9.0"], ["2.0.0"]),
            ("=0.1.2", ["0.1.2"], ["0.1.3"]),
            ("=0.1", ["0.1.3"], ["0.2.0"]),
            ("1.2.*", ["1.2.7"], ["1.3.0"]),
            ("*", ["0.0.1", "9.0.0"], []),
            (">=0.1.2, <0.3", ["0.1.2", "0.2.9"], ["0.1.1", "0.3.0"]),
            (">1.2", ["1.3.0"], ["1.2.9"]),
            ("<=1.2", ["1.2.9"], ["1.3.0"]),
        ):
            for expected, versions in ((True, accepted), (False, refused)):
                for version in versions:
                    with self.subTest(requirement=requirement, version=version):
                        self.assertEqual(admits(requirement, tuple(map(int, version.split(".")))), expected)

    def test_an_unknown_requirement_fails(self):
        with self.assertRaises(ValueError):
            admits("latest", (0, 1, 0))


if __name__ == "__main__":
    unittest.main()
