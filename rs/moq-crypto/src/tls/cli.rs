//! The flat TLS settings the command line, environment, and TOML files share.
//!
//! [`Connect`] and [`Listen`] are data: they compare, serialize, and hold whatever was typed.
//! `TryFrom` turns one into the typed [`tls::Connect`](super::Connect) or
//! [`tls::Listen`](super::Listen) that builds a rustls config, refusing settings that contradict
//! each other. In-memory material, such as a crypto provider or a certificate resolver, exists
//! only on the typed side.

use std::path::PathBuf;

use super::{ClientAuth, ClientIdentity, Error, Result, Trust, parse_fingerprint};

/// `--connect-tls-*` and `[connect.tls]`: who a dialer trusts and the certificate it presents.
///
/// Plain data that can hold a contradiction, such as a pin beside a root. Convert it with
/// [`tls::Connect::try_from`](super::Connect), which refuses one.
#[serde_with::serde_as]
#[derive(Clone, Default, Debug, PartialEq, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Connect {
	/// Trust the TLS root at this path, encoded as PEM.
	///
	/// This value can be provided multiple times for multiple roots.
	/// In config files, accepts either a single string or a TOML array.
	///
	/// These roots are added on top of the system roots. By default the system
	/// roots are only loaded when no custom root is given, so passing a root
	/// replaces them; set `--connect-tls-system-roots` to trust both (e.g. to reach a
	/// local relay with a private CA and a remote one with a public CA).
	/// Files are hot reloaded for new connections, retaining the last valid roots
	/// if a rotation is temporarily missing or malformed.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[usage(
		name = "connect-tls-root",
		delimiter = ',',
		long = "connect-tls-root",
		env = "MOQ_CONNECT_TLS_ROOT",
		setting = "connect.tls.root"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub root: Vec<PathBuf>,

	/// Also trust the platform's native root certificates.
	///
	/// Defaults to enabled only when no `--connect-tls-root` is given. Set it
	/// explicitly to trust the system roots alongside any custom roots, or set it
	/// to false to trust only the custom roots. Trusting neither (no custom root
	/// and system roots disabled) is rejected, since verification could never pass.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-tls-system-roots",
		long = "connect-tls-system-roots",
		env = "MOQ_CONNECT_TLS_SYSTEM_ROOTS",
		setting = "connect.tls.system_roots",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	pub system_roots: Option<bool>,

	/// Pin the peer to a certificate with one of these SHA-256 fingerprints, encoded as hex.
	///
	/// This is the native equivalent of the browser's WebTransport `serverCertificateHashes`,
	/// and accepts the same values a server reports via its certificate fingerprints. Use it to
	/// trust a self-signed certificate without disabling verification or fetching the hash over
	/// an insecure `http://` request. When set, the normal CA/root chain is bypassed: only the
	/// leaf certificate's fingerprint is checked.
	///
	/// This value can be provided multiple times to accept any of several fingerprints (e.g.
	/// across a certificate rotation). In config files, accepts either a single string or a TOML array.
	#[serde(skip_serializing_if = "Vec::is_empty")]
	#[usage(
		name = "connect-tls-fingerprint",
		delimiter = ',',
		long = "connect-tls-fingerprint",
		env = "MOQ_CONNECT_TLS_FINGERPRINT",
		setting = "connect.tls.fingerprint"
	)]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub fingerprint: Vec<String>,

	/// PEM file containing the client certificate chain for mTLS.
	///
	/// Only certificates are extracted; any private keys in the file are ignored.
	/// Must be paired with `--connect-tls-key`. Both files
	/// are hot reloaded for new connections, retaining the last valid pair while a
	/// rotation is missing, malformed, or mismatched. Dialing `http://`, `ws://`,
	/// `tcp://`, or `unix://` with a client certificate fails, since none can present it.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-tls-cert",
		long = "connect-tls-cert",
		env = "MOQ_CONNECT_TLS_CERT",
		setting = "connect.tls.cert"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	pub cert: Option<PathBuf>,

	/// PEM file containing the private key for mTLS.
	///
	/// Only the private key is extracted; any certificates in the file are ignored.
	/// Must be paired with `--connect-tls-cert`.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-tls-key",
		long = "connect-tls-key",
		env = "MOQ_CONNECT_TLS_KEY",
		setting = "connect.tls.key"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "key"))]
	pub key: Option<PathBuf>,

	/// Danger: Disable TLS certificate verification.
	///
	/// Fine for local development and between relays, but should be used in caution in production.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-tls-insecure",
		long = "connect-tls-insecure",
		env = "MOQ_CONNECT_TLS_INSECURE",
		setting = "connect.tls.insecure",
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	pub insecure: Option<bool>,

	/// Override the TLS SNI and certificate verification hostname for outbound connections.
	///
	/// When unset, the connect URL's host is used (default behavior). Useful when dialing a
	/// raw IP address but needing to present/verify a DNS name the server certificate covers.
	#[serde(skip_serializing_if = "Option::is_none")]
	#[usage(
		name = "connect-tls-host-name",
		long = "connect-tls-host-name",
		env = "MOQ_CONNECT_TLS_HOST_NAME",
		setting = "connect.tls.host_name"
	)]
	pub host_name: Option<String>,
}

impl Connect {
	/// Whether anything is set, so a dialer given its own [`tls::Connect`](super::Connect) can
	/// refuse a second policy instead of silently ignoring it.
	pub fn configured(&self) -> bool {
		*self != Self::default()
	}

	/// Who these settings trust.
	///
	/// - `--connect-tls-insecure` disables verification, and combining it with any trust material
	///   is rejected.
	/// - `--connect-tls-fingerprint` pins the leaf and bypasses the CA chain, so combining it with
	///   `--connect-tls-root` or `--connect-tls-system-roots` is rejected.
	/// - Otherwise, verify against the system roots (default) plus any custom roots. The system
	///   roots are dropped once a custom root is given unless `--connect-tls-system-roots`
	///   re-enables them.
	///
	/// Every combination that would quietly drop one setting is an error. Silently weakening trust
	/// is the worst outcome here: someone moving off `insecure` by adding a fingerprint would
	/// otherwise still accept every certificate, with the UI showing the pin as configured.
	fn trust(&self) -> Result<Trust> {
		let fingerprints = self
			.fingerprint
			.iter()
			.map(|value| parse_fingerprint(value))
			.collect::<Result<Vec<_>>>()?;
		let rooted = !self.root.is_empty() || self.system_roots == Some(true);

		if self.insecure.unwrap_or_default() {
			return match rooted || !fingerprints.is_empty() {
				true => Err(Error::DisableVerifyWithTrust),
				false => Ok(Trust::Insecure),
			};
		}
		if !fingerprints.is_empty() {
			return match rooted {
				true => Err(Error::FingerprintWithRoots),
				false => Ok(Trust::Fingerprints(fingerprints)),
			};
		}
		match (self.root.is_empty(), self.system_roots) {
			(true, Some(false)) => Err(Error::NoRoots),
			(true, _) => Ok(Trust::System),
			(false, system) => Ok(Trust::Roots {
				roots: self.root.clone(),
				system: system.unwrap_or(false),
			}),
		}
	}

	/// The certificate these settings present, which needs both of its files.
	fn identity(&self) -> Result<ClientIdentity> {
		match (&self.cert, &self.key) {
			(Some(cert), Some(key)) => Ok(ClientIdentity::Files {
				cert: cert.clone(),
				key: key.clone(),
			}),
			(None, None) => Ok(ClientIdentity::None),
			_ => Err(Error::IncompleteClientAuth),
		}
	}
}

impl TryFrom<Connect> for super::Connect {
	type Error = Error;

	/// Refuses a combination that would leave one setting unused, and a malformed fingerprint.
	/// Files are read by [`build`](super::Connect::build).
	fn try_from(flags: Connect) -> Result<Self> {
		Ok(Self {
			trust: flags.trust()?,
			identity: flags.identity()?,
			host_name: flags.host_name,
			..Default::default()
		})
	}
}

/// `--listen-tls-*` and `[listen.tls]`: the certificates a listener serves and the client roots
/// it verifies against.
///
/// Plain data: certificates and keys are files on disk, or a self-signed certificate is generated
/// for a list of hostnames. Convert it with [`tls::Listen::try_from`](super::Listen).
///
/// In config files, each list field accepts either a single string or a TOML array.
#[serde_with::serde_as]
#[derive(Clone, Default, Debug, PartialEq, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Listen {
	/// Load the given certificate from disk.
	#[usage(
		long = "listen-tls-cert",
		name = "listen-tls-cert",
		delimiter = ',',
		env = "MOQ_LISTEN_TLS_CERT",
		setting = "listen.tls.cert"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub cert: Vec<PathBuf>,

	/// Load the given key from disk.
	#[usage(
		long = "listen-tls-key",
		name = "listen-tls-key",
		delimiter = ',',
		env = "MOQ_LISTEN_TLS_KEY",
		setting = "listen.tls.key"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "key"))]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub key: Vec<PathBuf>,

	/// Or generate a new certificate and key with the given hostnames.
	/// This won't be valid unless the client uses the fingerprint or disables verification.
	#[usage(
		long = "listen-tls-generate",
		name = "listen-tls-generate",
		delimiter = ',',
		env = "MOQ_LISTEN_TLS_GENERATE",
		setting = "listen.tls.generate"
	)]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub generate: Vec<String>,

	/// PEM file(s) of root CAs for validating optional client certificates (mTLS).
	///
	/// When set, clients *may* present a certificate during the TLS handshake.
	/// Valid presentations are reported as the accepted request's peer identity
	/// and can be used by the application to grant elevated access. Clients that
	/// do not present a certificate are unaffected.
	///
	/// Plain-TLS listeners also use these roots
	/// for optional mTLS. Root files are hot reloaded for new handshakes.
	#[usage(
		long = "listen-tls-root",
		name = "listen-tls-root",
		delimiter = ',',
		env = "MOQ_LISTEN_TLS_ROOT",
		setting = "listen.tls.root"
	)]
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("pem", "crt", "cer"))]
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	#[serde_as(as = "serde_with::OneOrMany<_>")]
	pub root: Vec<PathBuf>,
}

impl Listen {
	/// Whether anything is set, so a listener given a shared [`Serve`](super::Serve) can refuse a
	/// second policy instead of silently ignoring it.
	pub fn configured(&self) -> bool {
		*self != Self::default()
	}
}

impl TryFrom<Listen> for super::Listen {
	type Error = Error;

	/// Files are read by [`load`](super::Listen::load).
	fn try_from(flags: Listen) -> Result<Self> {
		Ok(Self {
			cert: flags.cert,
			key: flags.key,
			generate: flags.generate,
			client_auth: match flags.root.is_empty() {
				true => ClientAuth::None,
				false => ClientAuth::Roots {
					roots: flags.root,
					require: false,
				},
			},
			..Default::default()
		})
	}
}
