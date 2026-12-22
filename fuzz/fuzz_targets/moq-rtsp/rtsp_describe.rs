#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
	moq_rtsp::fuzz::rtsp_describe(data);
});
