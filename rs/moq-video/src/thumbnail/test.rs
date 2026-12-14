use super::*;
use crate::Surface;
use futures::poll;
use moq_mux::catalog::{CatalogFormat, Stream as _};
use moq_net::Timestamp;

fn picture(pixel: [u8; 4]) -> Arc<Frame> {
	let size = Size::new(16, 12);
	let surface = Surface::rgba(&pixel.repeat(size.pixels() as usize), size).unwrap();
	// The source clock need not even be close to the catalog's.
	Arc::new(Frame::new(Timestamp::from_secs(999).unwrap(), surface))
}

async fn still(
	run: &mut std::pin::Pin<Box<impl Future<Output = Result<(), Error>>>>,
	reader: &mut moq_net::track::Subscriber,
	at: Timestamp,
) -> bytes::Bytes {
	let mut group = kio::wait(|waiter| {
		if let Poll::Ready(result) = waiter.poll_future(run.as_mut()) {
			panic!("thumbnail producer ended early: {result:?}");
		}
		reader.poll_recv_group(waiter)
	})
	.await
	.unwrap()
	.unwrap();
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

#[tokio::test(start_paused = true)]
async fn refresh_samples_the_latest_picture_on_the_catalog_clock() {
	let clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let interval = Duration::from_secs(2);
	let red = picture([255, 0, 0, 255]);
	let frames = kio::Producer::new(Some(red.clone()));
	let options = Options::new("image/png", red.size(), interval);
	let producer = Producer::new(&broadcast, &catalog, options).await.unwrap();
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

	let mut run = Box::pin(producer.run(frames.consume()));
	assert!(poll!(&mut run).is_pending());
	clock.advance(Duration::from_millis(1)).unwrap();
	let mut reader = viewer.track(&name).unwrap().subscribe(None).await.unwrap();
	assert_eq!(reader.info().refresh.interval, Some(interval));
	assert!(
		reader.poll_recv_group(&kio::Waiter::noop()).is_pending(),
		"encoded before the first reader"
	);
	let first = still(&mut run, &mut reader, catalog.clock().now()).await;
	assert_eq!(
		png_pixels(&first),
		red.surface.to_rgba(&Default::default()).unwrap().data()
	);

	// A change-only source has no second picture to wait for. Multiple asks coalesce.
	let _refresh = reader.refresh();
	let _again = reader.refresh();
	clock.advance(interval).unwrap();
	let same = still(&mut run, &mut reader, catalog.clock().now()).await;
	assert_eq!(png_pixels(&same), png_pixels(&first));

	// A second live join requests a new sample after the interval. Intermediate
	// pictures are replaced even while the request waits.
	let _late = viewer.track(&name).unwrap().subscribe(None).await.unwrap();
	*frames.write().ok().unwrap() = Some(picture([0, 255, 0, 255]));
	clock.advance(interval / 2).unwrap();
	assert!(poll!(&mut run).is_pending());
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let blue = picture([0, 0, 255, 255]);
	*frames.write().ok().unwrap() = Some(blue.clone());
	clock.advance(interval / 2).unwrap();
	let last = still(&mut run, &mut reader, catalog.clock().now()).await;
	assert_eq!(
		png_pixels(&last),
		blue.surface.to_rgba(&Default::default()).unwrap().data()
	);
	drop(frames);
	run.await.unwrap();
	assert!(reader.recv_group().await.unwrap().is_none());
	assert!(catalog.snapshot().thumbnail.is_empty());
}

#[tokio::test(start_paused = true)]
async fn independent_renditions_wait_for_the_first_frame_and_advance_on_same_tick() {
	let _clock = kio::clock::Manual::new().install(&tokio::runtime::Handle::current());
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	let frames = kio::Producer::new(None);
	let full = Producer::new(
		&broadcast,
		&catalog,
		Options::new("image/png", Size::new(16, 12), Duration::ZERO),
	)
	.await
	.unwrap();
	let small = Producer::new(
		&broadcast,
		&catalog,
		Options::new("image/jpeg", Size::new(9, 7), Duration::ZERO),
	)
	.await
	.unwrap();
	assert_eq!(catalog.snapshot().thumbnail.renditions.len(), 2);
	let viewer = broadcast.consume();
	let mut reader = viewer.track(small.name()).unwrap().subscribe(None).await.unwrap();
	let mut run = Box::pin(small.run(frames.consume()));
	assert!(poll!(&mut run).is_pending());
	assert!(reader.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let full_name = full.name().to_owned();
	let mut full_run = Box::pin(full.run(frames.consume()));
	*frames.write().ok().unwrap() = Some(picture([255, 0, 0, 255]));
	let at = catalog.clock().now();
	let jpeg = still(&mut run, &mut reader, at).await;
	let mut decoder = zune_jpeg::JpegDecoder::new(zune_jpeg::zune_core::bytestream::ZCursor::new(&jpeg));
	let rgb = decoder.decode().unwrap();
	assert_eq!(decoder.dimensions(), Some((9, 7)));
	assert!(rgb.as_chunks::<3>().0.iter().all(|p| p[0] > p[1] && p[0] > p[2]));
	assert!(poll!(&mut full_run).is_pending());
	let mut other = viewer.track(&full_name).unwrap().subscribe(None).await.unwrap();
	assert!(other.poll_recv_group(&kio::Waiter::noop()).is_pending());
	let image = still(&mut full_run, &mut other, at).await;
	assert_eq!(
		png_pixels(&image),
		picture([255, 0, 0, 255])
			.surface
			.to_rgba(&Default::default())
			.unwrap()
			.data()
	);
	let _refresh = reader.refresh();
	*frames.write().ok().unwrap() = Some(picture([0, 0, 255, 255]));
	let next = still(
		&mut run,
		&mut reader,
		at.checked_add(Timestamp::from_micros(1).unwrap()).unwrap(),
	)
	.await;
	assert_ne!(next, jpeg);
	drop(frames);
	run.await.unwrap();
	full_run.await.unwrap();
	assert!(catalog.snapshot().thumbnail.is_empty());
}

#[tokio::test(start_paused = true)]
async fn unsupported_renditions_are_refused_before_publication() {
	let mut broadcast = moq_net::broadcast::Info::new().produce();
	let catalog = moq_mux::catalog::Producer::<()>::new(&mut broadcast, Default::default()).unwrap();
	for (mime, size) in [
		("image/avif", Size::new(16, 12)),
		("image/jpeg", Size::new(65536, 1)),
		("image/png", Size::new(0, 12)),
		("image/png", Size::new(u32::MAX, u32::MAX)),
	] {
		let mut options = Options::new(mime, size, Duration::ZERO);
		options.track = Some("still".into());
		assert!(Producer::new(&broadcast, &catalog, options).await.is_err());
		assert!(catalog.snapshot().thumbnail.is_empty());
	}
	let mut options = Options::new("image/png", Size::new(16, 12), Duration::ZERO);
	options.track = Some("still".into());
	let producer = Producer::new(&broadcast, &catalog, options).await.unwrap();
	assert_eq!(producer.name(), "still");
}
