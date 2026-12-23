//! Exhaust all orderings of local CID requests, issuance, expiry and retirements,
//! counting pending requests against the limit even when a duplicate retirement races one.
use super::*;
use crate::ConnectionId;

#[test]
fn bounded_expiry_batches() {
	const LIMIT: u64 = 3;
	let mut saw_blocked = false;
	let mut saw_rearmed = false;
	// Six moves suffice to request and supply another batch, expire the first,
	// repeat a retirement and then release the second batch.
	for mut schedule in 0..6u32.pow(6) {
		let mut now = Instant::ZERO;
		let mut s = CidState::new(8, Some(Duration::from_millis(10)), now, 2);
		let mut pending = 0;
		let mut active = std::collections::BTreeSet::from([0, 1]);
		let mut rotating = None;
		let mut retire_prior_to = 0;
		for _ in 0..6 {
			let event = schedule % 6;
			schedule /= 6;
			now = now.saturating_add(Duration::from_millis(1));
			match event {
				0 if s.room(LIMIT) > 0 => {
					s.request(1);
					pending += 1;
				}
				1 if pending > 0 => {
					let sequence = s.issued();
					s.new_cids(
						1,
						&[IssuedCid {
							path: crate::path::Id::ZERO,
							sequence,
							id: ConnectionId::new(&sequence.to_be_bytes()),
							reset_token: [0; crate::RESET_TOKEN_SIZE].into(),
						}],
						now,
					);
					assert!(active.insert(sequence));
					pending -= 1;
					if let Some(end) = rotating.take() {
						retire_prior_to = end;
					}
				}
				2 => {
					if let Some(at) = s.next_timeout() {
						now = now.max(at);
						// The initial two IDs share a batch. Each later answer has its own timestamp.
						rotating = Some((*active.first().unwrap() + 1).max(2));
						assert!(s.on_cid_timeout());
						s.request(1);
						pending += 1;
					}
				}
				3..=5 => {
					let seq = u64::from(event - 3);
					let result = s.on_cid_retirement(seq, LIMIT);
					assert_eq!(result.is_ok(), seq < s.issued());
					if let Ok(retirement) = result {
						let retired = active.remove(&seq);
						if rotating.is_some_and(|end| active.range(..end).next().is_none()) {
							rotating = None;
						}
						let replace = active.len() as u64 + pending < LIMIT;
						let expected = match retired {
							true => Retirement::Retired { replace },
							false => Retirement::Repeat,
						};
						assert_eq!(retirement, expected);
						if retired && replace {
							s.request(1);
							pending += 1;
						}
					}
				}
				_ => {}
			}
			assert_eq!(s.active(), active.len() as u64);
			assert_eq!(s.room(LIMIT), LIMIT.saturating_sub(s.active() + pending));
			assert_eq!(s.retire_prior_to(), retire_prior_to);
			// A rotation may ask for one extra ID. The same frame retires the old batch.
			let usable = active.range(retire_prior_to..).count() as u64;
			assert!(usable <= LIMIT);
			assert!(usable + pending <= LIMIT + u64::from(rotating.is_some()));
			assert!(s.retire_timestamp.len() <= active.len());
			assert!(s.retire_prior_to() <= s.issued());
			if rotating.is_some() || active.len() as u64 > usable {
				assert_eq!(s.next_timeout(), None);
				saw_blocked |= active.len() as u64 > usable;
			} else if !active.is_empty() {
				assert!(s.next_timeout().is_some());
				saw_rearmed |= retire_prior_to > 0;
			}
		}
	}
	assert!(saw_blocked && saw_rearmed);
}
