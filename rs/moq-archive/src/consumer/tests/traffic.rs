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
/// first read of a track adds the table of its newest group, once.
#[tokio::test(start_paused = true)]
async fn a_fetch_downloads_only_its_group() {
	let groups = (0..4).map(|sequence| heavy(sequence, &[60_000, 500])).collect();
	let archive = archive([groups, vec![heavy(4, &[60_000])]]).await;
	let (second, fourth) = (payload(&archive, 0, 1).await, payload(&archive, 0, 3).await);
	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), 2);
	assert_eq!(media(&archive), [0..PREFIX, 0..PREFIX, second]);
	assert_eq!(fetch(&broadcast, "video", 3000).await.unwrap().len(), 2);
	assert_eq!(media(&archive), [fourth]);
}

/// The sizes of the first `limit` frames of group `sequence` seconds in, fetched alone.
async fn first(broadcast: &broadcast::Producer, sequence: u64, limit: u64) -> Vec<usize> {
	let track = broadcast.consume().track("video").unwrap();
	let options = moq_net::group::Fetch::default().with_frame_limit(std::num::NonZeroU64::new(limit));
	let fetch = track.fetch_group(sequence * 1000, options);
	let mut group = timeout(10 * REFRESH, fetch)
		.await
		.expect("the fetch is answered")
		.unwrap();
	let mut sizes = Vec::new();
	while let Some(frame) = timeout(10 * REFRESH, group.read_frame())
		.await
		.expect("the group ends")
		.unwrap()
	{
		sizes.push(frame.payload.len());
	}
	sizes
}

/// A fetch of a group's first frames downloads their bytes alone beside the table, which stand in
/// for no more of the group. Once all of it is held, they come from that.
#[tokio::test(start_paused = true)]
async fn a_limited_fetch_downloads_only_its_frames() {
	let sizes = [600, 60_000, 500];
	let archive = archive([
		vec![heavy(0, &sizes), heavy(1, &sizes)],
		vec![heavy(2, &sizes), heavy(3, &[70_000])],
	])
	.await;
	let (group, other) = (payload(&archive, 0, 1).await, payload(&archive, 0, 0).await);
	let single = payload(&archive, 2, 3).await;
	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(first(&broadcast, 1, 1).await, [600]);
	let head = group.start..group.start + 600;
	assert_eq!(media(&archive), [0..PREFIX, 0..PREFIX, head]);
	assert_eq!(first(&broadcast, 1, 1).await, [600]);
	assert_eq!(media(&archive), [], "the slice is held");

	assert_eq!(first(&broadcast, 0, 2).await, [600, 60_000]);
	let head = other.start..other.start + 60_600;
	assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&head));

	assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), 3);
	assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&group));
	assert_eq!(first(&broadcast, 1, 2).await, [600, 60_000]);
	assert_eq!(media(&archive), [], "the group is held");

	// A group that ends within the limit is served, and held, whole.
	assert_eq!(first(&broadcast, 3, 1).await, [70_000]);
	assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&single));
	assert_eq!(fetch(&broadcast, "video", 3000).await.unwrap().len(), 1);
	assert_eq!(media(&archive), []);
}

/// A group split across objects is read from the ones its first frames are in. The newest group is
/// the live feed's, which downloads all of it so far for whoever reads it first.
#[tokio::test(start_paused = true)]
async fn a_limited_fetch_reads_no_object_past_its_frames() {
	for newest in [false, true] {
		let archive = archive([vec![piece(1, 0..2)]]).await;
		for start in [2, 4] {
			let frames = start as usize..start as usize + 2;
			archive.object("video", start, vec![piece(1, frames)]).await;
		}
		if !newest {
			archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
		}
		archive.store.inner().downloads();
		let (broadcast, _run) = serve(&archive.store).await;
		assert_eq!(first(&broadcast, 1, 1).await, [30_000], "newest={newest}");
		let downloaded: u64 = media(&archive).iter().map(|read| read.end - read.start).sum();
		assert_eq!(downloaded < 60_000, !newest, "{downloaded} bytes");
		assert_eq!(first(&broadcast, 1, 3).await, [30_000; 3], "newest={newest}");
	}
}

/// A read of neighbouring groups downloads them together, and one of everything an object holds
/// takes it in one GET.
#[tokio::test(start_paused = true)]
async fn a_history_read_downloads_neighbours_together() {
	let object = |from: u64| (from..from + 4).map(|sequence| heavy(sequence, &[60_000])).collect();
	let archive = archive([object(0), object(4), object(8)]).await;
	let (first, second) = (payload(&archive, 0, 0).await, payload(&archive, 0, 1).await);
	let (third, fourth) = (payload(&archive, 0, 2).await, payload(&archive, 0, 3).await);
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
		// The table of the newest group, which places everything below it as history.
		0..PREFIX,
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
	let mut live = group(&mut reader).await.unwrap();
	assert_eq!((live.start, count(&mut live).await.unwrap()), (1000, 1));
	assert_eq!(media(&archive), [0..PREFIX, newest]);
	archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
	let size = payload(&archive, 2, 2).await.end;
	assert_eq!(sequence(&mut reader).await, Some(2000));
	assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&(0..size)));
}

/// The key of the object starting at frame `frame` of the group `sequence` seconds in.
fn key(sequence: u64, frame: u64) -> String {
	let group = sequence * 1000;
	layout::Start { group, frame }.name().unwrap()
}

/// Frames `frames` of an unended group `sequence` seconds in, 30 kB each.
fn piece(sequence: u64, frames: Range<usize>) -> Entry {
	let mut entry = heavy(sequence, &vec![30_000; frames.end]);
	entry.end = None;
	entry.frames.drain(..frames.start);
	entry
}

/// How many frames the rest of `group` holds, once it ends.
async fn count(group: &mut moq_net::group::Consumer) -> moq_net::Result<usize> {
	let mut frames = 0;
	let mut next = None;
	while let Some(frame) = timeout(10 * REFRESH, group.read_frame())
		.await
		.expect("the group ends")?
	{
		assert_eq!(frame.payload[..], vec![(group.start / 1000) as u8; frame.payload.len()]);
		let timestamp = frame.timestamp.value();
		assert_eq!(timestamp, next.unwrap_or(timestamp));
		next = Some(timestamp + 1);
		frames += 1;
	}
	Ok(frames)
}

/// Take group `sequence` seconds in without reading it, which keeps the archive followed.
async fn take(broadcast: &broadcast::Producer, sequence: u64) -> moq_net::group::Consumer {
	let track = broadcast.consume().track("video").unwrap();
	let fetch = track.fetch_group(sequence * 1000, None);
	timeout(10 * REFRESH, fetch)
		.await
		.expect("the fetch is answered")
		.unwrap()
}

/// The newest group of a finished archive is downloaded for its first reader alone, however late
/// and whether it recorded its end.
#[tokio::test(start_paused = true)]
async fn a_finished_newest_group_waits_for_its_reader() {
	for (ended, follows) in [(true, false), (true, true), (false, false), (false, true)] {
		let mut last = heavy(1, &[60_000, 500]);
		last.end = last.end.filter(|_| ended);
		let archive = archive([vec![heavy(0, &[60_000])], vec![last]]).await;
		let newest = payload(&archive, 1, 1).await;
		if ended {
			let end = At { group: 2000, frame: 0 };
			archive.end("video", End::Finish(end)).await;
		}
		archive.complete().await;
		let (broadcast, _run) = serve(&archive.store).await;
		// Kept, so that nothing asks for the track anew.
		let track = broadcast.consume().track("video").unwrap();
		assert_eq!(fetch(&broadcast, "video", 0).await.unwrap().len(), 1);
		sleep(3 * REFRESH).await;
		assert!(!media(&archive).contains(&newest));
		if follows {
			let mut reader = subscribe(&broadcast, "video").await;
			for (start, frames) in [(0, 1), (1000, 2)] {
				let mut group = group(&mut reader).await.unwrap();
				assert_eq!((group.start, count(&mut group).await.unwrap()), (start, frames));
			}
			assert!(group(&mut reader).await.is_none());
		} else {
			assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), 2);
		}
		assert_eq!(media(&archive).as_slice(), std::slice::from_ref(&newest));
		drop(track);
	}
}

/// While only history is read, a growing archive costs the table of each object it gains, and the
/// groups a newer one replaced unread are still served from the store.
#[tokio::test(start_paused = true)]
async fn a_growing_archive_downloads_tables_until_its_newest_group_is_read() {
	let archive = archive([vec![heavy(0, &[60_000])], vec![piece(1, 0..2)]]).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let mut held = take(&broadcast, 0).await;
	media(&archive);

	archive.object("video", 2, vec![piece(1, 2..4)]).await;
	sleep(3 * REFRESH).await;
	assert_eq!(
		media(&archive).as_slice(),
		std::slice::from_ref(&(0..PREFIX)),
		"a continuation"
	);
	archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
	sleep(3 * REFRESH).await;
	assert_eq!(
		media(&archive).as_slice(),
		std::slice::from_ref(&(0..PREFIX)),
		"a newer group"
	);
	let mut last = heavy(4, &[60_000]);
	last.end = None;
	archive
		.object_v3("video", vec![heavy(3, &[60_000]), last], vec![])
		.await;
	sleep(3 * REFRESH).await;
	assert_eq!(
		media(&archive).as_slice(),
		std::slice::from_ref(&(0..PREFIX)),
		"newer groups at once"
	);

	assert_eq!(count(&mut take(&broadcast, 1).await).await.unwrap(), 4);
	assert_eq!(count(&mut take(&broadcast, 3).await).await.unwrap(), 1);
	assert_eq!(read_range(&broadcast, "video", from(2000).with_end(2000)).await, [2000]);
	media(&archive);

	// Its first reader takes the newest group, and with it everything after, each in one GET.
	let mut newest = take(&broadcast, 4).await;
	assert!(newest.read_frame().await.unwrap().is_some());
	assert_eq!(media(&archive).len(), 1);
	archive.object("video", 1, vec![piece(4, 1..2)]).await;
	archive.object_v3("video", vec![heavy(5, &[60_000])], vec![]).await;
	assert_eq!(count(&mut newest).await.unwrap(), 1);
	let reads = media(&archive);
	assert!(
		reads.len() == 2 && reads.iter().all(|read| read.start == 0 && read.end > PREFIX),
		"{reads:?}"
	);
	assert_eq!(count(&mut held).await.unwrap(), 1);
}

/// A reader taking the newest group while a refresh reads a continuation or a newer group gets
/// every frame once.
#[tokio::test(start_paused = true)]
async fn a_newest_group_taken_during_a_refresh_is_read_whole() {
	for continues in [true, false] {
		let archive = archive([vec![heavy(0, &[60_000])], vec![piece(1, 0..2)]]).await;
		let (broadcast, _run) = serve(&archive.store).await;
		let _held = take(&broadcast, 0).await;
		let (sequence, frame) = if continues { (1, 2) } else { (2, 0) };
		let gate = archive.store.inner().stall_gets(&key(sequence, frame));
		match continues {
			true => archive.object("video", 2, vec![piece(1, 2..4)]).await,
			false => archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await,
		}
		sleep(3 * REFRESH).await;
		let mut newest = take(&broadcast, 1).await;
		sleep(REFRESH).await;
		gate.add_permits(100);
		if continues {
			sleep(3 * REFRESH).await;
			archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
		}
		assert_eq!(count(&mut newest).await.unwrap(), if continues { 4 } else { 2 });
		assert_eq!(fetch(&broadcast, "video", 2000).await.unwrap().len(), 1);
	}
}

/// A newest group split across a small object, which its table brings along, and a large one is
/// written once both are there.
#[tokio::test(start_paused = true)]
async fn a_newest_group_partly_at_hand_is_read_whole() {
	let archive = archive([vec![heavy(0, &[60_000]), heavy(1, &[10])]]).await;
	let mut head = heavy(2, &[10]);
	head.end = None;
	archive.object("video", 0, vec![head]).await;
	let mut tail = heavy(2, &[1, 60_000]);
	tail.frames.drain(..1);
	archive.object("video", 1, vec![tail]).await;
	let (broadcast, _run) = serve(&archive.store).await;
	assert_eq!(fetch(&broadcast, "video", 0).await.unwrap().len(), 1);
	let reads = media(&archive);
	let large = reads.iter().filter(|read| read.end > PREFIX);
	assert_eq!(large.count(), 1, "{reads:?}");
	assert_eq!(count(&mut take(&broadcast, 2).await).await.unwrap(), 2);
}

/// A newest group that can't be served, its head pruned or its first frame off its key, is passed
/// over from its table alone, at the start and while followed.
#[tokio::test(start_paused = true)]
async fn an_unservable_newest_group_is_passed_over() {
	for pruned in [true, false] {
		let refused = |sequence: u64| match pruned {
			true => (1, vec![piece(sequence, 1..3)]),
			false => {
				let mut entry = piece(sequence, 0..2);
				entry.sequence -= 1;
				(0, vec![entry])
			}
		};
		let archive = archive([vec![heavy(0, &[60_000])]]).await;
		let (frame, entries) = refused(1);
		archive.object("video", frame, entries).await;
		let (broadcast, _run) = serve(&archive.store).await;
		let mut held = take(&broadcast, 0).await;
		archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
		sleep(3 * REFRESH).await;
		archive.object_v3("video", vec![heavy(3, &[60_000])], vec![]).await;
		sleep(3 * REFRESH).await;
		let (frame, entries) = refused(4);
		archive.object("video", frame, entries).await;
		sleep(3 * REFRESH).await;
		archive.object_v3("video", vec![heavy(5, &[60_000])], vec![]).await;
		assert_eq!(count(&mut take(&broadcast, 5).await).await.unwrap(), 1);
		assert_eq!(count(&mut held).await.unwrap(), 1);
	}

	// Following tables alone, as nobody took the group before it.
	let archive = archive([vec![heavy(0, &[60_000])], vec![heavy(1, &[60_000])]]).await;
	let (broadcast, run) = serve(&archive.store).await;
	let _held = take(&broadcast, 0).await;
	archive
		.object("video", 1, vec![piece(2, 1..3), heavy(3, &[60_000])])
		.await;
	assert_eq!(count(&mut take(&broadcast, 3).await).await.unwrap(), 1);
	assert!(!run.is_finished());
}

/// A time past the end of the newest group starts at the next one, whether or not anybody read the
/// newest, and without downloading it.
#[tokio::test(start_paused = true)]
async fn a_time_past_the_newest_group_never_reads_it() {
	for (finished, history) in [(true, true), (true, false), (false, true), (false, false)] {
		let mut last = heavy(1, &[60_000]);
		last.end = Some(1250);
		let archive = archive([vec![heavy(0, &[60_000])], vec![last]]).await;
		let newest = payload(&archive, 1, 1).await;
		if finished {
			archive.complete().await;
		}
		let (broadcast, _run) = serve(&archive.store).await;
		if history {
			assert_eq!(fetch(&broadcast, "video", 0).await.unwrap().len(), 1);
		}
		for read in [false, true] {
			let context = format!("finished {finished}, history {history}, read {read}");
			let range = from(1500).with_end(1900);
			assert_eq!(
				read_range(&broadcast, "video", range).await,
				Vec::<u64>::new(),
				"{context}"
			);
			if read {
				break;
			}
			assert!(!media(&archive).contains(&newest), "{context}");
			assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), 1);
		}
		if !finished {
			archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
			assert_eq!(read_range(&broadcast, "video", from(1500)).await, [2000]);
		}
	}
}

/// A live join within an age budget starts at the newest group, which holds more than the budget,
/// rather than in the history below it.
#[tokio::test(start_paused = true)]
async fn a_budgeted_live_join_starts_at_the_newest_group() {
	let long = |sequence: u64, frames: Range<u64>, end: bool| Entry {
		sequence: sequence * 1000,
		end: end.then_some((sequence + 9) * 1000),
		frames: frames
			.map(|index| Frame {
				timestamp: Some((sequence + index) * 1000),
				payload: vec![sequence as u8; 30_000].into(),
			})
			.collect(),
	};
	for (finished, ended, split) in [
		(true, true, false),
		(false, true, false),
		(false, false, false),
		(false, false, true),
	] {
		let archive = archive([vec![long(0, 0..9, true)], vec![long(10, 0..9, true)]]).await;
		let cut = if split { 4 } else { 9 };
		archive.object("video", 0, vec![long(20, 0..cut, ended)]).await;
		if split {
			archive.object("video", cut, vec![long(20, cut..9, ended)]).await;
		}
		if finished {
			archive.complete().await;
		}
		archive.store.inner().downloads();
		let (broadcast, _run) = serve(&archive.store).await;
		let track = broadcast.consume().track("video").unwrap();
		let max = Some(Duration::from_secs(2));
		let live = track::Range::from(track::Start::Live { min: None, max }).with_order(Order::Ascending);
		let subscription = Subscription::default().with_ranges([live]);
		let mut reader = track.subscribe(subscription).await.unwrap().ordered();
		let context = format!("finished {finished}, ended {ended}, split {split}");
		assert_eq!(sequence(&mut reader).await, Some(20_000), "{context}");
		let reads = archive.store.inner().downloads();
		assert!(
			(reads.iter()).all(|(path, read)| path.contains("20000") || read.end <= PREFIX),
			"{context}: {reads:?}"
		);
	}
}

/// A cold archive live join starts at the time cutoff, without reading older object tables.
#[tokio::test(start_paused = true)]
async fn a_cold_budgeted_live_join_starts_at_the_time_cutoff() {
	let archive = archive((0..=20).map(|sequence| vec![heavy(sequence, &[60])])).await;
	let (broadcast, _run) = serve(&archive.store).await;
	let track = broadcast.consume().track("video").unwrap();
	let live = track::Range::from(track::Start::Live {
		min: None,
		max: Some(Duration::from_secs(2)),
	})
	.with_order(Order::Ascending);
	let subscription = Subscription::default().with_ranges([live]);
	let mut reader = track.subscribe(subscription).await.unwrap().ordered();
	assert_eq!(sequence(&mut reader).await, Some(18_000));
	// Each object fits its first read, so any read of an older one counts, not only its payload.
	let reads = archive.store.inner().downloads();
	let window = ["18000", "19000", "20000"];
	assert!(
		(reads.iter())
			.filter(|(path, _)| !path.ends_with(layout::TRACK_INFO) && !path.ends_with(layout::TRACK_END))
			.all(|(path, _)| window.iter().any(|start| path.contains(start))),
		"{reads:?}"
	);
}

/// A reader that took the newest group finishes it though a newer one, found before it was
/// downloaded, put it past the retention window.
#[tokio::test(start_paused = true)]
async fn a_taken_newest_group_outlives_retention() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let archive = archive([vec![heavy(1, &[60_000])]]).await;
	let window = Duration::from_secs(600);
	clock.advance(2 * window).unwrap();
	let broadcast = broadcast::Info::new().produce();
	let config = Config::default().with_retention(window);
	let consumer = Consumer::open(archive.store.clone(), broadcast.clone(), config);
	let mut run = Box::pin(consumer.await.unwrap().run());
	let track = broadcast.consume().track("video").unwrap();
	let mut reader = Box::pin(async { track.subscribe(None).await.unwrap().ordered() });
	let mut reader = loop {
		assert!(futures_util::poll!(&mut run).is_pending());
		if let Poll::Ready(reader) = futures_util::poll!(&mut reader) {
			break reader;
		}
	};
	// The group is pending before its reader takes it, once a refresh already lists its successor.
	for _ in 0..100 {
		assert!(futures_util::poll!(&mut run).is_pending());
	}
	let gate = archive.store.inner().stall_gets(&key(2, 0));
	archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
	clock.advance(2 * REFRESH).unwrap();
	for _ in 0..100 {
		assert!(futures_util::poll!(&mut run).is_pending());
	}
	let mut taken = reader.next_group().await.unwrap().unwrap();
	assert_eq!(taken.start, 1000);
	gate.add_permits(100);
	let read = async {
		let mut frames = 0;
		while taken.read_frame().await.unwrap().is_some() {
			frames += 1;
		}
		frames
	};
	let mut read = Box::pin(read);
	let frames = loop {
		assert!(futures_util::poll!(&mut run).is_pending());
		if let Poll::Ready(frames) = futures_util::poll!(&mut read) {
			break frames;
		}
		tokio::task::yield_now().await;
	};
	assert_eq!(frames, 1);
}

/// The store pruning the newest group before anyone reads it costs only that group.
#[tokio::test(start_paused = true)]
async fn a_newest_group_pruned_before_its_reader_drops_alone() {
	for finished in [true, false] {
		let mut last = heavy(1, &[60_000]);
		last.end = last.end.filter(|_| finished);
		let archive = archive([vec![heavy(0, &[60_000])], vec![last]]).await;
		if finished {
			archive.complete().await;
		}
		let (broadcast, _run) = serve(&archive.store).await;
		let mut held = take(&broadcast, 0).await;
		archive.prune("video", 1000).await;
		let mut newest = take(&broadcast, 1).await;
		assert!(count(&mut newest).await.is_err());
		not_found(fetch(&broadcast, "video", 1000).await);
		assert_eq!(count(&mut held).await.unwrap(), 1);
		if !finished {
			archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
			assert_eq!(fetch(&broadcast, "video", 2000).await.unwrap().len(), 1);
		}
	}
}

/// A store failing to serve the newest group fails its readers alone, and once it recovers the
/// group reads whole and its time still resolves to it.
#[tokio::test(start_paused = true)]
async fn an_unreadable_newest_group_is_asked_again() {
	for (finished, ended) in [(true, true), (true, false), (false, true), (false, false)] {
		let mut last = heavy(1, &[60_000]);
		last.end = last.end.filter(|_| ended);
		let archive = archive([vec![heavy(0, &[60_000])], vec![last]]).await;
		if finished {
			archive.complete().await;
		}
		let (broadcast, run) = serve(&archive.store).await;
		let mut history = subscribe(&broadcast, "video").await;
		let mut held = group(&mut history).await.unwrap();
		archive.store.inner().fail_gets(&key(1, 0));
		assert!(count(&mut take(&broadcast, 1).await).await.is_err());
		assert!(fetch(&broadcast, "video", 1000).await.is_err());
		assert!(!run.is_finished());
		archive.store.inner().heal_gets();
		assert_eq!(count(&mut held).await.unwrap(), 1);
		if !finished && !ended {
			// Still open, so it only ends whole once a newer group follows it.
			archive.object("video", 1, vec![piece(1, 1..2)]).await;
			archive.object_v3("video", vec![heavy(2, &[60_000])], vec![]).await;
			sleep(3 * REFRESH).await;
		}
		let frames = if finished || ended { 1 } else { 2 };
		let mut newest = group(&mut history).await.unwrap();
		assert_eq!((newest.start, count(&mut newest).await.unwrap()), (1000, frames));
		let range = from(1500).with_end(1500);
		assert_eq!(
			read_range(&broadcast, "video", range).await,
			[1000],
			"finished {finished}"
		);
		assert_eq!(fetch(&broadcast, "video", 1000).await.unwrap().len(), frames);
	}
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
			let read = futures_util::future::join_all(fetches).await;
			for (key, read) in keys.iter().zip(read) {
				let read = read.unwrap_or_else(|_| panic!("seed {seed}: {key} of {keys:?} stalled"));
				assert_eq!(read, held.contains(key).then_some(2), "seed {seed}: {key} of {keys:?}");
			}
		}
	}
}
