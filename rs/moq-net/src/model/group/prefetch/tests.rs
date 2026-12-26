use super::*;
use crate::model::flate;
use crate::{Timestamp, cache, track};

#[test]
fn drop_with_partial_batch() {
	let mut prefetch = Prefetch::default();
	let owner = Arc::<[u8]>::from(&b"frame"[..]);
	for _ in 0..2 {
		let payload = Bytes::from_owner(owner.clone());
		let entry = Entry::plain(frame::Frame::new(Timestamp::ZERO, payload).into(), 0);
		prefetch.push(&entry, false);
	}
	assert_eq!(prefetch.buffered(), (2, 10));

	let first = prefetch.pop().unwrap();
	assert_eq!(prefetch.buffered(), (1, 5));
	assert_eq!(Arc::strong_count(&owner), 3);
	drop(prefetch);
	assert_eq!(Arc::strong_count(&owner), 2);
	assert_eq!(first.payload.as_ref(), b"frame");
	drop(first);
	assert_eq!(Arc::strong_count(&owner), 1);
}

#[kio::test]
async fn inflation_failure_truncates_the_batch() {
	let mut group = super::super::Producer::new(
		0u64.into(),
		track::Info::default().with_compression(track::Compression::Deflate),
		cache::Track::new(
			cache::Pool::unbounded(),
			Default::default(),
			Default::default(),
			kio::Weak::new(),
		),
	);
	let mut encoder = flate::Encoder::new();
	for (payload, declared) in [(b"first", 5), (b"wrong", 6), (b"third", 5)] {
		let slice = encoder.frame(payload);
		let header = frame::Header {
			info: frame::Info {
				size: slice.len() as u64,
				timestamp: Timestamp::unscaled(0),
			},
			fields: None,
			inflated: Some(declared),
		};
		let mut frame = group.create_object(header).unwrap();
		frame.write(slice).unwrap();
		group = frame.finish().unwrap();
	}
	let group = group.finish().unwrap();

	let mut prefetch = Prefetch::default();
	let job = {
		let state = group.handle.state.read();
		prefetch
			.fill(&state, 0, Prefetch::CAP, false, &mut InflateBudget::default())
			.unwrap()
			.unwrap()
	};
	assert_eq!(prefetch.buffered().0, 3);
	prefetch.inflate(&job, 0, &stats::Meter::default()).unwrap();
	assert_eq!(prefetch.buffered(), (1, 5));
	assert_eq!(prefetch.pop().unwrap().payload.as_ref(), b"first");
	assert!(prefetch.pop().is_none());
}
