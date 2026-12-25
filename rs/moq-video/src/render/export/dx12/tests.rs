use moq_net::Timestamp;

use super::*;
use crate::encode::Backend;
use crate::render::export::Route;
use crate::render::export::tests::{center, exports_the_configured_color, near};
use crate::render::export::texture;

#[test]
fn adapter_luid_preserves_both_halves() {
	for (high, expected) in [(0x1234_5678, 0x1234_5678_89ab_cdef), (-2, 0xffff_fffe_89ab_cdef)] {
		assert_eq!(
			pack_luid(LUID {
				HighPart: high,
				LowPart: 0x89ab_cdef
			}),
			expected
		);
	}
}

#[cfg(feature = "openh264")]
#[tokio::test]
async fn readback_clears_a_previous_adapter() {
	let (device, queue) = dx12(true).await;
	let mut config = crate::encode::Config::new(640, 480, crate::FrameRate::new(30, 1).unwrap());
	config.adapter_luid = Some(42);
	let (exporter, config, _) = Exporter::new(&device, &queue, &config).await.unwrap();
	assert_eq!(exporter.route(), Route::Readback);
	assert_eq!(config.adapter_luid, None);
}

/// A Direct3D12 device on the default adapter, or on the software one (WARP)
/// every Windows host has.
async fn dx12(software: bool) -> (wgpu::Device, wgpu::Queue) {
	let instance = crate::render::tests::instance();
	let options = wgpu::RequestAdapterOptions {
		force_fallback_adapter: software,
		..Default::default()
	};
	let adapter = instance.request_adapter(&options).await.expect("a Direct3D12 adapter");
	crate::render::request_device(&adapter, &Default::default())
		.await
		.expect("a Direct3D12 device")
}

/// A software adapter has no video processor to convert with, so the GPU
/// route is refused at setup, saying why, rather than on the first copy.
#[tokio::test]
async fn a_software_adapter_is_refused_at_setup() {
	let (device, queue) = dx12(true).await;
	let Err(err) = Exporter::open(&device, &queue, Size::new(64, 48), Route::Gpu, Color::BT601) else {
		panic!("WARP exported shared textures");
	};
	assert!(err.to_string().contains("Direct3D11 video device"), "{err}");
}

/// The export reaches the encoder as an NV12 texture, never through the CPU,
/// and the picture survives the conversion.
#[tokio::test]
#[ignore = "needs a hardware Direct3D12 adapter; WARP has no Direct3D11 video device"]
async fn exports_an_nv12_texture() {
	let (device, queue) = dx12(false).await;
	let size = Size::new(64, 48);
	let mut exporter = Exporter::open(&device, &queue, size, Route::Gpu, Color::BT601).unwrap();

	let red = texture(&device, &queue, size, [255, 0, 0, 255]);
	let mut held: Vec<_> = (0..Exporter::DEPTH)
		.map(|_| exporter.copy(&red, Timestamp::ZERO).unwrap().expect("a free slot"))
		.collect();
	assert!(
		exporter.copy(&red, Timestamp::ZERO).unwrap().is_none(),
		"the pool is capped"
	);

	let frame = held.pop().unwrap().wait().unwrap();
	let Surface::Texture(nv12) = &frame.surface else {
		panic!("exported as {:?}", std::mem::discriminant(&frame.surface));
	};
	assert_eq!((nv12.width(), nv12.height()), (size.width, size.height));
	let actual = center(&frame);
	assert!(near(actual, [255, 0, 0, 255]), "{actual:?}");

	// The waited slot comes back once its conversion is read.
	drop(held);
	for _ in 0..Exporter::DEPTH * 2 {
		exporter
			.copy(&red, Timestamp::ZERO)
			.unwrap()
			.expect("a free slot")
			.wait()
			.unwrap();
	}
}

/// The Media Foundation hardware encoder takes the export in place.
#[tokio::test]
#[ignore = "needs a Media Foundation hardware H.264 encoder"]
async fn media_foundation_encodes_the_export_in_place() {
	let (device, queue) = dx12(false).await;
	encode_export(device, queue, Backend::Auto).await;
}

#[tokio::test]
#[ignore = "needs a Media Foundation hardware H.264 encoder"]
async fn exports_the_configured_color_to_media_foundation() {
	let (device, queue) = dx12(false).await;
	exports_the_configured_color(device, queue, "mediafoundation").await;
}

#[tokio::test]
#[ignore = "needs two Direct3D12 GPUs with Media Foundation H.264 encoders"]
async fn media_foundation_encodes_on_each_adapter() {
	let instance = crate::render::tests::instance();
	let mut adapters = std::collections::HashSet::new();
	for adapter in instance.enumerate_adapters(wgpu::Backends::DX12).await {
		let info = adapter.get_info();
		if info.device_type == wgpu::DeviceType::Cpu {
			continue;
		}
		eprintln!("encoding on {}", info.name);
		let (device, queue) = crate::render::request_device(&adapter, &Default::default())
			.await
			.unwrap();
		adapters.insert(encode_export(device, queue, Backend::Named("mediafoundation".into())).await);
	}
	assert!(
		adapters.len() >= 2,
		"expected two distinct hardware adapters, got {adapters:?}"
	);
}

async fn encode_export(device: wgpu::Device, queue: wgpu::Queue, backend: Backend) -> u64 {
	let size = Size::new(640, 480);
	let mut config = crate::encode::Config::new(size.width, size.height, crate::FrameRate::new(30, 1).unwrap());
	config.backend = backend;
	let (mut exporter, config, _) = Exporter::new(&device, &queue, &config).await.unwrap();
	assert_eq!(exporter.route(), Route::Gpu, "Media Foundation reads textures");
	let mut encoder = crate::encode::Encoder::new(&config).unwrap();
	assert_eq!(encoder.name(), "mediafoundation");

	let red = texture(&device, &queue, size, [255, 0, 0, 255]);
	let mut encoded = Vec::new();
	for index in 0..12u64 {
		let timestamp = Timestamp::from_micros(index * 33_333).unwrap();
		let frame = exporter
			.copy(&red, timestamp)
			.unwrap()
			.expect("a free slot")
			.wait()
			.unwrap();
		encoded.extend(encoder.encode_all(&frame).unwrap());
	}
	encoded.extend(encoder.flush_all().unwrap());
	assert!(encoded.first().is_some_and(|encoded| encoded.keyframe));
	config.adapter_luid.expect("pinned to the export adapter")
}
