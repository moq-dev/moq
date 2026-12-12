#!/usr/bin/env bash
# Offline regression for python.sh's loader environment.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

cp "$here/python.sh" "$scratch/python.sh"
mkdir -p "$scratch/.venv/bin" "$scratch/bin"

cat >"$scratch/.venv/bin/python" <<'EOF'
#!/usr/bin/env bash
printf '%s|%s|%s\n' "$PYTHONPATH" "$LD_LIBRARY_PATH" "${SSL_CERT_FILE:-}"
EOF
chmod +x "$scratch/.venv/bin/python"

# Run as Linux, where manylinux wheels need the loader path.
printf '#!/usr/bin/env bash\necho Linux\n' >"$scratch/bin/uname"
chmod +x "$scratch/bin/uname"

# A compiler that places libstdc++ but not libz, as the devshell's does.
cat >"$scratch/bin/g++" <<'EOF'
#!/usr/bin/env bash
case "$1" in
-print-file-name=libstdc++.so.6) echo /gcc/lib/libstdc++.so.6 ;;
*) echo "${1#-print-file-name=}" ;;
esac
EOF
chmod +x "$scratch/bin/g++"

actual="$(PATH="$scratch/bin:$PATH" PYTHONPATH=/devshell LD_LIBRARY_PATH=/existing SSL_CERT_FILE=/custom/ca.pem "$scratch/python.sh")"
expected="|/gcc/lib:/existing|/custom/ca.pem"
if [[ "$actual" != "$expected" ]]; then
    echo "python.test: expected $expected, got $actual" >&2
    exit 1
fi

# A compiler that places neither is refused rather than run against the host's.
cat >"$scratch/bin/g++" <<'EOF'
#!/usr/bin/env bash
echo "${1#-print-file-name=}"
EOF
if PATH="$scratch/bin:$PATH" "$scratch/python.sh" >/dev/null 2>&1; then
    echo "python.test: ran without locating libstdc++ or libz" >&2
    exit 1
fi

# macOS wheels need no loader path, so no compiler is consulted.
printf '#!/usr/bin/env bash\necho Darwin\n' >"$scratch/bin/uname"
actual="$(PATH="$scratch/bin:$PATH" PYTHONPATH=/devshell LD_LIBRARY_PATH=/existing SSL_CERT_FILE=/custom/ca.pem "$scratch/python.sh")"
expected="|/existing|/custom/ca.pem"
if [[ "$actual" != "$expected" ]]; then
    echo "python.test: on Darwin expected $expected, got $actual" >&2
    exit 1
fi

echo "python.test: ok"
