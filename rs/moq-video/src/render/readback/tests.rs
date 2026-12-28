use super::*;
use crate::render::export::tests::gpu;
use crate::render::export::texture;

// The readback lives on the drawing thread and each copy is waited on by the
// consuming one.
const _: fn() = || {
	fn send<T: Send>() {}
	send::<Readback>();
	send::<Pending>();
};

/// A readback hands back exactly what was drawn, unpadded, and drops copies
/// past its depth rather than queuing them.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn round_trips_and_drops_past_its_depth() {
	let (device, queue) = gpu().await.expect("a GPU adapter");
	// 60 pixels is 240 bytes a row, short of the 256-byte copy alignment, so
	// the staging rows are padded and the unpadding is exercised.
	let size = Size::new(60, 32);
	let pixel = [255, 128, 7, 200];
	let drawn = texture(&device, &queue, size, pixel);
	let mut readback = Readback::new(&device, &queue, size).unwrap();

	let mut held: Vec<_> = (0..Readback::DEPTH)
		.map(|_| readback.copy(&drawn).unwrap().expect("a free buffer"))
		.collect();
	assert!(readback.copy(&drawn).unwrap().is_none());

	let rgba = held.pop().unwrap().wait().unwrap();
	assert_eq!(rgba.size(), size);
	assert_eq!(rgba.data(), pixel.repeat((size.width * size.height) as usize));

	// The waited buffer went back to the pool.
	assert!(readback.copy(&drawn).unwrap().is_some());
}

/// A texture of another size or format, or one that cannot be copied from, is
/// refused rather than misread.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn refuses_a_mismatched_texture() {
	let (device, queue) = gpu().await.expect("a GPU adapter");
	let size = Size::new(64, 32);
	let mut readback = Readback::new(&device, &queue, size).unwrap();
	let other = texture(&device, &queue, Size::new(32, 32), [0; 4]);
	assert!(readback.copy(&other).is_err());

	let unreadable = device.create_texture(&wgpu::TextureDescriptor {
		label: None,
		size: extent(size),
		mip_level_count: 1,
		sample_count: 1,
		dimension: wgpu::TextureDimension::D2,
		format: wgpu::TextureFormat::Rgba8Unorm,
		usage: wgpu::TextureUsages::TEXTURE_BINDING,
		texture_binding_view_dimension: None,
		view_formats: &[],
	});
	assert!(readback.copy(&unreadable).is_err());
}

/// One buffer takes every picture in turn: each reads the same as from `wait`,
/// with nothing left from the last, and only the first allocates.
#[tokio::test]
#[ignore = "needs a GPU; run by just rs render-sw"]
async fn wait_into_reuses_its_buffer() {
	let (device, queue) = gpu().await.expect("a GPU adapter");
	// Padded staging rows, as above.
	let size = Size::new(60, 32);
	let drawn = texture(&device, &queue, size, [0; 4]);
	let mut readback = Readback::new(&device, &queue, size).unwrap();

	let mut dst = vec![0xff; 7];
	let mut allocated = None;
	// Past the depth, so the staging buffers have to come back too.
	for frame in 0..2 * Readback::DEPTH as u32 {
		// Every pixel of every frame differs, so a misplaced row shows.
		let pixels: Vec<u8> = (0..size.width * size.height)
			.flat_map(|i| (frame << 16 | i).to_le_bytes())
			.collect();
		queue.write_texture(
			drawn.as_image_copy(),
			&pixels,
			wgpu::TexelCopyBufferLayout {
				offset: 0,
				bytes_per_row: Some(size.width * 4),
				rows_per_image: Some(size.height),
			},
			extent(size),
		);
		let fresh = readback.copy(&drawn).unwrap().expect("a free buffer");
		let reused = readback.copy(&drawn).unwrap().expect("a free buffer");

		reused.wait_into(&mut dst).unwrap();
		assert_eq!(dst, pixels);
		assert_eq!(dst, fresh.wait().unwrap().data());

		let buffer = (dst.as_ptr(), dst.capacity());
		assert_eq!(*allocated.get_or_insert(buffer), buffer, "frame {frame} reallocated");
	}
}
