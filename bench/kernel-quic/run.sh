#!/usr/bin/env bash
# Builds kquic, the VM, and kuic's quic-bench, runs the matrix in the VM, and summarizes it.
#
#     bench/kernel-quic/run.sh [OUT]     # KQ_ONLY=REGEX narrows the matrix by case name,
#                                        # KQ_REPS=N repeats it (default 3)
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
out=${1:-$root/.tmp/kernel-quic/$(date +%Y%m%d-%H%M%S)}

if [[ ! -w /dev/kvm ]]; then
    echo "kernel-quic: needs KVM (/dev/kvm)" >&2
    exit 1
fi

# The profiling profile is release with symbols, so the perf cases can name kuic's functions.
kuic=$(cargo build --profile profiling --locked -p moq-tokio --example quic-bench \
    --message-format=json-render-diagnostics |
    jq -r 'select(.reason == "compiler-artifact" and .target.name == "quic-bench") | .executable')

# The bench's Nix files are imported by path, so they need not be committed to build.
driver=$(nix build --impure --no-link --print-out-paths --expr "
	let
		flake = builtins.getFlake \"git+file://$root\";
		pkgs = flake.inputs.nixpkgs.legacyPackages.\${builtins.currentSystem};
	in (import $root/bench/kernel-quic { inherit pkgs; }).vm.driver")

mkdir -p "$out"
# The driver keeps VM state, and the virtiofsd sockets inside it, under XDG_RUNTIME_DIR (else
# TMPDIR): a fresh one per run, so no disk or results carry over, and a short one, since a socket
# path inside the checkout's .tmp/ runs past the 108 bytes a Unix socket allows.
vm=$(mktemp -d "${XDG_RUNTIME_DIR:-/run/user/$(id -u)}/kq.XXXXXX")
trap 'rm -rf "$vm"' EXIT
# The VM's vCPUs share the host, so record what else it was running.
cat /proc/loadavg >"$out/host-load-before"
KQ_BIN=$kuic XDG_RUNTIME_DIR=$vm TMPDIR=$vm bench/lock.sh "$driver/bin/nixos-test-driver" --output_directory "$out"
cat /proc/loadavg >"$out/host-load-after"
python3 bench/kernel-quic/summarize.py "$out/results" | tee "$out/summary.md"
echo "kernel-quic: results in $out" >&2
