#!/usr/bin/env bash
# Builds kquic, the VM, and kuic's quic-bench, runs the matrix in the VM, and summarizes it.
#
#     bench/kernel-quic/run.sh [OUT]     # KQ_ONLY=REGEX narrows the matrix by case name
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
out=${1:-$root/.tmp/kernel-quic/$(date +%Y%m%d-%H%M%S)}

if [[ ! -w /dev/kvm ]]; then
	echo "kernel-quic: needs KVM (/dev/kvm)" >&2
	exit 1
fi

kuic=$(cargo build --release --locked -p moq-tokio --example quic-bench \
	--message-format=json-render-diagnostics |
	jq -r 'select(.reason == "compiler-artifact" and .target.name == "quic-bench") | .executable')

# The bench's Nix files are imported by path, so they need not be committed to build.
driver=$(nix build --impure --no-link --print-out-paths --expr "
	let
		flake = builtins.getFlake \"git+file://$root\";
		pkgs = flake.inputs.nixpkgs.legacyPackages.\${builtins.currentSystem};
	in (import $root/bench/kernel-quic { inherit pkgs; }).vm.driver")

mkdir -p "$out"
# The driver keeps VM state and its shared directory under XDG_RUNTIME_DIR (else TMPDIR);
# a fresh one per run, so no disk or results carry over.
mkdir -p "$out/vm"
KQ_BIN=$kuic XDG_RUNTIME_DIR=$out/vm TMPDIR=$out/vm bench/lock.sh "$driver/bin/nixos-test-driver" --output_directory "$out"
python3 bench/kernel-quic/summarize.py "$out/results" | tee "$out/summary.md"
echo "kernel-quic: results in $out" >&2
