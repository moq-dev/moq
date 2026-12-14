"""Exercise byte casts under the same Cargo package selection as just ci."""

import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("c_char.py").resolve()


class CastTest(unittest.TestCase):
    def test_selected_crate(self):
        with tempfile.TemporaryDirectory() as root:
            src = Path(root, "rs/moq-audio/src")
            src.mkdir(parents=True)
            file = src / "lib.rs"
            file.write_text("""\
fn id(cid: &TUID) { let _ = cid[0] as u8; }
fn bytes(chars: &[c_char]) { chars.iter().map(|&c| c as u8); }
fn raw(c: std::ffi::c_char) { let _ = c as i8; }
fn cuda(ctx: &CudaContext) { let actual = ctx.uuid()?; actual.bytes.map(|b| b as u8); }
fn vst(info: &PClassInfo) { let _ = info.name[0] as u8; }
fn alias(c: char8) { let _ = c as i8; }
fn local(cid: &TUID) { let byte = cid[1]; let _ = byte as u8; }
fn widened(c: c_char) { let _ = i32::from(c) as u8; }
fn length(chars: &[c_char]) { chars.iter().position(|&c| c == 0).map_or(0, |len| len as u8); }
fn unrelated(c: usize) { let _ = c as u8; }
fn portable(c: c_char) { let _ = c.to_ne_bytes()[0]; } // c as u8
""")

            def check(crate: str):
                package = f"path+file:///repo/rs/{crate}#0.22.0"
                return subprocess.run(
                    ["python3", SCRIPT, "--package", package], cwd=root, capture_output=True, text=True
                )

            self.assertEqual(check("moq-net").returncode, 0)
            result = check("moq-audio")
            self.assertEqual(result.returncode, 1)
            self.assertEqual([line.split(":")[1] for line in result.stderr.splitlines()], [str(n) for n in range(1, 8)])


if __name__ == "__main__":
    unittest.main()
