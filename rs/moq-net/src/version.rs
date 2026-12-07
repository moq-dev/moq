use std::fmt;
use std::str::FromStr;

use crate::{coding, ietf, lite};

/// ALPN strings for supported versions, most-preferred first. `ALPNS[0]` is the
/// newest moq-lite ALPN that both sides converge on.
///
/// The opt-in drafts are absent, so only a caller that names one offers it:
/// `ALPN_LITE_08_WIP`, whose wire is still work in progress, and `ALPN_23`, whose port is
/// a spike.
pub const ALPNS: &[&str] = &[
	ALPN_LITE_07,
	ALPN_LITE_06,
	ALPN_LITE_05,
	ALPN_LITE_04,
	ALPN_LITE_03,
	ALPN_LITE,
	ALPN_22,
	ALPN_20,
	ALPN_18,
];

// ALPN constants
pub(crate) const ALPN_LITE: &str = "moql";
pub(crate) const ALPN_LITE_03: &str = "moq-lite-03";
pub(crate) const ALPN_LITE_04: &str = "moq-lite-04";
pub(crate) const ALPN_LITE_05: &str = "moq-lite-05";
pub(crate) const ALPN_LITE_06: &str = "moq-lite-06";
pub(crate) const ALPN_LITE_07: &str = "moq-lite-07";
pub(crate) const ALPN_LITE_08_WIP: &str = "moq-lite-08-wip";
pub(crate) const ALPN_18: &str = "moqt-18";
pub(crate) const ALPN_20: &str = "moqt-20";
pub(crate) const ALPN_22: &str = "moqt-22";
pub(crate) const ALPN_23: &str = "moqt-23";

const ALL: [Version; 12] = [
	Version::lite(lite::Version::Lite08),
	Version::lite(lite::Version::Lite07),
	Version::lite(lite::Version::Lite06),
	Version::lite(lite::Version::Lite05),
	Version::lite(lite::Version::Lite04),
	Version::lite(lite::Version::Lite03),
	Version::lite(lite::Version::Lite02),
	Version::lite(lite::Version::Lite01),
	Version::ietf(ietf::Version::Draft23),
	Version::ietf(ietf::Version::Draft22),
	Version::ietf(ietf::Version::Draft20),
	Version::ietf(ietf::Version::Draft18),
];

/// The draft a [`Version`] names, which only this crate tells apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Draft {
	/// A `moq-lite` draft, the simplified protocol this project specifies.
	Lite(lite::Version),
	/// An IETF `moq-transport` draft.
	Ietf(ietf::Version),
}

/// A MoQ protocol version, such as `moq-lite-06`.
///
/// Opaque: parse it ([`FromStr`]), print it, and ask [`is_lite`](Self::is_lite) or
/// [`alpn`](Self::alpn), so adding or dropping a draft is never an API change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Version(pub(crate) Draft);

impl Version {
	pub(crate) const fn lite(version: lite::Version) -> Self {
		Self(Draft::Lite(version))
	}

	pub(crate) const fn ietf(version: ietf::Version) -> Self {
		Self(Draft::Ietf(version))
	}

	/// Every version this crate speaks, newest first, including the opt-in drafts that
	/// [`Versions::default`] leaves out.
	pub const ALL: &'static [Version] = &ALL;

	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn session_code(self, error: &crate::SessionError) -> u32 {
		match self.0 {
			Draft::Lite(_) => crate::lite::error::to_session_code(error),
			Draft::Ietf(_) => crate::ietf::error::to_session_code(error),
		}
	}

	/// Whether the client's SETUP can carry its connection credential (see
	/// `Client::with_token`, behind the `async` feature). Every moq-transport draft can;
	/// moq-lite gained it in lite-07, so older versions need the credential in the URL.
	pub(crate) fn has_setup_token(self) -> bool {
		match self.0 {
			Draft::Lite(version) => version.has_auth(),
			Draft::Ietf(_) => true,
		}
	}

	/// Whether SETUP carries the request path, so a transport with no request URI (native
	/// QUIC, qmux over TCP) can still name its target: moq-lite-05 and newer, and every
	/// moq-transport draft.
	pub fn has_request_path(&self) -> bool {
		match self.0 {
			Draft::Lite(version) => version.has_setup_stream(),
			Draft::Ietf(_) => true,
		}
	}

	/// This version's handshake name, wire code, and ALPN: the one table the accessors read.
	const fn info(self) -> (&'static str, u64, &'static str) {
		match self.0 {
			Draft::Lite(lite::Version::Lite01) => ("moq-lite-01", 0xff0dad01, ALPN_LITE),
			Draft::Lite(lite::Version::Lite02) => ("moq-lite-02", 0xff0dad02, ALPN_LITE),
			Draft::Lite(lite::Version::Lite03) => ("moq-lite-03", 0xff0dad03, ALPN_LITE_03),
			Draft::Lite(lite::Version::Lite04) => ("moq-lite-04", 0xff0dad04, ALPN_LITE_04),
			Draft::Lite(lite::Version::Lite05) => ("moq-lite-05", 0xff0dad05, ALPN_LITE_05),
			Draft::Lite(lite::Version::Lite06) => ("moq-lite-06", 0xff0dad06, ALPN_LITE_06),
			Draft::Lite(lite::Version::Lite07) => ("moq-lite-07", 0xff0dad07, ALPN_LITE_07),
			Draft::Lite(lite::Version::Lite08) => ("moq-lite-08-wip", 0xff0dad08, ALPN_LITE_08_WIP),
			Draft::Ietf(ietf::Version::Draft18) => ("moq-transport-18", 0xff000012, ALPN_18),
			Draft::Ietf(ietf::Version::Draft20) => ("moq-transport-20", 0xff000014, ALPN_20),
			Draft::Ietf(ietf::Version::Draft22) => ("moq-transport-22", 0xff000016, ALPN_22),
			Draft::Ietf(ietf::Version::Draft23) => ("moq-transport-23", 0xff000017, ALPN_23),
		}
	}

	/// Handshake / config name, e.g. `moq-lite-05` or `moq-transport-22`.
	pub fn as_str(&self) -> &'static str {
		self.info().0
	}

	/// Parse from wire version code (used during SETUP negotiation).
	pub(crate) fn from_code(code: u64) -> Option<Self> {
		ALL.iter().copied().find(|version| version.code() == code)
	}

	/// Get the wire version code.
	pub(crate) fn code(&self) -> u64 {
		self.info().1
	}

	/// Returns the ALPN string for this version.
	pub fn alpn(&self) -> &'static str {
		self.info().2
	}

	/// The version a transport's ALPN pins, or `None` for an unknown ALPN and for `moql`,
	/// whose versions negotiate in a bidi SETUP.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn pinned(alpn: &str) -> Option<Self> {
		ALL.iter()
			.copied()
			.find(|version| alpn != ALPN_LITE && version.alpn() == alpn)
	}

	/// Whether SETUP selecting this version ends the SETUP stream, the session continuing
	/// as this version's ALPN would rather than on that stream.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn hands_off(self) -> bool {
		matches!(self.0, Draft::Lite(v) if !matches!(v, lite::Version::Lite01 | lite::Version::Lite02))
	}

	/// Whether this is a lite protocol version.
	pub fn is_lite(&self) -> bool {
		match self.0 {
			Draft::Lite(_) => true,
			Draft::Ietf(_) => false,
		}
	}
}

impl fmt::Display for Version {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.write_str(self.as_str())
	}
}

impl FromStr for Version {
	type Err = String;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		ALL.iter()
			.find(|version| version.as_str() == s)
			.copied()
			.ok_or_else(|| format!("unknown version: {s}"))
	}
}

impl serde::Serialize for Version {
	fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
		serializer.serialize_str(&self.to_string())
	}
}

impl<'de> serde::Deserialize<'de> for Version {
	fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
		let s = String::deserialize(deserializer)?;
		s.parse().map_err(serde::de::Error::custom)
	}
}

impl TryFrom<coding::Version> for Version {
	type Error = ();

	fn try_from(value: coding::Version) -> Result<Self, Self::Error> {
		Self::from_code(value.0).ok_or(())
	}
}

impl<'a> coding::Decode<'a, Version> for Version {
	fn decode(r: &mut coding::Decoder<'_>, version: Version) -> Result<Self, coding::DecodeError> {
		coding::Version::decode(r, version).and_then(|v| v.try_into().map_err(|_| coding::DecodeError::InvalidValue))
	}
}

impl coding::Encode<Version> for Version {
	fn encode(&self, w: &mut coding::Encoder<'_>, v: Version) -> Result<(), coding::EncodeError> {
		coding::Version::from(*self).encode(w, v)
	}
}

impl From<Version> for coding::Version {
	fn from(value: Version) -> Self {
		Self(value.code())
	}
}

/// A set of supported MoQ versions.
#[derive(Debug, Clone)]
pub struct Versions(Vec<Version>);

impl Versions {
	/// Compute the unique ALPN strings needed for these versions.
	pub fn alpns(&self) -> Vec<&'static str> {
		let mut alpns = Vec::new();
		for v in &self.0 {
			let alpn = v.alpn();
			if !alpns.contains(&alpn) {
				alpns.push(alpn);
			}
		}
		alpns
	}

	/// The moq-lite versions in this set, which a session without a versioned ALPN (`moql`,
	/// or WebTransport with no subprotocol) negotiates in the bidi SETUP, or `None` if there
	/// are none. moq-transport negotiates only by ALPN.
	#[cfg_attr(not(feature = "async"), allow(dead_code, reason = "async-only"))]
	pub(crate) fn lite(&self) -> Option<Versions> {
		let lite: Vec<Version> = self.0.iter().filter(|v| v.is_lite()).copied().collect();
		(!lite.is_empty()).then_some(Versions(lite))
	}

	/// Return only versions present in both self and other, or `None` if the intersection is empty.
	#[deprecated(note = "iterate the set and keep what the other contains")]
	pub fn filter(&self, other: &Versions) -> Option<Versions> {
		let filtered: Vec<Version> = self.0.iter().filter(|v| other.0.contains(v)).copied().collect();
		(!filtered.is_empty()).then_some(Versions(filtered))
	}

	/// Check if a specific version is in this set.
	#[deprecated(note = "use `contains`")]
	pub fn select(&self, version: Version) -> Option<Version> {
		self.0.contains(&version).then_some(version)
	}

	/// Returns `true` if the set includes this version.
	pub fn contains(&self, version: &Version) -> bool {
		self.0.contains(version)
	}

	/// Iterate the set in preference order, most preferred first.
	pub fn iter(&self) -> impl Iterator<Item = &Version> {
		self.0.iter()
	}
}

/// The stable versions, newest first.
///
/// The opt-in drafts are excluded, so each is offered only when a caller names it:
/// `moq-lite-08-wip`, whose wire is still work in progress, and `moq-transport-23`, whose
/// port is incomplete. [`Version::ALL`] includes both.
impl Default for Versions {
	fn default() -> Self {
		Self(
			ALL.iter()
				.filter(|version| {
					!matches!(
						version.0,
						Draft::Lite(lite::Version::Lite08) | Draft::Ietf(ietf::Version::Draft23)
					)
				})
				.copied()
				.collect(),
		)
	}
}

impl From<Version> for Versions {
	fn from(value: Version) -> Self {
		Self(vec![value])
	}
}

impl From<Vec<Version>> for Versions {
	fn from(value: Vec<Version>) -> Self {
		Self(value)
	}
}

impl<const N: usize> From<[Version; N]> for Versions {
	fn from(value: [Version; N]) -> Self {
		Self(value.to_vec())
	}
}

impl From<Versions> for coding::Versions {
	fn from(value: Versions) -> Self {
		let inner: Vec<coding::Version> = value.0.into_iter().map(|v| v.into()).collect();
		coding::Versions::from(inner)
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn default_versions_prefer_lite_07() {
		let newest = Version::lite(lite::Version::Lite07);
		assert_eq!(newest.alpn(), "moq-lite-07");
		assert_eq!(newest.to_string(), "moq-lite-07");
		assert_eq!("moq-lite-07".parse::<Version>(), Ok(newest));
		assert_eq!(Versions::default().iter().next(), Some(&newest));
		assert_eq!(Versions::default().alpns().first(), Some(&newest.alpn()));
		assert_eq!(ALPNS.first(), Some(&newest.alpn()));

		// Older versions remain the fallback.
		assert!(Versions::default().contains(&Version::lite(lite::Version::Lite06)));
	}

	#[test]
	fn wip_identifiers_are_unknown() {
		assert!("moq-lite-07-wip".parse::<Version>().is_err());
		assert!("moq-lite-06-wip".parse::<Version>().is_err());
		assert!("moq-lite-08".parse::<Version>().is_err());
		assert!(!ALPNS.contains(&"moq-lite-07-wip"));
	}

	#[test]
	fn lite_08_wip_is_opt_in_only() {
		let wip = Version::lite(lite::Version::Lite08);
		assert_eq!(wip.alpn(), "moq-lite-08-wip");
		assert_eq!(wip.to_string(), "moq-lite-08-wip");
		assert_eq!("moq-lite-08-wip".parse::<Version>(), Ok(wip));
		assert_eq!(Version::from_code(wip.code()), Some(wip));
		assert!(Version::ALL.contains(&wip));

		assert!(!Versions::default().contains(&wip));
		assert!(!ALPNS.contains(&wip.alpn()));
		assert_eq!(Versions::from(wip).alpns(), [wip.alpn()]);
		// A `moql` session negotiates it in SETUP once a caller names it.
		assert!(Versions::from(wip).lite().is_some());
	}

	#[test]
	fn table_round_trips() {
		for &version in Version::ALL {
			assert_eq!(Version::from_code(version.code()), Some(version));
			assert_eq!(version.as_str().parse::<Version>(), Ok(version));
		}
	}

	#[test]
	fn pinned_alpns() {
		for &version in Version::ALL {
			let pinned = Version::pinned(version.alpn());
			match version.alpn() {
				// The shared `moql` ALPN negotiates its version in SETUP.
				ALPN_LITE => assert_eq!(pinned, None),
				_ => assert_eq!(pinned, Some(version)),
			}
		}
		assert_eq!(Version::pinned("moq-lite-08"), None);
		assert_eq!(Version::pinned("h3"), None);
	}
}
