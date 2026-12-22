#!/usr/bin/env bash
# Model-check the ring, then check that the model catches each way of breaking it.
#
# Each mutant edits a copy of ring.rs and must fail; the real file must pass.
set -euo pipefail
cd "$(dirname "$0")"
real=../../rs/moq-net/src/model/track/ring.rs
export RUSTFLAGS="--cfg loom"
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT

build() { # name, perl edit
	mkdir -p "$out/$1/src"
	cp Cargo.toml Cargo.lock "$out/$1/"
	cp src/*.rs "$out/$1/src/"
	cp "$real" "$out/$1/src/ring.rs"
	sed -i 's|^#\[path = .*ring.rs"\]$||' "$out/$1/src/lib.rs"
	[[ -z $2 ]] || perl -0pi -e "$2" "$out/$1/src/ring.rs"
	if [[ -n $2 ]] && cmp -s "$real" "$out/$1/src/ring.rs"; then
		echo "$1: the edit no longer applies" >&2
		return 1
	fi
	CARGO_TARGET_DIR=$PWD/target/mutants cargo test --quiet --no-run --message-format=json \
		--manifest-path "$out/$1/Cargo.toml" 2>"$out/$1/build" |
		sed -n 's/.*"executable":"\([^"]*\)".*/\1/p' >"$out/$1/path" || { cat "$out/$1/build" >&2; return 1; }
	cp "$(cat "$out/$1/path")" "$out/$1/test"
}

tests=(a_follower_reads_everything every_worker_reads_everything a_leaving_leader_strands_nobody a_follower_reads_an_open_log)

build real ''
build no-relay 's/(fn relay\(&self\) \{\n)(\t\tif !self\.pending)/$1\t\tif true { self.pending.swap(false, Ordering::AcqRel); return; }\n$2/'
build no-recheck 's/if self\.is_empty\(\) && !self\.shard\.pending\.load\(Ordering::Acquire\)/if true/'
build no-hand-off 's/if leads \{\n\t\t\t\/\/ A swap/if false {\n\t\t\t\/\/ A swap/'
build store-clear 's/pending\.swap\(false, Ordering::AcqRel\);\n\t\t\tself\.shard\.wake_all/pending.store(false, Ordering::Release);\n\t\t\tself.shard.wake_all/'
build close-first 's/Some\(self\.take\(\)\.map_or\(Next::Closed, Next::Entry\)\)/Some(Next::Closed)/'
build relaxed-mark 's/swap\((true|false), Ordering::AcqRel\)/swap($1, Ordering::Relaxed)/g'

fail=0
for t in "${tests[@]}"; do
	timeout 600 "$out/real/test" "$t" >"$out/real/$t.log" 2>&1 &
	pids+=($!)
done
for m in no-relay no-recheck no-hand-off store-clear close-first relaxed-mark; do
	(
		for t in "${tests[@]}"; do
			code=0
			timeout 120 "$out/$m/test" "$t" >"$out/$m/$t.log" 2>&1 || code=$?
			if [[ $code != 0 && $code != 124 ]]; then
				echo "mutant $m: caught by $t: $(grep -m1 -oE 'deadlock|an entry was skipped[a-z, ]*|the log closed over an unread entry|Causality violation[^.]*' "$out/$m/$t.log" || echo "exit $code")"
				exit 0
			fi
		done
		echo "mutant $m: SURVIVED"
		exit 1
	) &
	mutants+=($!)
done
for i in "${!tests[@]}"; do
	wait "${pids[$i]}" && echo "real ${tests[$i]}: pass" || { echo "real ${tests[$i]}: FAIL"; tail -20 "$out/real/${tests[$i]}.log"; fail=1; }
done
for p in "${mutants[@]}"; do wait "$p" 2>/dev/null || fail=1; done
exit $fail
