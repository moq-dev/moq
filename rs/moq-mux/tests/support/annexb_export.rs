//! Helpers shared by the `annexb_export` tests here and the private ones in `src/codec/annexb/export/test.rs`.

use bytes::Bytes;
use moq_mux::catalog::Stream;
use moq_mux::codec::h264::Export;

pub(crate) async fn next<S: Stream>(export: &mut Export<S>) -> Bytes {
	kio::clock::timeout(std::time::Duration::from_millis(1), export.next())
		.await
		.expect("a frame is ready")
		.unwrap()
		.expect("the export continues")
}
