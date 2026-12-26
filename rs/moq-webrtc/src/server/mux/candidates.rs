use super::*;

#[test]
fn wildcard_binds_keep_loopback_and_add_each_routed_address_on_the_bound_port() {
	let v4 = "192.168.1.8:4444".parse::<SocketAddr>().unwrap();
	let v6 = "[2001:db8::8]:4444".parse::<SocketAddr>().unwrap();
	let route = |dst: IpAddr| Some(if dst.is_ipv4() { v4.ip() } else { v6.ip() });
	let ipv4 = "0.0.0.0:4444".parse().unwrap();
	let dual = "[::]:4444".parse().unwrap();
	let loop4 = "127.0.0.1:4444".parse::<SocketAddr>().unwrap();
	let loop6 = "[::1]:4444".parse::<SocketAddr>().unwrap();

	assert_eq!(server_candidates(&[], ipv4, route).unwrap(), [loop4, v4]);
	assert_eq!(server_candidates(&[], dual, route).unwrap(), [loop6, v4, v6]);
	assert_eq!(server_candidates(&[], dual, |_| None).unwrap(), [loop6]);
	assert_eq!(server_candidates(&[], ipv4, |_| Some(loop4.ip())).unwrap(), [loop4]);
}

#[test]
fn explicit_addresses_skip_route_discovery() {
	let loopback = "127.0.0.1:4444".parse().unwrap();
	let wildcard = "[::]:4444".parse().unwrap();
	let public = "203.0.113.1:0".parse().unwrap();
	let bound = "203.0.113.1:4444".parse::<SocketAddr>().unwrap();
	let never = |_| panic!("explicit address must skip route discovery");
	assert_eq!(server_candidates(&[], loopback, never).unwrap(), [loopback]);
	assert_eq!(server_candidates(&[public], wildcard, never).unwrap(), [bound]);
}
