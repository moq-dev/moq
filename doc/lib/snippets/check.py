"""Type-check guide and README fences from the repository root. Never execute examples.

Run python3 doc/lib/snippets/check.py rust or ts (after just js install frozen).
Each @@ path#N section supplies inputs to one fence, numbered from one per language.
For Rust the first line lists function parameters, followed by imports and helpers.
Use // items on the first line for module-level examples such as tests.
"""

import argparse
import json
import re
import shutil
import subprocess
import sys
from pathlib import Path

HERE = Path(__file__).parent


def samples(lang):
    # Count only this language's fences, so prose edits never invalidate a prelude.
    tree, tags = ("rs", ("rust", "rs")) if lang == "rust" else ("js", ("ts", "typescript"))
    files = subprocess.check_output(
        [
            "git",
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "README.md",
            "doc/*.md",
            f"{tree}/*/README.md",
        ],
        encoding="utf-8",
    )
    for path in files.splitlines():
        if not Path(path).is_file():
            continue
        number = 0
        lines = iter(enumerate(Path(path).read_text(encoding="utf-8").splitlines(), 1))
        for line, opening in lines:
            fence = re.fullmatch(r"\s*(`{3,}|~{3,})\s*(.*)", opening)
            if not fence:
                continue
            marker, info = fence.groups()
            body = []
            for _, content in lines:
                if re.fullmatch(rf"\s*{marker}{marker[0]}*\s*", content):
                    break
                body.append(content)
            else:
                raise ValueError(f"{path}:{line}: unclosed fence")
            if re.split(r"[\s,:{]", info, maxsplit=1)[0] in tags:
                number += 1
                yield f"{path}#{number}", line, "\n".join(body)


def check(lang, tmp):
    # Prelude sections name the example within a page. Fail on a stale reference.
    sections = (HERE / f"{lang}.txt").read_text(encoding="utf-8").split("@@ ")[1:]
    preludes = {}
    for section in sections:
        key, prefix = section.split("\n", 1)
        if key in preludes:
            raise ValueError(f"{lang}: duplicate prelude for {key}")
        preludes[key] = prefix
    locations = {}
    modules = []
    for key, line, body in samples(lang):
        path = key.split("#")[0]
        prefix = preludes.pop(key, "")
        name = f"sample{len(locations)}"
        if lang == "rust":
            modules.append(f"mod {name};")
            if not prefix.startswith("// items"):
                params, _, prefix = prefix.partition("\n")
                prefix += "use super::*;\n"
                prefix += f"async fn example({params}) -> Result<()> {{\n"
                body += "\nOk(())\n}"
            name += ".rs"
        else:
            prefix += "export {}\n"
            name += ".ts"
        locations[name] = (path, line, prefix.count("\n"))
        (tmp / name).write_text(prefix + body + "\n", encoding="utf-8")
    if preludes or not locations:
        raise ValueError(f"{lang}: {len(locations)} examples, unmatched preludes: {list(preludes)}")

    if lang == "rust":
        (tmp / "lib.rs").write_text(
            "#![allow(unused, unreachable_code)]\nuse anyhow::Result;\n" + "\n".join(modules), encoding="utf-8"
        )
        # Profile settings participate in Cargo's cache key, even with a shared target directory.
        tables = re.split(r"(?m)(?=^\[)", Path("Cargo.toml").read_text(encoding="utf-8"))
        profiles = "".join(table for table in tables if table.startswith(("[profile.dev]", "[profile.dev.")))
        (tmp / "Cargo.toml").write_text(
            (HERE / "rust.toml").read_text(encoding="utf-8") + "\n" + profiles, encoding="utf-8"
        )
        shutil.copy("Cargo.lock", tmp)
        metadata = subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version=1"])
        command = [
            "cargo",
            "check",
            "--tests",
            "--manifest-path",
            str(tmp / "Cargo.toml"),
            "--target-dir",
            json.loads(metadata)["target_directory"],
            "--message-format=short",
        ]
    else:
        shutil.copy(HERE / "tsconfig.template.json", tmp / "tsconfig.json")
        command = ["bun", "check", "--no-script", "-p", str(tmp), "--pretty", "false"]

    result = subprocess.run(command, encoding="utf-8", stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    def location(match):
        path, line, extra = locations[match[1]]
        row = int(match[2]) - extra
        return f"{path}:{line + max(row, 0)}:{match[3]}"

    print(
        re.sub(
            rf"(?m)^(?:{re.escape(tmp.as_posix())}/)?(sample\d+\.(?:rs|ts))[:(](\d+)[:,](\d+)\)?",
            location,
            result.stdout.replace("\\", "/"),
        ),
        end="",
    )
    print(f"{lang}: {len(locations)} examples")
    return result.returncode


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("language", choices=["rust", "ts"])
    args = parser.parse_args()
    # Diagnostics quote Unicode, which a Windows pipe's locale encoding refuses.
    sys.stdout.reconfigure(encoding="utf-8")
    tmp = Path(".tmp/rs-snippets" if args.language == "rust" else ".tmp/ts-snippets")
    tmp.mkdir(parents=True, exist_ok=True)
    # Direct invocations share the same stable paths. Keep the lock until
    # the compiler has finished reading the generated examples.
    with (tmp / ".lock").open("w") as lock:
        if sys.platform == "win32":
            import msvcrt

            msvcrt.locking(lock.fileno(), msvcrt.LK_LOCK, 1)
        else:
            import fcntl

            fcntl.flock(lock, fcntl.LOCK_EX)
        suffix = ".rs" if args.language == "rust" else ".ts"
        for path in tmp.glob(f"sample*{suffix}"):
            path.unlink()
        sys.exit(check(args.language, tmp))
