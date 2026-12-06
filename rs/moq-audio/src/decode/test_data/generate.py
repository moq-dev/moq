"""Regenerate encoded vectors and independent FFmpeg-native PCM references.

Usage: nix develop --command python3 rs/moq-audio/src/decode/test_data/generate.py SOURCE.wav
       nix develop --command python3 rs/moq-audio/src/decode/test_data/generate.py --apple SOURCE.wav
See README.md for the source recording, license and pinned tool version.

`--apple` regenerates only the HE-AAC vectors, on macOS: FFmpeg has no free
HE-AAC encoder, so Apple's afconvert encodes them, and FFmpeg still decodes
every reference.
"""

import hashlib
import subprocess
import sys
import tempfile
from pathlib import Path

out = Path(__file__).resolve().parent
CMAF = ["-movflags", "empty_moov+frag_every_frame+default_base_moof"]


def ff(*args):
    subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-nostdin", "-y", *map(str, args)],
        check=True,
    )


def reference(decoder, name, extension):
    # Input-side codec selection forces FFmpeg's native decoder.
    ff("-c:a", decoder, "-i", out / f"{name}.{extension}", "-f", "f32le", out / f"{name}.f32")


apple = sys.argv[1] == "--apple"
source = Path(sys.argv[-1])
expected = "9c2146638c3acba0c05643d18ee3a03fd2d5c167f89cf160579f97266b368cd2"
if hashlib.sha256(source.read_bytes()).hexdigest() != expected:
    raise SystemExit("source recording does not match README.md SHA-256")

if apple:
    # Speech, which aligns unambiguously where periodic tones would not. afconvert writes
    # the backward-compatible signaling: an AAC-LC AudioSpecificConfig with an SBR (and
    # for v2, PS) sync extension.
    with tempfile.TemporaryDirectory() as tmp:
        wav = Path(tmp) / "speech.wav"
        ff("-i", source, "-ss", "10", "-t", "0.4", "-ac", "2", "-ar", "48000", "-c:a", "pcm_s16le", wav)
        for name, format, bitrate in [("aac-he", "aach", 64000), ("aac-hev2", "aacp", 32000)]:
            m4a = Path(tmp) / f"{name}.m4a"
            subprocess.run(["afconvert", "-f", "mp4f", "-d", format, "-b", str(bitrate), wav, m4a], check=True)
            ff("-i", m4a, "-c", "copy", *CMAF, out / f"{name}.mp4")
            reference("aac", name, "mp4")
    raise SystemExit


# Each channel carries a distinct stepped frequency.
for rate in [44100, 48000]:
    expr = "|".join(f"0.4*sin(2*PI*({frequency}+if(gte(t,0.2),{frequency},0))*t)" for frequency in [400, 1000])
    name = f"aac-{rate}-stereo"
    ff(
        "-f",
        "lavfi",
        "-i",
        f"aevalsrc='{expr}':s={rate}:d=0.4",
        "-c:a",
        "aac",
        "-b:a",
        "128k",
        "-movflags",
        "empty_moov+frag_every_frame+default_base_moof",
        out / f"{name}.mp4",
    )
    ff("-c:a", "aac", "-i", out / f"{name}.mp4", "-f", "f32le", out / f"{name}.f32")

# Each 5.1 channel carries its own tone in the canonical order (FL FR FC LFE SL SR), so
# comparing waveforms checks where the decoder puts every speaker.
expr = "|".join(f"0.3*sin(2*PI*{frequency}*t)" for frequency in [400, 700, 1000, 80, 1300, 1600])

# The supported TS path carries family-one 5.1 mapping; CMAF ingest only accepts family zero.
ff(
    "-f",
    "lavfi",
    "-i",
    f"aevalsrc={expr}:s=48000:d=0.4:c=5.1",
    "-c:a",
    "libopus",
    "-b:a",
    "256k",
    "-mapping_family",
    "1",
    "-f",
    "mpegts",
    out / "opus-surround.ts",
)
ff("-c:a", "opus", "-i", out / "opus-surround.ts", "-f", "f32le", out / "opus-surround.f32")

for codec, rate, encoder in [("aac", 44100, "aac"), ("opus", 48000, "libopus")]:
    name = f"{codec}-speech"
    ff(
        "-i",
        source,
        "-ss",
        "10",
        "-t",
        "0.4",
        "-ac",
        "1",
        "-ar",
        rate,
        "-c:a",
        encoder,
        "-b:a",
        "64k",
        "-movflags",
        "empty_moov+frag_every_frame+default_base_moof",
        out / f"{name}.mp4",
    )
    # Input-side codec selection forces the native decoder, not libopus or Symphonia.
    ff("-c:a", codec, "-i", out / f"{name}.mp4", "-f", "f32le", out / f"{name}.f32")

# Platform-decoded codecs: multichannel AAC-LC, the TS bridge's Dolby and MPEG audio, and FLAC.
surround = f"aevalsrc={expr}:s=48000:d=0.2:c=5.1(side)"
ff("-f", "lavfi", "-i", surround, "-c:a", "aac", "-b:a", "384k", *CMAF, out / "aac-surround.mp4")
reference("aac", "aac-surround", "mp4")
for codec in ["ac3", "eac3"]:
    ff("-f", "lavfi", "-i", surround, "-c:a", codec, "-b:a", "384k", "-f", "mpegts", out / f"{codec}-surround.ts")
    reference(codec, f"{codec}-surround", "ts")

stereo = "|".join(f"0.4*sin(2*PI*{frequency}*t)" for frequency in [400, 1000])
# FLV, as RTMP carries it: MPEG-TS bridges MPEG audio as MP2 only.
ff(
    "-f",
    "lavfi",
    "-i",
    f"aevalsrc={stereo}:s=44100:d=0.4",
    "-c:a",
    "libmp3lame",
    "-b:a",
    "128k",
    "-f",
    "flv",
    out / "mp3-stereo.flv",
)
reference("mp3float", "mp3-stereo", "flv")
ff("-f", "lavfi", "-i", f"aevalsrc={stereo}:s=48000:d=0.4", "-c:a", "flac", *CMAF, out / "flac-stereo.mp4")
reference("flac", "flac-stereo", "mp4")
