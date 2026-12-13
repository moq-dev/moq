//! Fills a relay asks while a peer stalls with a long-retention subscription.
//!
//! `fill_stalled_history` replays a `session_lite` fuzz regression
//! (`fuzz/regressions/session_lite/lite05-stalled-newest-first-refetch`): a lite-05 peer
//! subscribes newest-first with a near-unbounded max delay and never reads, so once the
//! relay fills the peer's 100 streams, every group the bystander publishes after that stays
//! owed history the cache lets go. The script then advances the clock for `retained`
//! seconds past those first 100, one group a second, so a cost that grows faster than the
//! history held shows as a rising per-group time across the cells.
//!
//! Run with `cargo bench -p moq-net --features _fuzz --bench fill`.

use std::time::Duration;

use swole::bench;

/// The fuzz input.
const INPUT: &[u8] = include_bytes!("../fuzz/regressions/session_lite/lite05-stalled-newest-first-refetch");

/// Where the input's first `Advance` starts: its version byte, then SETUP, the announce, and
/// the subscription.
const PREFIX: usize = 125;

/// The `Advance` action's opcode, which moves the clock by its operand in 100 ms ticks.
const ADVANCE: u8 = 11;

/// How many opcodes the session script reads its action byte modulo.
const KINDS: u8 = 13;

/// The streams the peer lets the relay open, each holding one group the relay delivered.
const STREAMS: u64 = 100;

/// Groups the relay keeps owing the stalled peer.
const RETAINED: [u64; 3] = [100, 300, 1_000];

/// The input's setup, then `STREAMS + retained` seconds of `Advance`.
fn script(retained: u64) -> Vec<u8> {
	assert_eq!(INPUT[PREFIX] % KINDS, ADVANCE, "the prefix ends at the first Advance");
	let mut script = INPUT[..PREFIX].to_vec();
	let mut ticks = (STREAMS + retained) * 10;
	while ticks > 0 {
		let step = ticks.min(u8::MAX as u64);
		script.extend([ADVANCE, step as u8]);
		ticks -= step;
	}
	script
}

#[bench(args = RETAINED, setup = script, items = |retained: u64| retained)]
fn fill_stalled_history(script: &mut Vec<u8>) {
	// A cap no cell's script reaches: each passes only what it asks.
	let advance = Duration::from_secs(STREAMS + RETAINED[RETAINED.len() - 1]);
	moq_net::fuzz::session_lite_advancing(script, advance);
}

fn main() {
	swole::main();
}
