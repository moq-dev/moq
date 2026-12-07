use super::*;

#[test]
fn zero_names_no_node() {
	assert_eq!(NodeId::new(0), None);
	assert_eq!(NodeId::new(7).map(NodeId::get), Some(7));
}
