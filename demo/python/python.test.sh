#!/usr/bin/env bash
# Exercise the demo entry points in a disposable checkout without fetching wheels.
set -euo pipefail
demo="$1"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
repo="$(cd "$tmp" && pwd -P)"
root="$(cd "$(dirname "$0")/.." && pwd)"
worker="$repo/demo/${demo#"$root"/}"
mkdir -p "$worker" "$repo/bin" "$repo/.venv/bin"
cp "$demo"/{python,venv}.sh "$worker/"
cp -R "$(dirname "$0")" "$repo/demo/python"
export PATH="$repo/bin:$PATH" PYTHONPATH=/devshell LD_LIBRARY_PATH=/existing

cat >"$repo/bin/uv" <<'EOF'
#!/usr/bin/env bash
set -eu
test "${PYTHONPATH-unset}" = ""
printf '%s\n' "$*"
EOF
cat >"$repo/.venv/bin/maturin" <<'EOF'
#!/usr/bin/env bash
printf '%s %s %s\n' "$PWD" "$VIRTUAL_ENV" "$*"
EOF
chmod +x "$repo/bin/uv" "$repo/.venv/bin/maturin"
venv="$worker/.venv"
"$worker/venv.sh" >"$tmp/build"
grep -Fxq "venv --allow-existing --python 3.12 $venv" "$tmp/build"
grep -Fxq "pip install --python $venv/bin/python --quiet -e $worker" "$tmp/build"
grep -Fxq "$repo $venv develop --locked --release --uv" "$tmp/build"
grep -Fxq "pip install --python $venv/bin/python --quiet --no-deps -e $repo/py/moq-rs" "$tmp/build"

mkdir -p "$venv/bin"
cat >"$venv/bin/python" <<'EOF'
#!/usr/bin/env bash
set -eu
test "$#" = 2 && test "$1" = -m && test "$2" = "two words" || exit 1
printf '%s|%s|%s\n' "$PYTHONPATH" "$LD_LIBRARY_PATH" "${SSL_CERT_FILE:-}"
EOF
cat >"$repo/bin/uname" <<'EOF'
#!/usr/bin/env bash
echo "$OS_NAME"
EOF
cat >"$repo/bin/g++" <<'EOF'
#!/usr/bin/env bash
case "$1" in
-print-file-name=libstdc++.so.6) echo /gcc/lib/libstdc++.so.6 ;;
*) echo "${1#-print-file-name=}" ;;
esac
EOF
chmod +x "$venv/bin/python" "$repo/bin/uname" "$repo/bin/g++"
export OS_NAME=Linux SSL_CERT_FILE=/custom/ca.pem
test "$("$worker/python.sh" -m "two words")" = '|/gcc/lib:/existing|/custom/ca.pem'
cat >"$repo/bin/g++" <<'EOF'
#!/usr/bin/env bash
echo "${1#-print-file-name=}"
EOF
if "$worker/python.sh" -m "two words" 2>/dev/null; then
    echo "ran without locating libstdc++ or libz" >&2
    exit 1
fi

export OS_NAME=Darwin
test "$("$worker/python.sh" -m "two words")" = '|/existing|/custom/ca.pem'
unset SSL_CERT_FILE
for bundle in /etc/ssl/certs/ca-bundle.crt /etc/ssl/certs/ca-certificates.crt; do
    if [[ -r "$bundle" ]]; then
        test "$("$worker/python.sh" -m "two words")" = "|/existing|$bundle"
        break
    fi
done
