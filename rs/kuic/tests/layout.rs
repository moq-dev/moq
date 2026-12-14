//! Measure the layout drivers use without the library's test-only fields.

#[cfg(target_pointer_width = "64")]
#[test]
fn connection_size() {
	println!("production Connection: {} B", size_of::<kuic::connection::Connection>());
}
