//! One stored copy of the content shared by every delivery.

use super::*;

/// Distinct transport starts retain delivery outcomes, but share the same indexed
/// bytes even while every earlier delivery is held by an unread consumer.
#[kio::test]
async fn distinct_tail_readers_share_canonical_content() {
	for size in [0, 1, 1024] {
		for bounded in [false, true] {
			let producer = track_producer("test", Info::timed());
			let pool = producer.broadcast.pool.clone();
			let dynamic = producer.requests();
			let consumer = producer.consume();
			let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
			live.start_at(32).unwrap();
			live.write_frame(Frame::new(live.key_time(), vec![32; size])).unwrap();
			assert!(
				live.handle().content().is_none(),
				"a single copy keeps its fast representation"
			);
			let mut held = Vec::new();
			let mut deliveries = vec![live.handle()];
			let end = if bounded { 17 } else { 33 };
			for start in (1..=8).rev() {
				let pending = consumer.fetch_range(
					0,
					FetchOptions {
						options: group::Fetch {
							frame_start: start,
							..Default::default()
						},
						end: bounded.then_some(end),
					},
				);
				let fill = dynamic.requested_fill_group().await.unwrap();
				let mut tail = fill.accept(Info::timed()).unwrap().expect("a fresh group");
				for frame in start..end {
					tail.write_frame(Frame::new(tail.key_time(), vec![frame as u8; size]))
						.unwrap();
				}
				let tail = tail.finish().unwrap();
				deliveries.push(tail.handle());
				held.push(pending.await.unwrap());
			}
			let owner = deliveries[0].content().unwrap();
			for delivery in &deliveries {
				assert!(Arc::ptr_eq(&owner, &delivery.content().unwrap()));
			}
			let (rows, bytes, _) = owner.cost();
			assert_eq!(rows, if bounded { 17 } else { 32 });
			assert_eq!(bytes, rows * size);
			let total = pool.used();
			let mut pointers = BTreeMap::new();
			for (copy, reader) in held.iter_mut().enumerate() {
				for index in (8 - copy) as u64..end {
					assert_eq!(reader.index(), index);
					let frame = reader.read_frame().await.unwrap().unwrap();
					assert_eq!(frame.payload.as_ref(), vec![index as u8; size]);
					if size != 0
						&& let Some(prior) = pointers.insert(index, frame.payload.as_ptr() as usize)
					{
						assert_eq!(
							prior,
							frame.payload.as_ptr() as usize,
							"one physical payload for every matching frame"
						);
					}
				}
				if bounded {
					assert!(reader.read_frame().await.unwrap().is_none());
				}
			}
			drop((pointers, owner, deliveries));
			assert_eq!(
				pool.used(),
				total,
				"identity probes neither own nor conceal payload copies"
			);
			drop(held);
			live.handle().abort(Error::Stream(StreamError::Cancel)).unwrap();
		}
	}
}

/// Activation preserves an already-streaming reader and producer, and every
/// delivery's progress, arrival and abort while sharing the origin's admission.
#[kio::test]
async fn canonical_activation_preserves_inflight_delivery_ownership() {
	for abort_first in [false, true] {
		let budget = frame::Budget::new(1024);
		let broadcast = Arc::new(broadcast::Info {
			frames: budget.clone(),
			..Default::default()
		});
		let producer = Producer::new(broadcast, "test", Info::timed());
		let mut first = producer.create_empty(group::Info { start: 0 }).unwrap();
		first.start_at(4).unwrap();
		let mut first_read = first.consume().with_range(4..);
		let mut first = first
			.create_frame(frame::Info {
				size: 1024,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		first.write(vec![4; 512]).unwrap();
		let mut streaming = first_read.next_frame().await.unwrap().unwrap();
		let early = streaming.read_chunk().await.unwrap().unwrap();
		assert_eq!(early.as_ref(), &[4; 512]);
		let mut second = producer
			.state
			.write()
			.ok()
			.unwrap()
			.insert_group_request(0, group::Bounds { start: 3, end: Some(5) }, None)
			.unwrap()
			.expect("a fresh group");
		second
			.write_frame(Frame::new(second.key_time(), b"three".as_slice()))
			.unwrap();
		let mut second_read = second.consume().with_range(4..);
		let mut second = second
			.create_frame(frame::Info {
				size: 1024,
				timestamp: Timestamp::ZERO,
			})
			.unwrap();
		assert!(
			budget.reserve(1).is_none(),
			"overlap shares the first producer's reservation"
		);
		assert_eq!(first.remaining(), 512);
		second.write(vec![4; 256]).unwrap();
		assert_eq!(first.remaining(), 512, "another delivery credits no progress");
		assert!(streaming.read_chunk().now_or_never().is_none());
		kio::clock::sim::advance(Duration::from_millis(20)).await;
		if abort_first {
			first.abort_with(Error::Stream(StreamError::Cancel));
			assert!(budget.reserve(1).is_none(), "the survivor still holds admission");
			second.write(vec![4; 768]).unwrap();
			let second = second.finish().unwrap();
			second.finish().unwrap();
			assert!(matches!(
				streaming.read_chunk().await,
				Err(Error::Stream(StreamError::Cancel))
			));
			let frame = second_read.read_frame().await.unwrap().unwrap();
			assert_eq!(frame.payload.as_ref(), &[4; 1024]);
			assert_eq!(early.as_ref(), &frame.payload[..512]);
			// Only the lock-free backend lends the unfinished segment to readers.
			#[cfg(feature = "unsafe")]
			assert_eq!(
				early.as_ptr(),
				frame.payload.as_ptr(),
				"the survivor reuses the published storage"
			);
		} else {
			second.write(vec![4; 768]).unwrap();
			let second = second.finish().unwrap();
			second.finish().unwrap();
			let later_copy = second_read.read_frame().await.unwrap().unwrap();
			assert!(
				budget.reserve(1).is_none(),
				"the slower first delivery still owns admission"
			);
			assert_eq!(first.remaining(), 512);
			assert!(streaming.read_chunk().now_or_never().is_none());
			kio::clock::sim::advance(Duration::from_millis(10)).await;
			first.write(vec![4; 512]).unwrap();
			let first = first.finish().unwrap();
			let first = first.finish().unwrap();
			let original_copy = first.consume().with_range(4..).read_frame().await.unwrap().unwrap();
			assert_eq!(
				original_copy.created.duration_since(later_copy.created),
				Duration::from_millis(10)
			);
			assert_eq!(original_copy.payload.as_ptr(), later_copy.payload.as_ptr());
			assert_eq!(early.as_ref(), &later_copy.payload[..512]);
			#[cfg(feature = "unsafe")]
			assert_eq!(early.as_ptr(), later_copy.payload.as_ptr());
			assert_eq!(streaming.read_chunk().await.unwrap().unwrap().as_ref(), &[4; 512]);
		}
		assert!(
			budget.reserve(1024).is_some(),
			"all completed producers return admission"
		);
	}
}

/// IETF Object IDs can occupy different delivery ordinals. Sharing bytes must
/// preserve their typed fields and each delivery's independent terminal record.
#[kio::test]
async fn canonical_content_keys_typed_objects_by_id_not_ordinal() {
	fn wire(first: u64) -> group::Wire {
		group::Wire {
			sparse: true,
			first_object: false,
			first_id: first,
			extensions: true,
			has_end: true,
			hole: None,
			last: None,
		}
	}
	fn write(group: group::Producer, id: u64, payload: &'static [u8]) -> group::Producer {
		let mut frame = group
			.create_object(frame::Header {
				info: frame::Info {
					size: payload.len() as u64,
					timestamp: Timestamp::ZERO,
				},
				fields: Some(Arc::new(super::super::super::object::Fields {
					id,
					properties: super::super::super::object::Properties {
						block: Some(super::super::super::object::Block {
							// Each Object ID's own property, so sharing can't swap them.
							bytes: bytes::Bytes::copy_from_slice(&[0x20, id as u8]),
							immutable: id.is_multiple_of(2),
						}),
					},
				})),
				inflated: None,
			})
			.unwrap();
		frame.write(payload).unwrap();
		frame.finish().unwrap()
	}
	let producer = track_producer("test", Info::timed());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(2).unwrap();
	live.set_wire(wire(100)).unwrap();
	let live = write(live, 100, b"a");
	let head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 1, end: Some(3) }, None)
		.unwrap()
		.expect("a fresh group");
	head.set_wire(wire(90)).unwrap();
	let head = write(head, 90, b"b");
	let head = write(head, 100, b"a");
	head.set_end_object(super::super::super::object::Fields {
		id: 101,
		properties: Default::default(),
	})
	.unwrap();
	let head = head.finish().unwrap();
	let earlier = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 0, end: Some(2) }, None)
		.unwrap()
		.expect("a fresh group");
	earlier.set_wire(wire(90)).unwrap();
	let earlier = write(earlier, 90, b"b");
	let earlier = write(earlier, 95, b"c");
	let earlier = earlier.finish().unwrap();
	assert!(head.consume().end_object().is_some_and(|fields| fields.id == 101));
	assert!(
		earlier.consume().end_object().is_none(),
		"content sharing copies no terminal metadata"
	);
	let mut prior = head.consume().with_range(1..).compressed();
	let mut later = earlier.consume().compressed();
	let mut a = arrayvec::ArrayVec::<frame::Object, 4>::new();
	let mut b = arrayvec::ArrayVec::<frame::Object, 4>::new();
	assert!(matches!(
		prior.poll_read_objects(&kio::Waiter::noop(), &mut a),
		Poll::Ready(Ok(2))
	));
	assert!(matches!(
		later.poll_read_objects(&kio::Waiter::noop(), &mut b),
		Poll::Ready(Ok(2))
	));
	assert_eq!(
		a.iter()
			.map(|object| object.fields.as_ref().unwrap().id)
			.collect::<Vec<_>>(),
		[90, 100]
	);
	assert_eq!(
		b.iter()
			.map(|object| object.fields.as_ref().unwrap().id)
			.collect::<Vec<_>>(),
		[90, 95]
	);
	assert_eq!(
		a[0].payload.chunk_at(0).as_ptr(),
		b[0].payload.chunk_at(0).as_ptr(),
		"one Object ID shares bytes across different ordinals"
	);
	assert_eq!(
		b[1].payload.contiguous(0),
		b"c".as_slice(),
		"the same ordinal cannot alias a different Object ID"
	);
	for object in a.iter().chain(&b) {
		let fields = object.fields.as_ref().unwrap();
		let block = fields.properties.block.as_ref().unwrap();
		assert_eq!(&block.bytes[..], [0x20, fields.id as u8], "object {}", fields.id);
		assert_eq!(block.immutable, fields.id.is_multiple_of(2), "object {}", fields.id);
	}
	assert_eq!(live.handle().content().unwrap().cost().0, 3);
}

/// Compressed transport refills keep the received slices, share one inflation,
/// and continue widening hostile tail requests rather than minting local encoders.
#[kio::test]
async fn canonical_compressed_ingress_preserves_raw_plain_and_widening() {
	fn ingest(group: group::Producer, object: &frame::Object) -> group::Producer {
		assert!(
			object.inflated.is_some(),
			"compressed ingress carries the stored representation"
		);
		let mut frame = group
			.create_object(frame::Header {
				info: frame::Info {
					size: object.payload.len() as u64,
					timestamp: object.timestamp,
				},
				fields: object.fields.clone(),
				inflated: object.inflated,
			})
			.unwrap();
		let mut at = 0;
		while at < object.payload.len() {
			let chunk = object.payload.chunk_at(at);
			at += chunk.len();
			frame.write(bytes::Bytes::copy_from_slice(&chunk)).unwrap();
		}
		frame.finish().unwrap()
	}
	let info = Info::timed().with_compression(Compression::Deflate);
	let reference = track_producer("reference", info.clone());
	let mut source = reference.create_empty(group::Info { start: 0 }).unwrap();
	let expected: Vec<_> = (0..9)
		.map(|index| bytes::Bytes::from(format!("shared dictionary frame {index}; ").repeat(64)))
		.collect();
	for payload in &expected {
		source
			.write_frame(Frame::new(source.key_time(), payload.clone()))
			.unwrap();
	}
	let source = source.finish().unwrap();
	let mut stored = arrayvec::ArrayVec::<frame::Object, 16>::new();
	assert!(matches!(
		source
			.consume()
			.compressed()
			.poll_read_objects(&kio::Waiter::noop(), &mut stored),
		Poll::Ready(Ok(9))
	));
	let producer = track_producer("test", info.clone());
	let requests = producer.requests();
	let consumer = producer.consume();
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(8).unwrap();
	let live = ingest(live, &stored[8]);
	let mut raw_live = live.consume().with_range(8..).compressed();
	let raw_live = raw_live.read_frame().await.unwrap().unwrap();
	assert!(
		matches!(live.consume().with_range(8..).read_frame().await, Err(Error::Lagged)),
		"canonical storage does not grant a missing compression prefix"
	);
	let pending = consumer.fetch_range(
		0,
		FetchOptions {
			options: group::Fetch {
				frame_start: 2,
				..Default::default()
			},
			end: Some(4),
		},
	);
	let fill = requests.requested_fill_group().await.unwrap();
	assert_eq!((fill.frame_start(), fill.frame_end()), (0, None));
	let mut head = fill.accept(info).unwrap().expect("a fresh group");
	for object in &stored[..8] {
		head = ingest(head, object);
	}
	let registry = stats::Registry::new(stats::Config::new());
	let meter = registry.publisher_meter(crate::Path::new("demo").unwrap(), &stats::Tier::default());
	let mut first = head.consume().with_meter(meter.clone());
	assert_eq!(first.read_frame().await.unwrap().unwrap().payload, expected[0]);
	kio::clock::sim::advance(Duration::from_millis(20)).await;
	head = ingest(head, &stored[8]);
	let head = head.finish().unwrap();
	pending.await.unwrap();
	let mut raw_head = head.consume().with_range(8..).compressed();
	let raw_head = raw_head.read_frame().await.unwrap().unwrap();
	assert_eq!(
		raw_live.payload.as_ptr(),
		raw_head.payload.as_ptr(),
		"stored compressed bytes are retained once"
	);
	assert_eq!(
		raw_head.payload,
		stored[8].payload.contiguous(0),
		"the relay does not recompress"
	);
	assert_eq!(
		raw_head.created.duration_since(raw_live.created),
		Duration::from_millis(20)
	);
	let mut second = head.consume().with_meter(meter);
	for (index, payload) in expected.iter().enumerate() {
		if index != 0 {
			assert_eq!(first.read_frame().await.unwrap().unwrap().payload, *payload);
		}
		assert_eq!(second.read_frame().await.unwrap().unwrap().payload, *payload);
	}
	let inflated: u64 = registry
		.snapshot()
		.traffic()
		.into_iter()
		.map(|(_, _, traffic)| traffic.inflated)
		.sum();
	assert_eq!(
		inflated,
		expected.iter().map(|payload| payload.len() as u64).sum::<u64>()
	);
	for start in 1..9 {
		consumer
			.fetch_range(
				0,
				FetchOptions {
					options: group::Fetch {
						frame_start: start,
						..Default::default()
					},
					end: Some(start + 1),
				},
			)
			.await
			.unwrap();
	}
	assert!(
		requests.poll_requested_fill_group(&kio::Waiter::noop()).is_pending(),
		"compressed tail starts coalesce through the established widening policy"
	);
	assert_eq!(head.handle().content().unwrap().cost().0, 9);
}

/// An evicted streaming reader still owns in-flight storage until it is dropped.
/// A refill must discover those same bytes without changing that reader's abort.
#[kio::test]
async fn canonical_owner_follows_an_evicted_streaming_frame_reader() {
	let producer = track_producer("test", Info::timed());
	let mut live = producer.create_empty(group::Info { start: 0 }).unwrap();
	live.start_at(4).unwrap();
	let observing = live.handle();
	let mut reader = live.consume().with_range(4..);
	let mut live = live
		.create_frame(frame::Info {
			size: 1024,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	live.write(vec![4; 512]).unwrap();
	let mut streaming = reader.next_frame().await.unwrap().unwrap();
	let first = streaming.read_chunk().await.unwrap().unwrap();
	assert_eq!(first.as_ref(), &[4; 512]);
	#[cfg(feature = "unsafe")]
	let original = first.as_ptr() as usize;
	drop(first);
	let mut head = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 3, end: Some(4) }, None)
		.unwrap()
		.expect("a fresh group");
	head.write_frame(Frame::new(head.key_time(), b"three".as_slice()))
		.unwrap();
	head.finish().unwrap();
	let identity = Arc::downgrade(&observing.content().unwrap());
	producer
		.state
		.write()
		.ok()
		.unwrap()
		.uncache(0)
		.unwrap()
		.abort(group::Abort::Evicted);
	drop(live);
	assert!(
		identity.upgrade().is_some(),
		"the streaming frame still owns canonical storage"
	);
	let refill = producer
		.state
		.write()
		.ok()
		.unwrap()
		.insert_group_request(0, group::Bounds { start: 4, end: Some(5) }, None)
		.unwrap()
		.expect("a fresh group");
	assert!(Arc::ptr_eq(
		&identity.upgrade().unwrap(),
		&refill.handle().content().unwrap()
	));
	let mut refill = refill
		.create_frame(frame::Info {
			size: 1024,
			timestamp: Timestamp::ZERO,
		})
		.unwrap();
	refill.write(vec![4; 1024]).unwrap();
	let refill = refill.finish().unwrap();
	let refill = refill.finish().unwrap();
	let complete = refill.consume().with_range(4..).read_frame().await.unwrap().unwrap();
	// A safe partial read owns its copy. Both backends share the canonical row.
	let (rows, bytes, _) = identity.upgrade().unwrap().cost();
	assert_eq!((rows, bytes), (1, 1024));
	#[cfg(feature = "unsafe")]
	assert_eq!(
		complete.payload.as_ptr() as usize,
		original,
		"refill reuses the reader-held content"
	);
	assert_eq!(complete.payload.as_ref(), &[4; 1024]);
	assert!(matches!(
		streaming.read_chunk().await,
		Err(Error::Stream(StreamError::Evicted))
	));
}
