use super::address_in_use;

#[test]
fn recognizes_occupied_ports() {
	assert!(address_in_use("Error opening output files: Address already in use"));
	assert!(address_in_use(
		"Error opening output files: Error number -10048 occurred"
	));
	assert!(address_in_use("Error opening output files: WSAEADDRINUSE"));
}

#[test]
fn connection_refused_on_port_10048() {
	assert!(!address_in_use(
		"Error opening output srt://127.0.0.1:10048?mode=listener: Error number -10061 occurred"
	));
}
