use super::*;

#[test]
fn addresses() {
	let refused = "
		0.42.0.1 10.1.2.3 100.64.0.0 100.127.255.255 127.255.0.1 169.254.1.2
		172.16.0.1 172.31.255.255 192.0.0.8 192.0.0.170 192.0.2.1 192.88.99.2
		192.168.0.1 198.18.0.0 198.19.255.255 198.51.100.1 203.0.113.1
		224.0.0.1 239.255.255.255 240.0.0.1 255.255.255.255
		:: ::1 ::127.0.0.1 64:ff9b::808:808 64:ff9b:1:1::1 100::1 100:0:0:1::1
		2001::1 2001:2::1 2001:db8::1 2002::1 3fff:fff::1 5f00::1
		fc00::1 fdff::1 fe80::1 febf::1 ff0e::1";
	let public = "
		1.1.1.1 100.63.255.255 100.128.0.0 172.32.0.1 192.0.0.9 192.0.0.10 198.20.0.0
		2001:1::3 2001:3::1 2001:4:112::1 2001:4860:4860::8888 2606:4700:4700::1111 3fff:1000::1";

	for (allowed, addresses) in [(false, refused), (true, public)] {
		for address in addresses.split_ascii_whitespace() {
			let ip = address.parse().unwrap();
			assert!(DialPolicy::default().allows(ip));
			assert!(DialPolicy::any().allows(ip));
			assert_eq!(DialPolicy::public().allows(ip), allowed, "{ip}");
			if let IpAddr::V4(v4) = ip {
				assert_eq!(DialPolicy::public().allows(v4.to_ipv6_mapped().into()), allowed, "{ip}");
			}
		}
	}
}
