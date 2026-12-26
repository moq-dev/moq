use super::*;
use crate::Surface;
use futures_util::poll;
use moq_mux::catalog::{CatalogFormat, Stream as _};

fn picture(pixel: [u8; 4]) -> Arc<Frame> {
	let size = Size::new(16, 12);
	let surface = Surface::rgba(&pixel.repeat(size.pixels() as usize), size).unwrap();
	// The source clock need not even be close to the catalog's.
	Arc::new(Frame::new(Timestamp::from_secs(999).unwrap(), surface))
}

async fn still(producer: &mut Producer, reader: &mut moq_net::track::Subscriber, at: Timestamp) -> bytes::Bytes {
	producer.refresh().await.unwrap();
	let mut group = reader.recv_group().await.unwrap().unwrap();
	let frame = group.read_frame().await.unwrap().unwrap();
	assert_eq!(group.start, at.value());
	assert_eq!(frame.timestamp, at);
	assert!(group.read_frame().await.unwrap().is_none());
	frame.payload
}

fn png_pixels(bytes: &[u8]) -> Vec<u8> {
	let mut reader = png::Decoder::new(std::io::Cursor::new(bytes)).read_info().unwrap();
	let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
	let info = reader.next_frame(&mut pixels).unwrap();
	assert_eq!(
		(info.width, info.height, info.color_type),
		(16, 12, png::ColorType::Rgba)
	);
	pixels
}

fn worker_id(producer: &mut Producer) -> std::thread::ThreadId {
	let (tx, rx) = mpsc::channel();
	producer
		.worker
		.send(move || tx.send(std::thread::current().id()).unwrap())
		.unwrap();
	rx.recv().unwrap()
}

#[tokio::test(start_paused = true)]
async fn refresh_samples_the_latest_picture_on_the_catalog_clock() {
	fn assert_sync<T: Sync>() {}
	assert_sync::<Producer>();

	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let interval = Duration::from_secs(2);
	let red = picture([255, 0, 0, 255]);

	let options = Options::new(Format::Png, red.size(), interval);
	let mut producer = Producer::new(&broadcast, &catalog, options).unwrap();
	let name = producer.name().to_owned();
	let viewer = broadcast.consume();
	let mut catalogs = moq_mux::catalog::Consumer::<()>::new(&viewer, CatalogFormat::Hang)
		.await
		.unwrap();
	let root = catalogs.next().await.unwrap().unwrap().value;
	assert_eq!(
		root.thumbnail.renditions[&name],
		ThumbnailConfig::new("image/png", 16, 12)
	);
	assert_eq!(root.sync.clock, catalog.clock().wall());

	producer.update(red.clone());
	let demand = producer.demand();
	assert!(!demand.wanted());
	assert!(poll!(std::pin::pin!(producer.refresh())).is_pending());
	clock.advance(Duration::from_millis(1)).unwrap();
	let mut reader = viewer.track(&name).unwrap().subscribe(None).await.unwrap();
	assert!(demand.wanted());
	assert_eq!(reader.info().refresh.interval, Some(interval));
	assert!(
		reader.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"encoded before the first reader"
	);
	let first = still(&mut producer, &mut reader, catalog.clock().now()).await;
	let worker_thread = worker_id(&mut producer);
	assert_eq!(
		png_pixels(&first),
		red.surface.to_rgba(&Default::default()).unwrap().data()
	);

	// A change-only source has no second picture to wait for. Multiple asks coalesce.
	let _refresh = reader.refresh();
	let _again = reader.refresh();
	clock.advance(interval).unwrap();
	let same = still(&mut producer, &mut reader, catalog.clock().now()).await;
	assert_eq!(worker_id(&mut producer), worker_thread);
	assert_eq!(png_pixels(&same), png_pixels(&first));

	// A second live join requests a new sample after the interval. Intermediate
	// pictures are replaced even while the request waits.
	let _late = viewer.track(&name).unwrap().subscribe(None).await.unwrap();
	producer.update(picture([0, 255, 0, 255]));
	clock.advance(interval / 2).unwrap();
	assert!(poll!(std::pin::pin!(producer.refresh())).is_pending());
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let blue = picture([0, 0, 255, 255]);
	producer.update(blue.clone());
	clock.advance(interval / 2).unwrap();
	let last = still(&mut producer, &mut reader, catalog.clock().now()).await;
	assert_eq!(
		png_pixels(&last),
		blue.surface.to_rgba(&Default::default()).unwrap().data()
	);
	// The active job cannot complete until finish returns.
	let (started, active) = mpsc::channel();
	let (release, wait) = mpsc::channel();
	producer
		.worker
		.send(move || {
			started.send(()).unwrap();
			wait.recv().unwrap();
		})
		.unwrap();
	active.recv().unwrap();
	drop(producer.finish().unwrap());
	release.send(()).unwrap();
	assert!(reader.recv_group().await.unwrap().is_none());
	assert!(catalog.snapshot().thumbnail.is_empty());
}

#[tokio::test(start_paused = true)]
async fn independent_renditions_wait_for_the_first_frame_and_advance_on_same_tick() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();

	let mut full = Producer::new(
		&broadcast,
		&catalog,
		Options::new(Format::Png, Size::new(16, 12), Duration::ZERO),
	)
	.unwrap();
	let mut small = Producer::new(
		&broadcast,
		&catalog,
		Options::new(Format::Jpeg, Size::new(9, 7), Duration::ZERO),
	)
	.unwrap();
	assert_eq!(catalog.snapshot().thumbnail.renditions.len(), 2);
	let viewer = broadcast.consume();
	let mut reader = viewer.track(small.name()).unwrap().subscribe(None).await.unwrap();

	assert!(poll!(std::pin::pin!(small.refresh())).is_pending());
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let full_name = full.name().to_owned();
	let red = picture([255, 0, 0, 255]);
	small.update(red.clone());
	full.update(red);
	let at = catalog.clock().now();
	let jpeg = still(&mut small, &mut reader, at).await;
	let mut decoder = zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(&jpeg));
	let rgb = decoder.decode().unwrap();
	assert_eq!(decoder.dimensions(), Some((9, 7)));
	assert!(rgb.as_chunks::<3>().0.iter().all(|p| p[0] > p[1] && p[0] > p[2]));
	assert!(poll!(std::pin::pin!(full.refresh())).is_pending());
	let mut other = viewer.track(&full_name).unwrap().subscribe(None).await.unwrap();
	assert!(other.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let image = still(&mut full, &mut other, at).await;
	assert_eq!(
		png_pixels(&image),
		picture([255, 0, 0, 255])
			.surface
			.to_rgba(&Default::default())
			.unwrap()
			.data()
	);
	let finished = full.finish().unwrap();
	assert_eq!(finished.demand().name(), full_name);
	assert!(other.recv_group().await.unwrap().is_none());
	assert_eq!(catalog.snapshot().thumbnail.renditions.len(), 2);
	drop(finished);
	assert_eq!(catalog.snapshot().thumbnail.renditions.len(), 1);
	// On an empty track the join already asks for the first group, so refresh()
	// returns immediately. Keep a prior group to exercise an actual request ticket
	// while the producer is waiting for input.
	small.latest = None;
	let mut request = reader.refresh();
	assert!(poll!(&mut request).is_pending());
	assert!(poll!(std::pin::pin!(small.refresh())).is_pending());
	assert!(poll!(&mut request).is_pending());
	small.update(picture([0, 0, 255, 255]));
	let next = still(
		&mut small,
		&mut reader,
		at.checked_add(Timestamp::from_micros(1).unwrap()).unwrap(),
	)
	.await;
	request.await.unwrap();
	assert_ne!(next, jpeg);
	drop(small.finish().unwrap());
	assert!(catalog.snapshot().thumbnail.is_empty());
}

#[tokio::test(start_paused = true)]
async fn unsupported_renditions_are_refused_before_publication() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	assert!("image/avif".parse::<Format>().is_err());
	for format in [Format::Png, Format::Jpeg] {
		assert_eq!(format.to_string().parse::<Format>().unwrap(), format);
	}
	for (format, size) in [
		(Format::Jpeg, Size::new(65536, 1)),
		(Format::Png, Size::new(0, 12)),
		(Format::Png, Size::new(u32::MAX, u32::MAX)),
	] {
		let mut options = Options::new(format, size, Duration::ZERO);
		options.track = Some("still".into());
		assert!(Producer::new(&broadcast, &catalog, options).is_err());
		assert!(catalog.snapshot().thumbnail.is_empty());
	}
	let mut options = Options::new(Format::Png, Size::new(16, 12), Duration::ZERO);
	options.track = Some("still".into());
	let producer = Producer::new(&broadcast, &catalog, options).unwrap();
	assert_eq!(producer.name(), "still");
}

#[tokio::test(start_paused = true)]
async fn closure_wakes_refresh_before_the_first_picture() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let mut producer = Producer::new(
		&broadcast,
		&catalog,
		Options::new(Format::Png, Size::new(16, 12), Duration::ZERO),
	)
	.unwrap();
	let mut track = Some(producer.track.track().clone());
	let result = kio::wait(|waiter| {
		let result = producer.poll_refresh(waiter);
		if let Some(track) = track.take() {
			assert!(result.is_pending());
			drop(track.finish().unwrap());
		}
		result
	})
	.await;
	assert!(result.is_err());
}

#[tokio::test(start_paused = true)]
async fn cancelled_refresh_keeps_the_in_flight_sample() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let mut producer = Producer::new(
		&broadcast,
		&catalog,
		Options::new(Format::Png, Size::new(16, 12), Duration::ZERO),
	)
	.unwrap();
	let mut reader = producer.track.track().subscribe(None);
	let red = picture([255, 0, 0, 255]);
	producer.update(red.clone());
	// Control completion explicitly so cancellation cannot race a fast encoder.
	let timestamp = producer.track.timestamp(None).unwrap();
	let reply = kio::Producer::new(None);
	producer.state = State::Encoding {
		timestamp,
		result: reply.consume(),
	};
	assert!(poll!(std::pin::pin!(producer.refresh())).is_pending());
	clock.advance(Duration::from_secs(1)).unwrap();
	producer.update(picture([0, 0, 255, 255]));
	*reply.write().ok().unwrap() = Some(Ok(producer.encoder.encode(&red, Rotation::R0, false).unwrap()));
	drop(reply);
	let bytes = still(&mut producer, &mut reader, timestamp).await;
	assert_eq!(
		png_pixels(&bytes),
		red.surface.to_rgba(&Default::default()).unwrap().data()
	);
}

#[test]
fn preview_preserves_aspect_without_upscaling() {
	for (source, expected) in [
		((1920, 1080), (320, 180)),
		((1080, 1920), (180, 320)),
		((123, 67), (123, 67)),
		((1, u32::MAX), (1, 320)),
	] {
		let options = Options::preview(source.into());
		assert_eq!(options.size, expected.into());
		assert_eq!(options.format, Format::Jpeg);
		assert_eq!(options.interval, Duration::from_secs(5));
	}
}

#[test]
fn orient_before_encoding() {
	let source = Size::new(3, 2);
	for (degrees, expected) in [
		(0., [1, 2, 3, 4, 5, 6]),
		(90., [4, 1, 5, 2, 6, 3]),
		(180., [6, 5, 4, 3, 2, 1]),
		(-90., [3, 6, 2, 5, 1, 4]),
	] {
		for flip in [false, true] {
			let rotation = Rotation::from_degrees(degrees);
			let size = Options::preview_oriented(source, rotation, flip).size;
			let pixels = (1..=6).flat_map(|i| [i; 4]).collect();
			let mut rows = expected;
			if flip {
				for row in rows.chunks_exact_mut(size.width as usize) {
					row.reverse();
				}
			}
			assert_eq!(rotation.orient(pixels, size, flip), rows.map(|i| [i; 4]).concat());
		}
	}
}

#[tokio::test(start_paused = true)]
async fn repeated_frame_advances_one_source_tick() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let frame = picture([0, 0, 0, 255]);
	let mut options = Options::new(Format::Png, frame.size(), Duration::ZERO);
	options.timing = Timing::Frame;
	let mut producer = Producer::new(&broadcast, &catalog, options).unwrap();
	let mut reader = broadcast
		.consume()
		.track(producer.name())
		.unwrap()
		.subscribe(None)
		.await
		.unwrap();
	producer.update(frame.clone());
	still(&mut producer, &mut reader, Timestamp::from_micros(999_000_000).unwrap()).await;
	let _refresh = reader.refresh();
	still(&mut producer, &mut reader, Timestamp::from_micros(999_000_001).unwrap()).await;
}
