use super::{Assembler, Leased};
use bytes::Bytes;
use proptest::prelude::*;

proptest! {
	/// Reads across gaps and overlapping retransmissions deliver and charge each byte once.
	#[test]
	fn lease_contiguous_prefix(frames in prop::collection::vec((0usize..64, 1usize..32, any::<bool>()), 1..64)) {
		let data = Bytes::from_iter(0u8..96);
		let mut seen = [false; 96];
		let mut assembler = Assembler::new();
		let mut lease = Leased::default();
		let mut read = 0;
		for (start, len, poll) in frames.into_iter().chain([(0, data.len(), true)]) {
			assembler.insert(start as u64, data.slice(start..start + len), len).unwrap();
			seen[start..start + len].fill(true);
			if poll {
				let end = seen.iter().take_while(|&&byte| byte).count();
				prop_assert_eq!(lease.fill(&mut assembler), (end - read) as u64);
				prop_assert_eq!(lease.held, end as u64);
				prop_assert_eq!(lease.chunks().flatten().copied().collect::<Vec<_>>(), &data[..end]);
				read = end;
			}
		}
	}
}
