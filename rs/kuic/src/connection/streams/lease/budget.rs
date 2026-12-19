//! The receive-credit graph's environment. moq-net's tests check this projection
//! against Pace, Pacing, Shaper and the session's actual reservation counter.

pub fn allowance(connection: u8, stream: u8, slot: u8) -> u8 {
	(connection / 2 / ((slot + 1) * (slot + 2))).min(stream)
}

pub fn fits(connection: u8, paused: u8, charge: u8) -> bool {
	paused + charge <= connection / 2
}

pub fn room(ahead: u8, written: u8, read: u8, owed: bool) -> Option<u8> {
	match ahead.checked_sub(written - read) {
		Some(room) => Some(room),
		None => owed.then_some(0),
	}
}

pub fn paced(ahead: u8, committed: u8, partial: u8, read: u8) -> bool {
	read < committed && committed + partial - read > ahead
}

pub fn window(stream: u8, current: u8, allowance: u8, room: Option<u8>, unsealed: u8) -> Option<u8> {
	let target = room.map_or(stream, |room| (room.max(unsealed) + allowance).min(stream));
	(target < current || target - current >= allowance / 2).then_some(target)
}
