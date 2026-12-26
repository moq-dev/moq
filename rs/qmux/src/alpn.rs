//! ALPN / subprotocol negotiation helpers shared by TLS and WebSocket transports.
//!
//! Each entry is `(alpn, versions)`: a single ALPN paired with the QMux
//! wire-format versions it can ride on. The wire form `{version.prefix()}{alpn}`
//! is emitted once per version, in order. An empty `versions` slice means
//! every QMux draft this crate knows about ([`Version::ALL`]).
//!
//! Bare version ALPNs (`qmux-02`, `qmux-01`, `qmux-00`, no app protocol
//! attached) are advertised/accepted by default, so a peer that only knows a
//! wire-format version can still connect. Set the `require_protocol` flag to
//! suppress them and advertise/accept only the configured prefixed pairs.
//!
//! [`parse`] recovers `(Version, Option<String>)` from a negotiated wire-format
//! ALPN, refusing anything that names no QMux version.

use crate::{Error, Version};

/// Resolve an entry's `versions` slice: empty falls back to every supported
/// QMux draft, mirroring JS's `null` value.
pub(crate) fn expand_versions(versions: &[Version]) -> &[Version] {
	if versions.is_empty() { Version::ALL } else { versions }
}

/// Build the ALPN list from `(alpn, versions)` entries.
///
/// Each entry emits `{v.prefix()}{alpn}` per version in `expand_versions(versions)`.
/// Unless `require_protocol` is set, the bare version ALPNs (`qmux-02`,
/// `qmux-01`, `qmux-00`) are appended after the prefixed pairs as a fallback for
/// peers that don't want to commit to an app protocol.
///
/// Suitable for TLS ALPN or WebSocket `Sec-WebSocket-Protocol`.
pub(crate) fn build<'a>(
	entries: impl IntoIterator<Item = (&'a str, &'a [Version])>,
	require_protocol: bool,
) -> Vec<String> {
	let mut out: Vec<String> = Vec::new();
	for (alpn, versions) in entries {
		for &version in expand_versions(versions) {
			out.push(format!("{}{}", version.prefix(), alpn));
		}
	}
	if !require_protocol {
		out.extend(Version::ALL.iter().map(|v| v.alpn().to_string()));
	}
	out
}

/// Parse a negotiated wire-format ALPN into `(version, app_protocol)`.
///
/// Recognises `{qmux-VV.}{alpn}` as `(QMuxVV, Some(alpn))` and the bare version ALPN
/// `qmux-VV` as `(QMuxVV, None)`. Anything else, an absent ALPN or a dangling `qmux-VV.` included,
/// names no wire format we speak.
pub(crate) fn parse(alpn: Option<&str>) -> Result<(Version, Option<String>), Error> {
	let alpn = alpn.unwrap_or_default();
	for &v in Version::ALL {
		if alpn == v.alpn() {
			return Ok((v, None));
		}
		// `Subprotocol = Version [ "." ALPN ]`: a dot must be followed by an ALPN.
		if let Some(rest) = alpn.strip_prefix(v.prefix()).filter(|rest| !rest.is_empty()) {
			return Ok((v, Some(rest.to_string())));
		}
	}
	Err(Error::InvalidProtocol(alpn.to_string()))
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn build_lists_what_is_offered() {
		use Version::*;
		type Entries = &'static [(&'static str, &'static [Version])];
		let cases: [(Entries, bool, &[&str]); 6] = [
			// The bare versions follow unless a protocol is required.
			(
				&[("lite", &[QMux01])],
				false,
				&["qmux-01.lite", "qmux-02", "qmux-01", "qmux-00"],
			),
			(&[], false, &["qmux-02", "qmux-01", "qmux-00"]),
			(&[], true, &[]),
			(
				&[("lite", &[QMux01]), ("transport", &[QMux00])],
				true,
				&["qmux-01.lite", "qmux-00.transport"],
			),
			// The listed versions keep their order, and none means every draft.
			(&[("lite", &[QMux00, QMux01])], true, &["qmux-00.lite", "qmux-01.lite"]),
			(
				&[("lite", &[])],
				true,
				&["qmux-02.lite", "qmux-01.lite", "qmux-00.lite"],
			),
		];
		for (entries, require_protocol, expected) in cases {
			assert_eq!(
				build(entries.iter().copied(), require_protocol),
				expected,
				"{entries:?}, {require_protocol}"
			);
		}
	}

	#[test]
	fn parse_reads_only_qmux_versions() {
		for (name, version) in [
			("qmux-02", Version::QMux02),
			("qmux-01", Version::QMux01),
			("qmux-00", Version::QMux00),
		] {
			assert_eq!(parse(Some(name)).unwrap(), (version, None));
			let pair = format!("{name}.moq-lite-04");
			assert_eq!(parse(Some(&pair)).unwrap(), (version, Some("moq-lite-04".to_string())));
			let empty = format!("{name}.");
			assert!(matches!(parse(Some(&empty)), Err(Error::InvalidProtocol(_))), "{empty}");
		}
		for alpn in [
			None,
			Some(""),
			Some("h2"),
			Some("webtransport"),
			Some("webtransport.moq-lite-04"),
		] {
			assert!(
				matches!(parse(alpn), Err(Error::InvalidProtocol(_))),
				"{alpn:?} names no QMux version"
			);
		}
	}
}
