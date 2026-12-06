#!/usr/bin/env bash
# Times Buck2 against Cargo on the kio + moq-net unit-test binaries (build only):
# cold, warm no-op, a private body edit in kio, and a public API edit in kio.
#
#   buck/bench.sh buck2   # Buck2, no remote cache
#   buck/bench.sh cargo   # the toolchain's own cargo, fresh target dir, no mbx
#   buck/bench.sh mbx     # cargo through mbx, managed target cleaned, shared store kept
#
# Each run gets its own systemd user scope so CPU counts every process it starts,
# including the Buck2 daemon's actions, which `time` on the client would miss.
set -euo pipefail

root=$(git rev-parse --show-toplevel)
cd "$root"
tool=${1:?usage: buck/bench.sh buck2|cargo|mbx}

if [[ ${2:-} != inner ]]; then
	exec systemd-run --user --scope --quiet -p CPUAccounting=yes \
		--unit="buck-spike-$tool-$$" -- "$0" "$tool" inner
fi

buck2=${BUCK2:-buck2}
raw_cargo=$(dirname "$(command -v rustc)")/cargo
cg=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)
out="$root/.tmp/bench-$tool"
mkdir -p "$out"

edited=(rs/kio/src/waiter.rs rs/kio/src/lib.rs)
restore() { git checkout -q -- "${edited[@]}"; }
trap restore EXIT

cargo_args=(test --no-run --locked -p kio -p moq-net --lib --features moq-net/fuzz)
build() {
	case $tool in
	buck2) "$buck2" build //rs/kio:kio-unittest //rs/moq-net:moq-net-unittest ;;
	cargo) CARGO_TARGET_DIR="$root/.tmp/cargo-target" "$raw_cargo" "${cargo_args[@]}" ;;
	mbx) cargo "${cargo_args[@]}" ;;
	esac
}
clean() {
	case $tool in
	buck2) "$buck2" kill && "$buck2" clean ;;
	cargo) rm -rf "$root/.tmp/cargo-target" ;;
	mbx) mbx clean "$root" ;;
	esac
}
# Which first-party crates the last step compiled.
rebuilt() {
	case $tool in
	buck2) "$buck2" log what-ran --format csv 2>/dev/null | grep -o 'root//rs/[^ ]*' | sort -u | tr '\n' ' ' ;;
	*) grep -o 'Compiling [a-z-]* ' "$out/$1.log" | awk '{print $2}' | grep -E '^(kio|kio-macros|moq-net|test-env)$' | sort -u | tr '\n' ' ' ;;
	esac
}

usage() { awk '/^usage_usec/ {print $2}' "$cg/cpu.stat"; }
step() {
	local name=$1 start_cpu start_wall
	start_cpu=$(usage)
	start_wall=$(date +%s.%N)
	build >"$out/$name.log" 2>&1
	printf '%-8s %-8s wall %7.1fs  cpu %7.1fs  rebuilt: %s\n' "$tool" "$name" \
		"$(echo "$(date +%s.%N) - $start_wall" | bc)" \
		"$(echo "($(usage) - $start_cpu) / 1000000" | bc -l)" "$(rebuilt "$name")"
}

clean >/dev/null 2>&1 || true
step cold
step noop
# A one-line body edit in a private, non-generic, non-inline kio function.
sed -i 's/const BLOCK: u64 = 1024;/const BLOCK: u64 = 1023;/' rs/kio/src/waiter.rs
step private
# A one-line public API addition to kio.
printf '\n/// Spike probe.\npub fn spike_probe() -> u32 {\n\t1\n}\n' >>rs/kio/src/lib.rs
step public
restore
build >/dev/null 2>&1
if [[ $tool == buck2 ]]; then "$buck2" kill >/dev/null 2>&1; fi
