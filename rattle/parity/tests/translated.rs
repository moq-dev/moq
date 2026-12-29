//! Compares the translation of every script with what Rattle's interpreter answered. `rs/kixel-net` and `rs/moq-net` compare
//! those answers with the Rust that ships.

mod cases;

macro_rules! agree {
	($($name:ident)*) => {
		$(#[test]
		fn $name() {
			cases::agree(stringify!($name), parity::$name);
		})*
	};
}

agree! {
	before_mut_cases coding_cases drain_cases hub_cases mesh_cases rangemap_cases request_cases store_cases tree_cases
}
