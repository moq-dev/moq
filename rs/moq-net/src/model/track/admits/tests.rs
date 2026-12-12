use super::*;
use crate::model::subscription::Cover;

/// A deterministic stream of small numbers, so a failure replays.
struct Rng(u64);

impl Rng {
	fn below(&mut self, n: u64) -> u64 {
		self.0 = self
			.0
			.wrapping_mul(6364136223846793005)
			.wrapping_add(1442695040888963407);
		(self.0 >> 33) % n
	}

	fn admitted(&mut self) -> Admitted {
		let groups = match self.below(4) {
			0 => None,
			_ => Some(Cover::new((0..self.below(4)).map(|_| {
				let start = self.below(24);
				start..=start + self.below(6)
			}))),
		};
		Admitted {
			groups,
			floor: self.below(16),
			cap: (self.below(3) != 0).then(|| self.below(32)),
		}
	}
}

fn brute(admitted: &Admitted, key: u64) -> bool {
	!admitted.overlapping(key..=key).is_empty()
}

/// Recounting a cursor's moves by what moved counts each key as often as the cursors that
/// admit it, the same as counting every run again would.
#[test]
fn moves_count_what_each_cursor_admits() {
	let mut rng = Rng(7);
	for _ in 0..200 {
		let admits = Admits::default();
		let mut cursors: Vec<Admitted> = Vec::new();
		for _ in 0..40 {
			match rng.below(3) {
				0 if !cursors.is_empty() => {
					let index = rng.below(cursors.len() as u64) as usize;
					let gone = cursors.swap_remove(index);
					admits.replace(Some(&gone), None, None);
				}
				1 if !cursors.is_empty() => {
					let index = rng.below(cursors.len() as u64) as usize;
					let next = rng.admitted();
					admits.replace(Some(&cursors[index]), Some(&next), None);
					cursors[index] = next;
				}
				_ => {
					let next = rng.admitted();
					admits.replace(None, Some(&next), None);
					cursors.push(next);
				}
			}
			for key in 0..40 {
				let want = cursors.iter().filter(|cursor| brute(cursor, key)).count() as i64;
				assert_eq!(admits.lock().cover.count(key), want, "key {key} of {cursors:?}");
			}
		}
	}
}

/// A front's stand-in admits every group while none of its readers counts, whatever
/// another front's readers sharing the track read.
#[test]
fn a_stand_in_admits_until_its_own_reader_counts() {
	let (ours, theirs) = (Front::new(), Front::new());
	let only = Admitted {
		groups: None,
		floor: 0,
		cap: Some(1),
	};
	let admits = Admits::default();
	admits.replace(None, Some(&only), Some(theirs));
	admits.stand(ours, true);
	assert!(admits.admits(5), "another front's reader leaves ours standing in");
	admits.replace(None, Some(&only), Some(ours));
	assert!(!admits.admits(5), "our reader counted, so our stand-in is done");
	assert!(admits.admits(0));
	// Once our readers resolve, their cursors count in their place.
	admits.replace(None, Some(&only), Some(ours));
	admits.replace(Some(&only), None, Some(ours));
	assert!(!admits.admits(5));
	admits.replace(Some(&only), None, Some(ours));
	assert!(admits.admits(5), "with none of our readers left, ours stands in again");
	admits.stand(ours, false);
	assert!(!admits.admits(5));
	admits.replace(Some(&only), None, Some(theirs));
	assert!(
		admits.lock().fronts.is_empty(),
		"a front with nothing counted is forgotten"
	);
}
