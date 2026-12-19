//! Standalone so the bound applies only to the shared path operation, without
//! compiling the JWT or crypto providers in Kani.

#[path = "../src/path/strip.rs"]
mod strip;

/// Encode two nonempty, one-character ASCII segments. The encoder remembers
/// the split independently of the parser, even when either char needs quoting.
#[kani::proof]
#[kani::unwind(7)]
fn split_joined_segments() {
	let [a, b]: [u8; 2] = kani::any();
	kani::assume(a.is_ascii_graphic() && b.is_ascii_graphic());
	let mut bytes = [0; 5];
	let mut len = 0;
	for ch in [a, b] {
		if len > 0 {
			bytes[len] = b'/';
			len += 1;
		}
		if matches!(ch, b'/' | b'\\') {
			bytes[len] = b'\\';
			len += 1;
		}
		bytes[len] = ch;
		len += 1;
	}
	let path = std::str::from_utf8(&bytes[..len]).unwrap();
	let split = if a == b'/' || a == b'\\' { 2 } else { 1 };
	assert_eq!(strip::strip_prefix(path, &path[..split]), Some(&path[split + 1..]));
	assert_eq!(strip::strip_prefix(path, ""), Some(path));
	assert_eq!(strip::strip_prefix(path, path), Some(""));
	// A cut can also split the quoting pair or end just before a quoted slash.
	let cut: usize = kani::any();
	kani::assume(cut > 0 && cut < len && cut != split);
	assert!(strip::strip_prefix(path, &path[..cut]).is_none());
}
