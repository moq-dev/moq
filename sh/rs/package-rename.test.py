"""Verify renamed package artifacts and apt transition dependencies."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
NOTICES = ("LICENSE-IJG", "LICENSE-OPUS")


class PackageRenameTest(unittest.TestCase):
    def test_packages(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            rpm_query = ["rpm", "--dbpath", str(scratch / "rpmdb")]
            subprocess.run([*rpm_query, "--initdb"], check=True)
            binary = scratch / "binary"
            binary.write_text("#!/bin/sh\necho packaged\n")
            binary.chmod(0o755)
            for name in ("moq",):
                with self.subTest(name=name):
                    old = f"{name}-cli"
                    env = dict(os.environ, VERSION="99.0.0", ARCH="amd64", BINARY_PATH=str(binary))
                    outputs = {}
                    for config, packager in (("nfpm", "deb"), ("transition", "deb"), ("nfpm", "rpm")):
                        output = scratch / f"{name}-{config}.{packager}"
                        subprocess.run(
                            [
                                "bash",
                                "sh/rs/package-nfpm.sh",
                                f"packaging/{old}/{config}.yaml",
                                packager,
                                str(output),
                            ],
                            env=env,
                            cwd=ROOT,
                            check=True,
                        )
                        outputs[config, packager] = output

                    rpm = str(outputs["nfpm", "rpm"])
                    for flag, expected in (("--provides", f"{old} = 99.0.0"), ("--obsoletes", f"{old} < 99.0.0")):
                        metadata = subprocess.check_output([*rpm_query, "-qp", flag, rpm], text=True)
                        self.assertIn(expected, metadata.splitlines())
                    payload = subprocess.check_output([*rpm_query, "-qpl", rpm], text=True)
                    unit = "/lib/systemd/system/moq-auth.service"
                    self.assertEqual(
                        sorted(payload.splitlines()),
                        [unit, f"/usr/bin/{name}", *(f"/usr/share/doc/{name}/{notice}" for notice in NOTICES)],
                    )

                    def field(config, key):
                        return subprocess.check_output(
                            [
                                "dpkg-deb",
                                "--field",
                                str(outputs[config, "deb"]),
                                key,
                            ],
                            text=True,
                        ).strip()

                    self.assertEqual(field("nfpm", "Package"), name)
                    self.assertEqual(field("nfpm", "Breaks"), f"{old} (<< 99.0.0)")
                    self.assertEqual(field("nfpm", "Replaces"), f"{old} (<< 99.0.0)")
                    self.assertEqual(field("transition", "Package"), old)
                    self.assertEqual(field("transition", "Depends"), f"{name} (>= 99.0.0)")
                    for config in ("nfpm", "transition"):
                        destination = scratch / f"{name}-{config}"
                        subprocess.run(
                            [
                                "dpkg-deb",
                                "--extract",
                                str(outputs[config, "deb"]),
                                str(destination),
                            ],
                            check=True,
                        )
                        files = sorted(p for p in destination.rglob("*") if p.is_file())
                        if config == "transition":
                            self.assertEqual(files, [])
                        else:
                            packaged = [
                                unit,
                                f"/usr/bin/{name}",
                                *(f"/usr/share/doc/{name}/{notice}" for notice in NOTICES),
                            ]
                            self.assertEqual(files, [destination / path[1:] for path in packaged])
                            self.assertEqual((destination / "usr/bin" / name).read_bytes(), binary.read_bytes())
                            for notice in NOTICES:
                                self.assertEqual(
                                    (destination / "usr/share/doc" / name / notice).read_bytes(),
                                    (ROOT / notice).read_bytes(),
                                )


class PackageRelayTest(unittest.TestCase):
    def test_packages(self):
        with tempfile.TemporaryDirectory() as directory:
            scratch = Path(directory)
            rpm_query = ["rpm", "--dbpath", str(scratch / "rpmdb")]
            subprocess.run([*rpm_query, "--initdb"], check=True)
            binary = scratch / "binary"
            binary.write_text("#!/bin/sh\necho packaged\n")
            binary.chmod(0o755)
            env = dict(os.environ, VERSION="99.0.0", ARCH="amd64", BINARY_PATH=str(binary))
            for packager in ("deb", "rpm"):
                subprocess.run(
                    [
                        "bash",
                        "sh/rs/package-nfpm.sh",
                        "packaging/moq-relay/nfpm.yaml",
                        packager,
                        str(scratch / f"relay.{packager}"),
                    ],
                    env=env,
                    cwd=ROOT,
                    check=True,
                )
            deb, rpm = str(scratch / "relay.deb"), str(scratch / "relay.rpm")

            def output(*command):
                return subprocess.check_output(command, text=True)

            # The default relay.toml asks moq-auth, which `moq` ships.
            self.assertEqual(output("dpkg-deb", "--field", deb, "Recommends").strip(), "systemd, moq")
            self.assertEqual(output(*rpm_query, "-qp", "--recommends", rpm).split(), ["systemd", "moq"])

            # Both create the user the unit runs as.
            unpacked = scratch / "deb"
            subprocess.run(["dpkg-deb", "--raw-extract", deb, str(unpacked)], check=True)
            postinstall = (ROOT / "packaging/moq-relay/postinstall.sh").read_text()
            self.assertEqual((unpacked / "DEBIAN/postinst").read_text(), postinstall)
            self.assertIn(postinstall.strip(), output(*rpm_query, "-qp", "--scripts", rpm))
            sysusers = "/usr/lib/sysusers.d/moq-relay.conf"
            self.assertIn(sysusers, output(*rpm_query, "-qpl", rpm).splitlines())
            created = [line.split()[1] for line in (unpacked / sysusers[1:]).read_text().splitlines() if line[0] == "u"]
            unit = (unpacked / "lib/systemd/system/moq-relay.service").read_text().splitlines()
            self.assertEqual([f"User={name}" for name in created], [line for line in unit if line.startswith("User=")])


if __name__ == "__main__":
    unittest.main()
