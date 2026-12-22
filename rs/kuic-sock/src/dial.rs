use std::net::IpAddr;

/// Which remote addresses a gateway client may dial. Defaults to unrestricted access.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DialPolicy(Scope);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Scope {
	#[default]
	Any,
	Public,
}

impl DialPolicy {
	/// Permit every address, including loopback and private networks.
	pub fn any() -> Self {
		Self::default()
	}

	/// Permit only public unicast destinations, excluding translation and transition prefixes.
	///
	/// This also refuses DNS64 answers in the standard NAT64 prefixes, even for public IPv4.
	/// Classification is independent of the host's routes and custom NAT mappings.
	pub fn public() -> Self {
		Self(Scope::Public)
	}

	/// Whether a socket may connect or send to this IP, including IPv4 mapped into IPv6.
	pub fn allows(&self, ip: IpAddr) -> bool {
		matches!(self.0, Scope::Any) || public(ip.to_canonical())
	}
}

// RFC 6890 special-purpose registries, including their globally reachable exceptions.
// std's is_global is unstable and would also admit multicast and well-known NAT64.
fn public(ip: IpAddr) -> bool {
	match ip {
		IpAddr::V4(ip) => match ip.octets() {
			[0 | 224.., ..] => false,                    // this network, multicast, reserved and broadcast
			[100, 64..=127, ..] => false,                // shared address space
			[192, 0, 0, last] => matches!(last, 9 | 10), // PCP and TURN anycast
			[192, 88, 99, _] => false,                   // deprecated 6to4 relay
			[198, 18 | 19, ..] => false,                 // benchmarking
			_ => !(ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_documentation()),
		},
		IpAddr::V6(ip) => match ip.segments() {
			// IETF protocol assignments (2001::/23).
			[0x2001, 1, 0, 0, 0, 0, 0, 1..=3] | [0x2001, 3 | 0x20..=0x3f, ..] | [0x2001, 4, 0x112, ..] => true,
			[0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..] => false,
			// Only global unicast (2000::/3). This excludes both NAT64 prefixes.
			[0x2000..=0x3fff, ..] => true,
			_ => false,
		},
	}
}

#[cfg(test)]
mod test;
