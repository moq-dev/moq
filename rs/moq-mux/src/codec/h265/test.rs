use super::*;

// x265, 64x64 yuv422p10le (Main 4:2:2 10), with general_inbld_flag set to
// exercise the last byte, which the codec string would otherwise trim.
const SPS_REXT: &[u8] = &[
	0x42, 0x01, 0x01, 0x04, 0x08, 0x00, 0x00, 0x03, 0x00, 0x9d, 0x08, 0x00, 0x00, 0x03, 0x00, 0x01, 0x1e, 0xb0, 0x20,
	0x81, 0x04, 0xd9, 0x65, 0x66, 0x92, 0x4c, 0xaf, 0x01, 0x68, 0x08, 0x00, 0x00, 0x03, 0x00, 0x08, 0x00, 0x00, 0x03,
	0x00, 0xc8, 0x40,
];

#[test]
fn sps_constraints_reach_catalog_and_hvcc() {
	for (nal, flags, codec) in [
		(fixtures::SPS, [0x90, 0, 0, 0, 0, 0], "hvc1.1.6.L93.90"),
		(fixtures::SPS_HDR10, [0x90, 0, 0, 0, 0, 0], "hvc1.2.4.L30.90"),
		(SPS_REXT, [0x9d, 8, 0, 0, 0, 1], "hvc1.4.10.L30.9D.8.0.0.0.1"),
	] {
		let config = config_from_sps(nal, false).unwrap();
		assert_eq!(config.codec.to_string(), codec);
		let hvcc = build_hvcc(&[], &[Bytes::from_static(nal)], &[]).unwrap();
		assert_eq!(&hvcc[6..12], flags);
	}
}
