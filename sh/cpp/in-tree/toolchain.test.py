"""A warm CMake cache is valid only for the same tools and build definitions."""

import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("toolchain.sh").resolve()


class ToolchainTest(unittest.TestCase):
    def test_reuse_and_invalidation(self):
        with tempfile.TemporaryDirectory() as directory:
            subprocess.run(["git", "init", "-q", directory], check=True)
            root = Path(directory) / "cpp"
            root.mkdir()
            env = dict(os.environ, PATH=f"{root}:{os.environ['PATH']}", CC="cc", CXX="c++", PKG_CONFIG_PATH="one")
            build = root / "moq/build"
            build.mkdir(parents=True)
            marker = build / "CMakeCache.txt"
            stamp = build / ".nix-toolchain"

            def install(tool, version):
                path = root / tool
                path.unlink(missing_ok=True)
                binary = root / f"{tool}-{version}"
                binary.touch(mode=0o755)
                path.symlink_to(binary)

            def configure(reuse):
                marker.touch()
                subprocess.run(["bash", SCRIPT], cwd=root, env=env, check=True)
                self.assertTrue(stamp.is_file())
                self.assertEqual(marker.exists(), reuse)

            tools = ("cc", "c++", "cmake", "make", "ninja", "pkg-config", "uniffi-bindgen-cpp")
            for tool in tools:
                install(tool, 1)
            configure(False)
            configure(True)
            for tool in tools:
                with self.subTest(tool=tool):
                    install(tool, 2)
                    configure(False)
                    configure(True)
            env["PKG_CONFIG_PATH"] = "two"
            configure(False)

            for name in (
                "NIX_CFLAGS_COMPILE",
                "NIX_LDFLAGS",
                "CFLAGS",
                "CXXFLAGS",
                "LDFLAGS",
                "CMAKE_C_FLAGS",
                "CMAKE_CXX_FLAGS",
            ):
                with self.subTest(flag=name):
                    env[name] = "-DCHANGED"
                    configure(False)
            for name in ("sh/cpp/in-tree/toolchain.sh", "sh/build-ffi.sh", ".cargo/config.toml"):
                with self.subTest(input=name):
                    path = root.parent / name
                    path.parent.mkdir(parents=True, exist_ok=True)
                    path.write_text("changed")
                    subprocess.run(["git", "add", name], cwd=root.parent, check=True)
                    configure(False)

            # Reconfiguring after dropping a target can leave its old executable runnable.
            definition = root / "moq/test/CMakeLists.txt"
            definition.parent.mkdir()
            definition.write_text("add_executable(probe-cxx23 probe.cpp)\n")
            subprocess.run(["git", "add", str(definition)], cwd=root, check=True)
            configure(False)
            consumers = [
                build / path
                for path in (
                    "test/probe",
                    "test-26/nested/new-client",
                    "test-17/probe",
                    "test-17/probe-cxx23",
                    "test-23/probe",
                    "test-17/interop/cpp-interop",
                )
            ]
            for consumer in consumers:
                consumer.parent.mkdir(parents=True, exist_ok=True)
                consumer.touch(mode=0o755)
            obj = build / "test-17/probe.cpp.o"
            obj.touch()
            configure(True)
            self.assertTrue(obj.exists())
            self.assertFalse(any(consumer.exists() for consumer in consumers))
            definition.write_text("")
            subprocess.run(["git", "add", str(definition)], cwd=root, check=True)
            configure(False)
            self.assertFalse(obj.exists())


if __name__ == "__main__":
    unittest.main()
