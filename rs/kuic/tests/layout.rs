//! What drivers hold by value, as a production build lays it out, which the crate's own layout
//! test, built for `cfg(test)` with fields and padding of its own, cannot see

/// A one-path connection stays the size it had before multipath, so a field added to it is a
/// measured decision, as `connection::route::tests::one_path_layout` records for the test layout
#[cfg(target_pointer_width = "64")]
#[test]
fn connection_size() {
	assert!(std::mem::size_of::<kuic::connection::Connection>() <= 7664);
}
