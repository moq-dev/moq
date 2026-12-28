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

	/// The released `disable_verify` key, kept so [`deprecated`](Self::deprecated) can name [`insecure`](Self::insecure).
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(super) disable_verify: Option<bool>,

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

	/// Released `--tls-*` spellings, never read as settings. Private and hidden so
	/// they stay off the public surface; not a TOML field (config files use the
	/// canonical names).
	#[usage(flatten)]
	#[serde(skip)]
	pub(super) deprecated: ConnectDeprecated,
}

/// Holds the released spellings this section replaced: the bare `--tls-*` flags and
/// the `--client-tls-*` pair of flag and env var.
///
/// Flattened into [`Connect`] so they keep parsing, which is what lets
/// [`Connect::deprecated`] name their replacement instead of Usage reporting an
/// unexpected argument. Each carries its original env var, since a Usage alias renames
/// the flag but not the variable, and a deployment that configures a relay through
/// the environment would otherwise slip past the check entirely. Not TOML fields:
/// config files use the canonical names.
#[derive(Clone, Default, Debug, PartialEq, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(super) struct ConnectDeprecated {
	#[usage(long = "tls-root", hide = true)]
	root: Vec<PathBuf>,

	#[usage(
		long = "tls-system-roots",
		hide = true,
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	system_roots: Option<bool>,

	#[usage(long = "tls-fingerprint", hide = true)]
	fingerprint: Vec<String>,

	#[usage(
		long = "tls-disable-verify",
		hide = true,
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	insecure: Option<bool>,

	#[usage(
		name = "client-tls-root",
		long = "client-tls-root",
		env = "MOQ_CLIENT_TLS_ROOT",
		hide = true
	)]
	client_root: Vec<PathBuf>,

	#[usage(
		name = "client-tls-system-roots",
		long = "client-tls-system-roots",
		env = "MOQ_CLIENT_TLS_SYSTEM_ROOTS",
		hide = true,
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	client_system_roots: Option<bool>,

	#[usage(
		name = "client-tls-fingerprint",
		long = "client-tls-fingerprint",
		env = "MOQ_CLIENT_TLS_FINGERPRINT",
		hide = true
	)]
	client_fingerprint: Vec<String>,

	#[usage(
		name = "client-tls-cert",
		long = "client-tls-cert",
		env = "MOQ_CLIENT_TLS_CERT",
		hide = true
	)]
	client_cert: Option<PathBuf>,

	#[usage(
		name = "client-tls-key",
		long = "client-tls-key",
		env = "MOQ_CLIENT_TLS_KEY",
		hide = true
	)]
	client_key: Option<PathBuf>,

	#[usage(
		name = "client-tls-disable-verify",
		long = "client-tls-disable-verify",
		alias = "client-tls-insecure",
		env = "MOQ_CLIENT_TLS_DISABLE_VERIFY",
		hide = true,
		value_name = "BOOL",
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	client_insecure: Option<bool>,

	#[usage(
		name = "client-tls-host-name",
		long = "client-tls-host-name",
		env = "MOQ_CLIENT_TLS_HOST_NAME",
		hide = true
	)]
	client_host_name: Option<String>,
}

impl Connect {
	/// Whether anything is set, so a dialer given its own [`tls::Connect`](super::Connect) can
	/// refuse a second policy instead of silently ignoring it.
	pub fn configured(&self) -> bool {
		*self != Self::default()
	}

	/// The released spellings in use, each paired with what replaced it.
	///
	/// Two generations of them: the bare `--tls-*` flags, which split by role, and
	/// the `--client-tls-*` pair that replaced those before `connect` did.
	///
	/// Public because this type is flattened into parsers of its own, not only
	/// through MoQ's `connect::Config`. Such a caller should report this and stop
	/// while it still can; converting to [`tls::Connect`](super::Connect) refuses either way,
	/// since a released `--client-tls-root` silently falling back to the system store is a
	/// downgrade of exactly the setting that was meant to restrict trust.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let old = &self.deprecated;
		let mut found = crate::cli::Deprecated::default();
		if self.disable_verify.is_some() {
			found.toml("disable_verify", "insecure", None);
		}

		for (used, flag, env, new) in [
			(
				!old.root.is_empty(),
				"--tls-root",
				None,
				"--connect-tls-root / MOQ_CONNECT_TLS_ROOT",
			),
			(
				old.system_roots.is_some(),
				"--tls-system-roots",
				None,
				"--connect-tls-system-roots / MOQ_CONNECT_TLS_SYSTEM_ROOTS",
			),
			(
				!old.fingerprint.is_empty(),
				"--tls-fingerprint",
				None,
				"--connect-tls-fingerprint / MOQ_CONNECT_TLS_FINGERPRINT",
			),
			(
				old.insecure.is_some(),
				"--tls-disable-verify",
				None,
				"--connect-tls-insecure / MOQ_CONNECT_TLS_INSECURE",
			),
			(
				!old.client_root.is_empty(),
				"--client-tls-root",
				Some("MOQ_CLIENT_TLS_ROOT"),
				"--connect-tls-root / MOQ_CONNECT_TLS_ROOT",
			),
			(
				old.client_system_roots.is_some(),
				"--client-tls-system-roots",
				Some("MOQ_CLIENT_TLS_SYSTEM_ROOTS"),
				"--connect-tls-system-roots / MOQ_CONNECT_TLS_SYSTEM_ROOTS",
			),
			(
				!old.client_fingerprint.is_empty(),
				"--client-tls-fingerprint",
				Some("MOQ_CLIENT_TLS_FINGERPRINT"),
				"--connect-tls-fingerprint / MOQ_CONNECT_TLS_FINGERPRINT",
			),
			(
				old.client_cert.is_some(),
				"--client-tls-cert",
				Some("MOQ_CLIENT_TLS_CERT"),
				"--connect-tls-cert / MOQ_CONNECT_TLS_CERT",
			),
			(
				old.client_key.is_some(),
				"--client-tls-key",
				Some("MOQ_CLIENT_TLS_KEY"),
				"--connect-tls-key / MOQ_CONNECT_TLS_KEY",
			),
			(
				old.client_insecure.is_some(),
				"--client-tls-disable-verify",
				Some("MOQ_CLIENT_TLS_DISABLE_VERIFY"),
				"--connect-tls-insecure / MOQ_CONNECT_TLS_INSECURE",
			),
			(
				old.client_host_name.is_some(),
				"--client-tls-host-name",
				Some("MOQ_CLIENT_TLS_HOST_NAME"),
				"--connect-tls-host-name / MOQ_CONNECT_TLS_HOST_NAME",
			),
		] {
			if used {
				found.flag(flag, env, new);
			}
		}
		found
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

	/// Refuses a released spelling, a combination that would leave one setting unused, and a
	/// malformed fingerprint. Files are read by [`build`](super::Connect::build).
	fn try_from(flags: Connect) -> Result<Self> {
		refuse(flags.deprecated())?;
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

	/// The released `--server-tls-*` spellings and env vars, never read as settings.
	#[usage(flatten)]
	#[serde(skip)]
	pub(super) deprecated: ListenDeprecated,
}

/// The released served-identity spellings, kept parsing but hidden.
///
/// The flags themselves mostly survived this rename (`--tls-cert` is still
/// `--tls-cert`); what they carry here is their original env var, which a Usage
/// alias cannot. A relay configured through the environment would otherwise come
/// up with no certificate at all.
#[derive(Clone, Default, Debug, PartialEq, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(super) struct ListenDeprecated {
	#[usage(
		name = "server-tls-cert",
		long = "tls-cert",
		alias = "server-tls-cert",
		env = "MOQ_SERVER_TLS_CERT",
		hide = true
	)]
	cert: Vec<PathBuf>,

	#[usage(
		name = "server-tls-key",
		long = "tls-key",
		alias = "server-tls-key",
		env = "MOQ_SERVER_TLS_KEY",
		hide = true
	)]
	key: Vec<PathBuf>,

	#[usage(
		name = "server-tls-generate",
		long = "tls-generate",
		alias = "server-tls-generate",
		delimiter = ',',
		env = "MOQ_SERVER_TLS_GENERATE",
		hide = true
	)]
	generate: Vec<String>,

	#[usage(
		name = "server-tls-root",
		long = "server-tls-root",
		delimiter = ',',
		env = "MOQ_SERVER_TLS_ROOT",
		hide = true
	)]
	root: Vec<PathBuf>,
}

impl Listen {
	/// Whether anything is set, so a listener given a shared [`Serve`](super::Serve) can refuse a
	/// second policy instead of silently ignoring it.
	pub fn configured(&self) -> bool {
		*self != Self::default()
	}

	/// The released spellings in use, each paired with what replaced it.
	///
	/// Public for the same reason as [`Connect::deprecated`]: this type is flattened
	/// into custom listener parsers, not only through MoQ's `listen::Config`. Converting to
	/// [`tls::Listen`](super::Listen) refuses anyway, since a dropped `--server-tls-root` would
	/// take the mTLS client CAs with it and leave the listener accepting unauthenticated peers.
	pub fn deprecated(&self) -> crate::cli::Deprecated {
		let old = &self.deprecated;
		let mut found = crate::cli::Deprecated::default();

		for (used, flag, env, new) in [
			(
				!old.cert.is_empty(),
				"--tls-cert",
				Some("MOQ_SERVER_TLS_CERT"),
				"--listen-tls-cert / MOQ_LISTEN_TLS_CERT",
			),
			(
				!old.key.is_empty(),
				"--tls-key",
				Some("MOQ_SERVER_TLS_KEY"),
				"--listen-tls-key / MOQ_LISTEN_TLS_KEY",
			),
			(
				!old.generate.is_empty(),
				"--tls-generate",
				Some("MOQ_SERVER_TLS_GENERATE"),
				"--listen-tls-generate / MOQ_LISTEN_TLS_GENERATE",
			),
			(
				!old.root.is_empty(),
				"--server-tls-root",
				Some("MOQ_SERVER_TLS_ROOT"),
				"--listen-tls-root / MOQ_LISTEN_TLS_ROOT",
			),
		] {
			if used {
				found.flag(flag, env, new);
			}
		}
		found
	}
}

impl TryFrom<Listen> for super::Listen {
	type Error = Error;

	/// Refuses a released spelling. Files are read by [`load`](super::Listen::load).
	fn try_from(flags: Listen) -> Result<Self> {
		refuse(flags.deprecated())?;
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

/// Refuse a section parsed from released spellings, naming what replaced each.
fn refuse(deprecated: crate::cli::Deprecated) -> Result<()> {
	match deprecated.is_empty() {
		true => Ok(()),
		false => Err(Error::Deprecated(deprecated)),
	}
}
