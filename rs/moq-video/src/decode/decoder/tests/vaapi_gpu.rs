use super::*;

#[test]
#[ignore = "requires VA-API HEVC encode and decode; run just rs gpu"]
fn vaapi_hevc_round_trip() {
	let device = crate::Device::Render(crate::frame::vaapi::test_node());
	let encoder = Encoder::new(&EncodeConfig {
		backend: EncodeBackend::Named("vaapi".into()),
		device: device.clone(),
		codec: crate::encode::Codec::H265,
		// AMD VCN 5 needs at least 384 pixels across.
		..EncodeConfig::new(384, 256, crate::FrameRate::new(30, 1).unwrap())
	})
	.expect("VA-API H.265 encoder");
	let mut config = decode_config(crate::decode::Backend::Named("vaapi".into()));
	config.device = device;
	let decoder = backend::open(&Codec::H265.into(), &config).expect("VA-API H.265 decoder");
	round_trip(encoder, decoder, "vaapi");
}
