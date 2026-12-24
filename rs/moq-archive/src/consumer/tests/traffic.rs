//! What serving an archive downloads from its store, to the byte.

use std::ops::Range;

use super::*;
use crate::layout::Table;

/// The most a table read downloads at first, whatever follows the table.
const PREFIX: u64 = 4096;

/// Group `sequence` seconds in: `sizes.len()` frames a tick apart, ending a second later.
fn heavy(sequence: u64, sizes: &[usize]) -> Entry {
	let start = sequence * 1000;
	Entry {
		sequence: start,
		end: Some(start + sizes.len().max(1000) as u64),
		frames: (start..)
			.zip(sizes)
			.map(|(pts, size)| Frame {
				timestamp: Some(pts),
				payload: vec![sequence as u8; *size].into(),
			})
			.collect(),
	}
}

/// An archive of one timed track `video`, holding each object's groups, stored as version 3.
async fn archive(objects: impl IntoIterator<Item = Vec<Entry>>) -> Archive {
	let archive = Archive::new();
	archive.track("video", 0, true).await;
	for entries in objects {
		archive.object_v3("video", entries, vec![]).await;
	}
	archive.store.inner().downloads();
	archive
}

/// The payload bytes of group `sequence` seconds in within the object starting `first` seconds in.
async fn payload(archive: &Archive, first: u64, sequence: u64) -> Range<u64> {
	let start = layout::Start {
		group: first * 1000,
		frame: 0,
	};
	let path = archive.dir("video").join(start.name().unwrap());
	let bytes = archive.store.inner().get(&path).await.unwrap().bytes().await.unwrap();
	archive.store.inner().downloads();
	let table = Table::decode(&bytes, bytes.len() as u64, true).unwrap().unwrap();
	let entry = table.entries.iter().find(|entry| entry.sequence == sequence * 1000);
	entry.unwrap().payload.clone()
}

/// What was downloaded of media objects since the last call.
fn media(archive: &Archive) -> Vec<Range<u64>> {
	let downloads = archive.store.inner().downloads().into_iter();
	downloads
		.filter(|(path, _)| !path.ends_with(layout::TRACK_INFO) && !path.ends_with(layout::TRACK_END))
		.map(|(_, range)| range)
		.collect()
}

async fn headers(broadcast: &broadcast::Producer, range: track::Range) -> moq_net::meta::Ordered {
	let track = broadcast.consume().meta("video").unwrap();
	let subscription = Subscription::default().with_ranges([range.with_order(Order::Ascending)]);
	track.subscribe(subscription).await.unwrap().ordered()
}

/// The next group's start, frame sizes and end.
async fn header(reader: &mut moq_net::meta::Ordered) -> Option<(u64, Vec<u64>, Option<u64>)> {
	let next = timeout(10 * REFRESH, reader.next_group());
	let mut group = next.await.expect("a group arrives").unwrap()?;
	let mut sizes = Vec::new();
	while let Some(frame) = timeout(10 * REFRESH, group.next_header())
		.await
		.expect("the group ends")
		.unwrap()
	{
		assert_eq!(frame.timestamp.value(), group.start + sizes.len() as u64);
		sizes.push(frame.size);
	}
	Some((group.start, sizes, group.end()))
}

/// Opening an archive, and looking its tracks up, downloads no object at all.
#[tokio::test(start_paused = true)]
async fn opening_and_track_info_download_no_media() {
	let archive = archive([vec![heavy(0, &[50_000])], vec![heavy(1, &[50_000])]]).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let info = broadcast.consume().track("video").unwrap().info().await.unwrap();
	assert_eq!(info.timescale, Some(Timescale::MILLI));
	sleep(3 * REFRESH).await;
	assert_eq!(media(&archive), []);
}

/// Every frame's header, group's end and skip replays from a prefix of each object.
#[tokio::test(start_paused = true)]
async fn a_metadata_read_downloads_tables_alone() {
	let sizes = [40_000, 0, 3];
	let archive = archive([vec![heavy(0, &sizes), heavy(1, &sizes)], vec![heavy(2, &sizes)]]).await;
	archive
		.object_v3(
			"video",
			vec![heavy(3, &sizes), heavy(8, &sizes)],
			vec![4000..4500, 4600..4700],
		)
		.await;
	let end = At { group: 9000, frame: 0 };
	archive.end("video", End::Finish(end)).await;
	archive.complete().await;

	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = headers(&broadcast, from(0)).await;
	for sequence in [0, 1, 2, 3, 8] {
		let start = sequence * 1000;
		let expected = (start, vec![40_000, 0, 3], Some(start + 1000));
		assert_eq!(header(&mut reader).await, Some(expected));
	}
	assert!(reader.is_skipped(4000..4500) && reader.is_skipped(4600..4700));
	assert!(!reader.is_skipped(4000..4700), "only what the source declared");
	assert_eq!(header(&mut reader).await, None);
	assert_eq!(reader.finished().await.unwrap(), Position::group(9000));
	assert_eq!(media(&archive), [0..PREFIX, 0..PREFIX, 0..PREFIX]);
}

/// A table longer than the first read is read on from where that stopped, never twice.
#[tokio::test(start_paused = true)]
async fn a_long_table_is_read_by_doubling() {
	let sizes = vec![200; 5000];
	let archive = archive([vec![heavy(0, &sizes)]]).await;
	let table = payload(&archive, 0, 0).await.start;
	assert!(table > 4 * PREFIX);
	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = headers(&broadcast, from(0)).await;
	assert_eq!(header(&mut reader).await.unwrap().1.len(), 5000);
	let reads = media(&archive);
	assert!(reads.is_sorted_by(|a, b| a.end == b.start), "{reads:?}");
	assert!((table..2 * table).contains(&reads.last().unwrap().end), "{reads:?}");
}

/// Metadata follows a growing archive, an open group included, and never asks for payload.
#[tokio::test(start_paused = true)]
async fn metadata_follows_a_growing_archive() {
	let mut open = heavy(1, &[30_000, 30_000]);
	open.end = None;
	let archive = archive([vec![heavy(0, &[30_000])], vec![open]]).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = headers(&broadcast, from(1000)).await;
	let mut group = reader.next_group().await.unwrap().unwrap();
	let mut late = headers(&broadcast, from(0)).await;
	assert_eq!(header(&mut late).await, Some((0, vec![30_000], Some(1000))));

	let mut rest = heavy(1, &[1, 1, 30_000]);
	rest.frames.drain(..2);
	archive.object("video", 2, vec![rest, heavy(2, &[30_000])]).await;
	for index in 0..3 {
		let header = group.next_header().await.unwrap().unwrap();
		assert_eq!((header.timestamp.value(), header.size), (1000 + index, 30_000));
	}
	assert!(group.next_header().await.unwrap().is_none());
	assert_eq!(group.end(), Some(2000));
	assert_eq!(header(&mut late).await, Some((1000, vec![30_000; 3], Some(2000))));
	for reader in [&mut reader, &mut late] {
		assert_eq!(header(reader).await, Some((2000, vec![30_000], Some(3000))));
	}
	let reads = media(&archive);
	assert!(reads.iter().all(|read| read.end <= PREFIX), "{reads:?}");
}

/// A fetch downloads its object's table and its own group, then a neighbour only that group. The
/// first read of a track adds its newest group, once.
#[tokio::test(start_paused = true)]
async fn a_fetch_downloads_only_its_group() {
	let groups = (0..4).map(|sequence| heavy(sequence, &[60_000, 500])).collect();
	let archive = archive([groups, vec![heavy(4, &[60_000])]]).await;
	let (second, fourth) = (payload(&archive, 0, 1).await, payload(&archive, 0, 3).await);
	let newest = payload(&archive, 4, 4).await;
	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), 2);
	assert_eq!(media(&archive), [0..PREFIX, newest, 0..PREFIX, second]);
	assert_eq!(fetch(&broadcast, "video", 3000).await.unwrap().len(), 2);
	assert_eq!(media(&archive), [fourth]);
}

/// A read of neighbouring groups downloads them together, and one of everything an object holds
/// takes it in one GET.
#[tokio::test(start_paused = true)]
async fn a_history_read_downloads_neighbours_together() {
	let object = |from: u64| (from..from + 4).map(|sequence| heavy(sequence, &[60_000])).collect();
	let archive = archive([object(0), object(4), object(8)]).await;
	let (first, second) = (payload(&archive, 0, 0).await, payload(&archive, 0, 1).await);
	let (third, fourth) = (payload(&archive, 0, 2).await, payload(&archive, 0, 3).await);
	let newest = payload(&archive, 8, 11).await;
	let size = payload(&archive, 4, 7).await.end;
	let (broadcast, _run) = serve(&archive.store).await;
	let range = from(2000).with_end(7999);
	assert_eq!(
		read_range(&broadcast, "video", range).await,
		[2000, 3000, 4000, 5000, 6000, 7000]
	);
	let mut reads = media(&archive);
	reads.sort_by_key(|read| (read.start, read.end));
	let mut expected = vec![
		// The table of the object the read starts in, then the group the start is looked up at,
		// then the rest of what it reads there.
		0..PREFIX,
		third,
		fourth,
		0..size,
		// The newest group, which places everything below it as history.
		0..PREFIX,
		newest,
	];
	expected.sort_by_key(|read| (read.start, read.end));
	assert_eq!(reads, expected);

	let range = from(0).with_end(1999);
	assert_eq!(read_range(&broadcast, "video", range).await, [0, 1000]);
	assert_eq!(
		media(&archive).as_slice(),
		std::slice::from_ref(&(first.start..second.end))
	);
}

/// A live reader starts with the newest group alone, then takes each new object in one GET.
#[tokio::test(start_paused = true)]
async fn a_live_read_downloads_from_the_newest_group_on() {
	let archive = archive([vec![heavy(0, &[60_000]), heavy(1, &[60_000])]]).await;
	let newest = payload(&archive, 0, 1).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = follow(&broadcast, "video").await;
	assert_eq!(sequence(&mut reader).await, Some(1000));
	assert_eq!(media(&archive), [0..PREFIX, newest]);
	archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
	let size = payload(&archive, 2, 2).await.end;
	assert_eq!(sequence(&mut reader).await, Some(2000));
	assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&(0..size)));
}

/// A skip-only record stored after the last media object replays as a skip to metadata readers,
/// whether it is listed before or after they arrive.
#[tokio::test(start_paused = true)]
async fn a_trailing_skip_record_replays_to_metadata_readers() {
	let archive = archive([vec![heavy(0, &[60_000])]]).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut live = headers(&broadcast, from(0)).await;
	assert_eq!(header(&mut live).await.unwrap().0, 0);
	archive.skip_record("video", 0, vec![1000..3000, 4000..5000]).await;
	let end = At { group: 5000, frame: 0 };
	archive.end("video", End::Finish(end)).await;
	archive.complete().await;
	assert_eq!(header(&mut live).await, None);
	let (reopened, _run) = serve(&archive.store).await;
	let mut fresh = headers(&reopened, from(0)).await;
	assert_eq!(header(&mut fresh).await.unwrap().0, 0);
	assert_eq!(header(&mut fresh).await, None);
	for reader in [&live, &fresh] {
		assert!(reader.is_skipped(1000..3000) && reader.is_skipped(4000..5000));
	}
}

/// An object small enough to arrive with its table still replays as headers, live and from
/// history, and a payload reader then finds it cached.
#[tokio::test(start_paused = true)]
async fn metadata_of_small_objects_replays_as_headers() {
	let archive = archive((0..3).map(|sequence| vec![heavy(sequence, &[3, 0])])).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut reader = headers(&broadcast, from(0)).await;
	for start in [0, 1000, 2000] {
		assert_eq!(header(&mut reader).await, Some((start, vec![3, 0], Some(start + 1000))));
	}
	assert_eq!(media(&archive).len(), 3);
	assert_eq!(read_range(&broadcast, "video", from(0)).await, [0, 1000, 2000]);
	assert_eq!(media(&archive), []);
}

/// Reading a finished track's metadata to its end leaves the history of its payload readable, by
/// a reader that looked the track up before.
#[tokio::test(start_paused = true)]
async fn metadata_ending_leaves_the_payload_copy_alone() {
	let archive = archive((0..3).map(|sequence| vec![heavy(sequence, &[60_000])])).await;
	let end = At { group: 3000, frame: 0 };
	archive.end("video", End::Finish(end)).await;
	archive.complete().await;
	let (broadcast, _run) = serve(&archive.store).await;
	let track = broadcast.consume().track("video").unwrap();
	track.info().await.unwrap();
	let mut reader = headers(&broadcast, from(0)).await;
	while header(&mut reader).await.is_some() {}
	for sequence in [2000, 0, 1000] {
		assert_eq!(fetch(&broadcast, "video", sequence).await.unwrap().len(), 1);
	}
	not_found(fetch(&broadcast, "video", 2500).await);
	// A table and a group from each object, whichever copy asked first.
	assert_eq!(media(&archive).len(), 6);
}

/// A fetch leaves the track's newest group known, so a later time reads as the group at it rather
/// than the one fetched.
#[tokio::test(start_paused = true)]
async fn a_time_past_a_fetched_group_reads_its_own() {
	for ended in [true, false] {
		let groups = [2, 5, 9, 14].map(|sequence| {
			let mut entry = heavy(sequence, &[10, 2000]);
			entry.end = entry.end.filter(|_| ended);
			vec![entry]
		});
		let archive = archive(groups).await;
		let (broadcast, _run) = serve(&archive.store).await;
		assert_eq!(fetch(&broadcast, "video", 2000).await.unwrap().len(), 2);
		for key in [9000, 5000] {
			let range = from(key).with_end(key);
			assert_eq!(read_range(&broadcast, "video", range).await, [key], "ended {ended}");
		}
	}
}

/// Fetches and one-group subscriptions through an origin all complete with what is stored, in any
/// order, whatever other reads they overlap.
#[tokio::test(start_paused = true)]
async fn relayed_reads_complete_in_any_order() {
	for seed in 0..32u64 {
		let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
		let mut random = |below: u64| {
			state ^= state << 13;
			state ^= state >> 7;
			state ^= state << 17;
			state % below
		};
		let archive = Archive::new();
		archive.track("video", 0, true).await;
		let mut held = Vec::new();
		let mut sequence = 0;
		for _ in 0..8 {
			let mut entries = Vec::new();
			for _ in 0..1 + random(3) {
				let mut entry = heavy(sequence, &[10, 2000]);
				entry.end = entry.end.filter(|_| random(2) == 0);
				entries.push(entry);
				held.push(sequence * 1000);
				sequence += 1 + random(2);
			}
			match seed % 2 {
				0 => archive.object("video", 0, entries).await,
				_ => archive.object_v3("video", entries, vec![]).await,
			}
		}
		if random(2) == 0 {
			archive.complete().await;
		}
		let config = moq_net::origin::Config::default();
		let (origin, driver) = moq_net::origin::Producer::new(config);
		let _driver = tokio::spawn(moq_net::clock::run(driver));
		let route = origin.route("rec", moq_net::origin::RouteOptions::hidden()).unwrap();
		let consumer = Consumer::open(archive.store.clone(), route.broadcast().clone(), Config::default());
		let _run = tokio::spawn(consumer.await.unwrap().run());
		route.announce().unwrap();
		let broadcast = origin.consume().request("rec", None).await.unwrap();
		// Below the newest group, which stays open while the archive grows.
		let newest = held.pop().unwrap();
		for _ in 0..12 {
			let keys: Vec<u64> = (0..1 + random(3)).map(|_| random(newest / 1000) * 1000).collect();
			let subscribes = random(2) == 0;
			let fetches = keys.iter().map(|&key| {
				let track = broadcast.track("video").unwrap();
				timeout(10 * REFRESH, async move {
					let mut group = match subscribes {
						true => {
							let ranges = [from(key).with_end(key).with_order(Order::Ascending)];
							let subscription = Subscription::default().with_ranges(ranges);
							let mut reader = track.subscribe(subscription).await.unwrap().ordered();
							// A time no group starts at reads as the group containing it.
							reader.next_group().await.unwrap().filter(|group| group.start == key)?
						}
						false => track.fetch_group(key, None).await.ok()?,
					};
					let mut frames = 0;
					while group.read_frame().await.unwrap().is_some() {
						frames += 1;
					}
					Some(frames)
				})
			});
			let read = futures::future::join_all(fetches).await;
			for (key, read) in keys.iter().zip(read) {
				let read = read.unwrap_or_else(|_| panic!("seed {seed}: {key} of {keys:?} stalled"));
				assert_eq!(read, held.contains(key).then_some(2), "seed {seed}: {key} of {keys:?}");
			}
		}
	}
}
