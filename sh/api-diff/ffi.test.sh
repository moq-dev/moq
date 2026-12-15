#!/usr/bin/env bash
# Tests sh/api-diff/ffi.sh baseline release selection against a fake `gh` and
# minimal toolchain stubs (no network, no Cargo, no GCC).
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ffi_sh="$script_dir/ffi.sh"

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mkdir -p "$tmp/bin" "$tmp/libmoq-out/include" "$tmp/tar-c/libmoq/include" "$tmp/tar-ffi/lib"
printf 'int moq_version(void);\n' >"$tmp/libmoq-out/include/moq.h"
printf 'int moq_version(void);\n' >"$tmp/tar-c/libmoq/include/moq.h"
printf 'fake-so\n' >"$tmp/libmoq_ffi.so"
printf 'fake-so\n' >"$tmp/tar-ffi/lib/libmoq_ffi.so"
tar -czf "$tmp/c.tar.gz" -C "$tmp/tar-c" libmoq/include/moq.h
tar -czf "$tmp/ffi.tar.gz" -C "$tmp/tar-ffi" lib/libmoq_ffi.so

cat >"$tmp/bin/gcc" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
if [[ "${1:-}" == --version ]]; then
    echo "gcc (GCC) 14.0.0 Free Software Foundation"
    exit 0
fi
in=
out=
while [[ $# -gt 0 ]]; do
    case "$1" in
        -x) shift 2 ;;
        -o) out=$2; shift 2 ;;
        -*) shift ;;
        *) in=$1; shift ;;
    esac
done
cp "$in" "$out"
EOF

cat >"$tmp/bin/cargo" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-}" in
    check)
        printf '{"reason":"build-script-executed","package_id":"path+file:///repo/rs/libmoq#0.22.4","out_dir":"%s/libmoq-out"}\n' "$FAKE_TMP"
        ;;
    build-ffi)
        printf '{"reason":"compiler-artifact","target":{"name":"moq_ffi"},"filenames":["%s/libmoq_ffi.so"]}\n' "$FAKE_TMP"
        ;;
    *)
        echo "unexpected cargo args: $*" >&2
        exit 1
        ;;
esac
EOF

cat >"$tmp/bin/uniffi-bindgen-cpp" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
out_dir=
while [[ $# -gt 0 ]]; do
    case "$1" in
        --out-dir) out_dir=$2; shift 2 ;;
        *) shift ;;
    esac
done
mkdir -p "$out_dir"
printf 'namespace moq {}\n' >"$out_dir/moq.hpp"
EOF

cat >"$tmp/bin/gh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
case "${1:-} ${2:-}" in
    "api repos/moq-dev/moq/releases"*)
        url=$2
        page=1
        if [[ "$url" =~ [?\&]page=([0-9]+) ]]; then
            page=${BASH_REMATCH[1]}
        fi
        printf 'api page=%s\n' "$page" >>"$FAKE_LOG"
        if [[ -f "$FAKE_PAGES/page-$page.json" ]]; then
            cat "$FAKE_PAGES/page-$page.json"
        else
            echo '[]'
        fi
        ;;
    "release download")
        tag=$3
        shift 3
        pattern=
        dir=
        while [[ $# -gt 0 ]]; do
            case "$1" in
                --pattern) pattern=$2; shift 2 ;;
                --dir) dir=$2; shift 2 ;;
                *) shift ;;
            esac
        done
        printf 'download %s %s\n' "$tag" "$pattern" >>"$FAKE_LOG"
        names=$(jq -s -r --arg tag "$tag" '
            add[] | select(.tag_name == $tag) | .assets[]? | select((.state // "uploaded") == "uploaded") | .name
        ' "$FAKE_PAGES"/page-*.json)
        matched=()
        while IFS= read -r name; do
            [[ -n "$name" ]] || continue
            # shellcheck disable=SC2053
            if [[ "$name" == $pattern ]]; then
                matched+=("$name")
            fi
        done <<<"$names"
        if ((${#matched[@]} == 0)); then
            echo "no assets match the file pattern" >&2
            exit 1
        fi
        for name in "${matched[@]}"; do
            if [[ "$tag" == libmoq-v* ]]; then
                cp "$FAKE_TMP/c.tar.gz" "$dir/$name"
            else
                cp "$FAKE_TMP/ffi.tar.gz" "$dir/$name"
            fi
        done
        ;;
    *)
        echo "unexpected gh args: $*" >&2
        exit 1
        ;;
esac
EOF

chmod +x "$tmp/bin/gcc" "$tmp/bin/cargo" "$tmp/bin/uniffi-bindgen-cpp" "$tmp/bin/gh"

fail=0

assert_eq() {
    local label=$1 want=$2 got=$3
    if [[ "$got" != "$want" ]]; then
        echo "FAIL ($label): want '$want', got '$got'" >&2
        fail=1
    fi
}

reset_case() {
    rm -rf "$tmp/pages" "$tmp/out" "$tmp/cache" "$tmp/log" "$tmp/err"
    mkdir -p "$tmp/pages"
    : >"$tmp/log"
}

run_ffi() {
    PATH="$tmp/bin:$PATH" XDG_CACHE_HOME="$tmp/cache" FAKE_PAGES="$tmp/pages" FAKE_LOG="$tmp/log" FAKE_TMP="$tmp" \
        "$ffi_sh" "$tmp/out" 2>"$tmp/err"
}

# 1. Skips newer incomplete releases (missing required Linux archive) and selects the previous complete release.
reset_case
cat >"$tmp/pages/page-1.json" <<'JSON'
[
  {
    "tag_name": "moq-ffi-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [
      {"name": "moq-ffi-0.22.4-swift-ffi.tar.gz", "state": "uploaded"},
      {"name": "MoqFFI.xcframework.zip", "state": "uploaded"},
      {"name": "SHA256SUMS", "state": "uploaded"}
    ]
  },
  {
    "tag_name": "libmoq-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [
      {"name": "moq-0.22.4-x86_64-pc-windows-msvc.zip", "state": "uploaded"},
      {"name": "SHA256SUMS", "state": "uploaded"}
    ]
  },
  {
    "tag_name": "moq-ffi-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [
      {"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"},
      {"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz.sha256", "state": "uploaded"}
    ]
  },
  {
    "tag_name": "libmoq-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [
      {"name": "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"},
      {"name": "SHA256SUMS", "state": "uploaded"}
    ]
  }
]
JSON
if run_ffi; then
    want_tsv=$'moq.h\t0.22.3\tmoq.h\nmoq-ffi (UniFFI)\t0.22.3\tmoq-ffi.hpp'
    assert_eq "incomplete: surfaces.tsv" "$want_tsv" "$(cat "$tmp/out/surfaces.tsv")"
    assert_eq "incomplete: single API call" "1" "$(grep -c '^api ' "$tmp/log" || true)"
    grep -q 'skipping incomplete release moq-ffi-v0.22.4' "$tmp/err" || {
        echo "FAIL (incomplete): missing skip warning for moq-ffi-v0.22.4" >&2
        fail=1
    }
    grep -q 'skipping incomplete release libmoq-v0.22.4' "$tmp/err" || {
        echo "FAIL (incomplete): missing skip warning for libmoq-v0.22.4" >&2
        fail=1
    }
else
    echo "FAIL (incomplete): ffi.sh exited non-zero: $(cat "$tmp/err")" >&2
    fail=1
fi

# 2. Skips drafts, prereleases, non-uploaded assets, and .sha256 lookalikes.
reset_case
cat >"$tmp/pages/page-1.json" <<'JSON'
[
  {
    "tag_name": "libmoq-v0.22.5",
    "draft": true,
    "prerelease": false,
    "assets": [{"name": "moq-0.22.5-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "libmoq-v0.22.5-rc.1",
    "draft": false,
    "prerelease": true,
    "assets": [{"name": "moq-0.22.5-rc.1-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "libmoq-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-0.22.4-x86_64-unknown-linux-gnu.tar.gz", "state": "starter"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.5",
    "draft": true,
    "prerelease": false,
    "assets": [{"name": "moq-ffi-default-0.22.5-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.5-rc.1",
    "draft": false,
    "prerelease": true,
    "assets": [{"name": "moq-ffi-default-0.22.5-rc.1-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-ffi-default-0.22.4-x86_64-unknown-linux-gnu.tar.gz.sha256", "state": "uploaded"}]
  },
  {
    "tag_name": "libmoq-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  }
]
JSON
if run_ffi; then
    want_tsv=$'moq.h\t0.22.3\tmoq.h\nmoq-ffi (UniFFI)\t0.22.3\tmoq-ffi.hpp'
    assert_eq "draft/pre/starter/sha256: surfaces.tsv" "$want_tsv" "$(cat "$tmp/out/surfaces.tsv")"
else
    echo "FAIL (draft/pre/starter/sha256): ffi.sh exited non-zero: $(cat "$tmp/err")" >&2
    fail=1
fi

# 3. Paginates to page 2 when page 1 (100 releases) has no complete release for a surface.
reset_case
jq -n '[
    {
        "tag_name": "moq-ffi-v0.22.4",
        "draft": false,
        "prerelease": false,
        "assets": [{"name": "MoqFFI.xcframework.zip", "state": "uploaded"}]
    }
] + [
    range(99) | {
        "tag_name": "moq-relay-v0.22.\(.)",
        "draft": false,
        "prerelease": false,
        "assets": []
    }
]' >"$tmp/pages/page-1.json"
cat >"$tmp/pages/page-2.json" <<'JSON'
[
  {
    "tag_name": "libmoq-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  }
]
JSON
if run_ffi; then
    want_tsv=$'moq.h\t0.22.3\tmoq.h\nmoq-ffi (UniFFI)\t0.22.3\tmoq-ffi.hpp'
    assert_eq "pagination: surfaces.tsv" "$want_tsv" "$(cat "$tmp/out/surfaces.tsv")"
    assert_eq "pagination: API calls" "2" "$(grep -c '^api ' "$tmp/log" || true)"
else
    echo "FAIL (pagination): ffi.sh exited non-zero: $(cat "$tmp/err")" >&2
    fail=1
fi

# 4a. Fails loud when no moq-ffi release carries the required asset.
reset_case
cat >"$tmp/pages/page-1.json" <<'JSON'
[
  {
    "tag_name": "libmoq-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "MoqFFI.xcframework.zip", "state": "uploaded"}]
  }
]
JSON
if run_ffi; then
    echo "FAIL (missing moq-ffi): ffi.sh succeeded without a matching moq-ffi asset" >&2
    fail=1
else
    grep -q 'moq-ffi' "$tmp/err" || {
        echo "FAIL (missing moq-ffi): stderr did not name moq-ffi: $(cat "$tmp/err")" >&2
        fail=1
    }
    assert_eq "missing moq-ffi: no download attempted" "0" "$(grep -c '^download ' "$tmp/log" || true)"
fi

# 4b. Fails loud when no libmoq release carries the required asset.
reset_case
cat >"$tmp/pages/page-1.json" <<'JSON'
[
  {
    "tag_name": "libmoq-v0.22.4",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "SHA256SUMS", "state": "uploaded"}]
  },
  {
    "tag_name": "moq-ffi-v0.22.3",
    "draft": false,
    "prerelease": false,
    "assets": [{"name": "moq-ffi-default-0.22.3-x86_64-unknown-linux-gnu.tar.gz", "state": "uploaded"}]
  }
]
JSON
if run_ffi; then
    echo "FAIL (missing libmoq): ffi.sh succeeded without a matching libmoq asset" >&2
    fail=1
else
    grep -q 'libmoq' "$tmp/err" || {
        echo "FAIL (missing libmoq): stderr did not name libmoq: $(cat "$tmp/err")" >&2
        fail=1
    }
    assert_eq "missing libmoq: no download attempted" "0" "$(grep -c '^download ' "$tmp/log" || true)"
fi

if ((fail)); then
    exit 1
fi
echo "ffi.sh: ok"
