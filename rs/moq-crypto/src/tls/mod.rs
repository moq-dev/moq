//! TLS trust, certificates, and keys, split by role.
//!
//! [`Connect`] (`--connect-tls-*`) picks who to trust: system roots, custom roots,
//! a pinned SHA-256 fingerprint, or nothing at all. [`Listen`] (`--listen-tls-*`)
//! supplies the certificate chain to serve, loaded from disk or self-signed on
//! startup, and chooses whether to request client certificates.
//!
//! With the `watch` feature, certificates, keys, and custom root CAs loaded from disk are
//! hot reloaded for new handshakes, and `Watcher` watches other files the same way;
//! without it they are read once. Use [`ReloadTrigger`] with either build to reload on
//! demand instead. [`Certificates`] reads the current served set back out.
//!
//! Needs no QUIC stack or async runtime, so an HTTPS-only client can build the same
//! [`Connect`] config the MoQ transports use.

#[cfg(test)]
mod test;
mod watch;

use crate::provider as crypto;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::{fs, io};
use watch::Source;
pub use watch::{ReloadTrigger, Watcher};

use rustls::pki_types::PrivatePkcs8KeyDer;

/// Errors loading or generating TLS certificates and keys.
///
/// Shared by the client TLS config and QUIC server.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
	/// The crypto provider has no TLS 1.3 SHA-256 suite, so it can't compute SHA-256 fingerprints.
	#[error("the crypto provider has no TLS 1.3 SHA-256 cipher suite")]
	NoSha256,
	/// Certificate reload monitoring could not be started.
	#[error("failed to watch TLS material: {0}")]
	Watch(String),
	/// A shared TLS policy was combined with another configured identity.
	#[error("a shared TLS policy cannot be combined with listen.tls settings")]
	ConflictingServe,
	/// A certificate file couldn't be opened, usually a bad path or permissions.
	#[error("failed to open certificate file")]
	Open(#[source] std::io::Error),

	/// A certificate or key file was opened but couldn't be read to the end.
	#[error("failed to read file")]
	ReadFile(#[source] std::io::Error),

	/// A file's contents aren't valid PEM certificates.
	#[error("failed to read certificates")]
	Read(#[source] rustls::pki_types::pem::Error),

	/// A file's contents aren't a valid PEM private key.
	#[error("failed to parse private key")]
	Key(#[source] rustls::pki_types::pem::Error),

	/// A private key file parsed as PEM but its key couldn't be loaded, e.g. malformed or unsupported.
	#[error("failed to load private key {}", key.display())]
	LoadKey {
		/// Path of the private key file.
		key: PathBuf,
		/// Why the crypto provider refused it. Boxed for the same reason as in [`Error::KeyMismatch`].
		#[source]
		source: Box<rustls::Error>,
	},

	/// A PEM file parsed cleanly but held no certificates.
	#[error("no certificates found")]
	Empty,

	/// A root PEM file parsed cleanly but held no certificates, so it would trust nothing.
	#[error("no roots found in {}", .0.display())]
	EmptyRoots(PathBuf),

	/// A listener requires client certificates but names no root to verify them.
	#[error("a required client certificate needs a root to verify it against")]
	RequireRoots,

	/// Nothing is configured that could ever verify a server certificate.
	#[error(
		"no trusted roots: provide --connect-tls-root, enable --connect-tls-system-roots, or use --connect-tls-fingerprint / --connect-tls-insecure"
	)]
	NoRoots,

	/// A configured fingerprint isn't valid hex.
	#[error("invalid TLS fingerprint (expected hex-encoded SHA-256): {0}")]
	Fingerprint(String),

	/// A configured fingerprint is valid hex but the wrong size for a SHA-256 digest.
	#[error("invalid TLS fingerprint length: expected 32 bytes (SHA-256), got {0}")]
	FingerprintLength(usize),

	/// Fingerprint pinning was combined with CA roots. Pinning bypasses the chain, so one of
	/// the two would be silently ignored.
	#[error(
		"--connect-tls-fingerprint cannot be combined with --connect-tls-root or --connect-tls-system-roots: fingerprint pinning bypasses CA verification"
	)]
	FingerprintWithRoots,

	/// An in-memory client identity was combined with a certificate from disk.
	#[error(
		"a client Identity cannot be combined with --connect-tls-cert or --connect-tls-key: only one client certificate can be presented"
	)]
	ConflictingClientAuth,

	/// Trust material was configured alongside the flag that ignores all of it.
	#[error(
		"--connect-tls-insecure cannot be combined with --connect-tls-fingerprint, --connect-tls-root or --connect-tls-system-roots: it accepts every certificate, so the trust material would be ignored"
	)]
	DisableVerifyWithTrust,

	/// A TLS server name, from the URL host or the host name override, is not a valid DNS name or IP address.
	#[error("invalid TLS host name: {0}")]
	InvalidHostName(String),

	/// A root certificate parsed as PEM but rustls rejected it as a trust anchor.
	#[error("failed to add root certificate")]
	AddRoot(#[source] rustls::Error),

	/// The JNI call in [`init_android`] failed, so the platform verifier is unavailable.
	#[cfg(target_os = "android")]
	#[error("failed to initialize the Android platform verifier")]
	AndroidInit(#[source] jni::errors::Error),

	/// Only one half of the mTLS client identity was given; it needs both a cert and a key.
	#[error("both --connect-tls-cert and --connect-tls-key must be provided")]
	IncompleteClientAuth,

	/// The server was given a different number of certificates than keys. They pair by index.
	#[error("certificate and key counts differ")]
	CertKeyCountMismatch,

	/// The server has no certificate to serve: no cert/key pair, no hostnames to
	/// generate one for, no in-memory identity, and no resolver.
	#[error("must provide at least one certificate/key pair or generate entry")]
	NoCertSource,

	/// [`Serve::resolver`] was given a policy with another certificate source.
	#[deprecated(note = "set `Listen::resolver` instead, which layers over the other certificate sources")]
	#[error("a certificate resolver cannot be combined with cert, key, generate, or identity")]
	ConflictingResolver,

	/// A certificate file and key file were paired but the key isn't the certificate's.
	#[error("private key {} doesn't match certificate {}", key.display(), cert.display())]
	KeyMismatch {
		/// Path of the private key file.
		key: PathBuf,
		/// Path of the certificate file it was paired with.
		cert: PathBuf,
		/// Why rustls says the two don't match. Boxed since the paths are
		/// larger on Windows, where unboxed it trips clippy's `result_large_err`.
		#[source]
		source: Box<rustls::Error>,
	},

	/// The session secret log could not be opened as a private regular file.
	#[error("failed to open private TLS key log")]
	KeyLog(#[source] std::io::Error),

	/// A rustls error with no more specific context, e.g. building a config.
	#[error(transparent)]
	Rustls(#[from] rustls::Error),

	/// The mTLS client-certificate verifier couldn't be built from the configured roots.
	#[error("failed to build client certificate verifier")]
	ClientVerifier(#[source] rustls::server::VerifierBuilderError),

	/// The server-certificate verifier couldn't be built from the configured roots.
	#[error("failed to build server certificate verifier")]
	ServerVerifier(#[source] rustls::client::VerifierBuilderError),

	/// Generating a self-signed certificate failed.
	#[error("failed to generate a self-signed certificate: {0}")]
	Rcgen(String),

	/// A certificate chain could not be traced: no path up from its leaf ended at a root
	/// the listener trusts, or it held more candidates than tracing allows.
	#[error("the certificate chain could not be traced: {0}")]
	Lineage(String),

	/// The section was parsed from released spellings that no longer work. The
	/// payload is the migration to print.
	#[error("{0}")]
	Deprecated(crate::cli::Deprecated),

	/// An issuer-independent client certificate policy was combined with CA verification.
	#[error("any_client_cert cannot be combined with root or require")]
	ConflictingClientRoots,
}

impl From<rcgen::Error> for Error {
	fn from(err: rcgen::Error) -> Self {
		Self::Rcgen(message(err))
	}
}

/// An error and its sources on one line, so a dependency's error never reaches the public API.
fn message(err: impl std::error::Error) -> String {
	use std::fmt::Write;

	let mut out = err.to_string();
	let mut source = err.source();
	while let Some(err) = source {
		let _ = write!(out, ": {err}");
		source = err.source();
	}
	out
}

/// The provider's SHA-256 primitives, which certificate fingerprints use.
fn sha(provider: &rustls::crypto::CryptoProvider) -> Result<crypto::Sha256> {
	crypto::Sha256::new(provider).ok_or(Error::NoSha256)
}

/// Convenience alias for results produced by this module.
pub type Result<T> = std::result::Result<T, Error>;

/// Parse a hex-encoded SHA-256 certificate fingerprint.
pub fn parse_fingerprint(value: &str) -> Result<[u8; 32]> {
	let bytes = hex::decode(value.trim()).map_err(|err| Error::Fingerprint(message(err)))?;
	bytes.try_into().map_err(|v: Vec<u8>| Error::FingerprintLength(v.len()))
}

/// Read a PEM file into its list of certificates.
pub(crate) fn read_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
	let file = fs::File::open(path).map_err(Error::Open)?;
	let mut reader = io::BufReader::new(file);
	CertificateDer::pem_reader_iter(&mut reader)
		.collect::<std::result::Result<_, _>>()
		.map_err(Error::Read)
}

/// Load every configured custom root, rejecting a path that contains no certificates.
fn read_roots(paths: &[PathBuf]) -> Result<Vec<CertificateDer<'static>>> {
	let mut roots = Vec::new();
	for path in paths {
		let certs = read_certs(path)?;
		if certs.is_empty() {
			return Err(Error::EmptyRoots(path.clone()));
		}
		roots.extend(certs);
	}
	Ok(roots)
}

/// Load a certificate chain and its private key, refusing a key that doesn't sign the leaf.
fn load_key_pair(
	provider: &crypto::Provider,
	chain_path: &Path,
	key_path: &Path,
) -> Result<Arc<rustls::sign::CertifiedKey>> {
	let chain = read_certs(chain_path)?;
	if chain.is_empty() {
		return Err(Error::Empty);
	}

	let key = PrivateKeyDer::from_pem_file(key_path).map_err(Error::Key)?;
	let signer = provider
		.key_provider
		.load_private_key(key)
		.map_err(|source| Error::LoadKey {
			key: key_path.to_path_buf(),
			source: Box::new(source),
		})?;
	let certified = rustls::sign::CertifiedKey::new(chain, signer);
	certified.keys_match().map_err(|source| Error::KeyMismatch {
		key: key_path.to_path_buf(),
		cert: chain_path.to_path_buf(),
		source: Box::new(source),
	})?;

	Ok(Arc::new(certified))
}

// ── Certified ───────────────────────────────────────────────────────

/// A certificate chain and its rustls signing key.
pub(crate) struct Certified {
	/// The chain and its rustls signer, in leaf-first order.
	pub rustls: Arc<rustls::sign::CertifiedKey>,
	/// The leaf's details, fingerprinted on the provider that loaded the key.
	pub details: Certificate,
}

impl Certified {
	/// Wrap a loaded signer, fingerprinting its leaf on `provider`.
	fn signed(provider: &crypto::Provider, rustls: Arc<rustls::sign::CertifiedKey>) -> Self {
		let details = Certificate::new(&rustls.cert[0], sha(provider).ok().as_ref());
		Self { rustls, details }
	}

	/// The leaf certificate, which is what a fingerprint identifies.
	pub fn leaf(&self) -> &CertificateDer<'static> {
		// Generated certificates have one leaf and load_key_pair rejects empty files.
		&self.rustls.cert[0]
	}
}

impl fmt::Debug for Certified {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Certified")
			.field("chain", &self.rustls.cert.len())
			.finish_non_exhaustive()
	}
}

// ── Identity ────────────────────────────────────────────────────────

/// A self-signed certificate and key, held in memory and used as both a served
/// certificate and an mTLS client identity.
///
/// A peer mesh has no certificate authority: each side generates one of these,
/// publishes its [`fingerprint`](Self::fingerprint) where the others can find
/// it, and pins the fingerprints it expects. Because one key covers both roles,
/// a peer is the same principal whether it dialed or accepted, which is what
/// lets a listener name the peer that just connected to it.
///
/// Set it on [`Listen::identity`] to serve it and [`Connect::identity`] to
/// present it. Generated in memory and never written to disk, so it lasts as
/// long as the process and a restart is a new principal.
#[derive(Clone)]
pub struct Identity {
	pair: Arc<Generated>,
	fingerprint: String,
}

impl Identity {
	/// Generate a fresh identity, valid for `hostnames`.
	///
	/// The process default computes the pin. Each listener or dialer loads
	/// the signing key with its own provider.
	///
	/// Pass the names a dialer will use in its SNI. A peer dialed by socket
	/// address has no name to check, and pinning skips the check anyway, so one
	/// placeholder name is enough there.
	pub fn generate(hostnames: impl IntoIterator<Item = impl Into<String>>) -> Result<Self> {
		let hostnames: Vec<String> = hostnames.into_iter().map(Into::into).collect();
		let pair = Arc::new(generate(&hostnames)?);
		// An identity exists to be pinned, so it needs a fingerprint.
		let fingerprint = hex::encode(sha(&crypto::provider())?.hash(pair.cert.as_ref()));
		Ok(Self { pair, fingerprint })
	}

	/// The certificate's SHA-256 fingerprint, hex encoded.
	///
	/// This is what peers pin in [`Connect::fingerprint`] to reach this process.
	/// The same value [`Certificates::fingerprints`] reports for the served certificate.
	pub fn fingerprint(&self) -> &str {
		&self.fingerprint
	}
}

impl fmt::Debug for Identity {
	fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
		formatter
			.debug_struct("Identity")
			.field("fingerprint", &self.fingerprint)
			.finish_non_exhaustive()
	}
}

/// Presents one fixed client certificate whenever a server asks for one.
#[derive(Debug)]
struct IdentityResolver(Arc<rustls::sign::CertifiedKey>);

impl rustls::client::ResolvesClientCert for IdentityResolver {
	fn resolve(
		&self,
		_root_hint_subjects: &[&[u8]],
		_sigschemes: &[rustls::SignatureScheme],
	) -> Option<Arc<rustls::sign::CertifiedKey>> {
		// A self-signed identity chains to nothing, so the server's hints never
		// match it. Offer it regardless and let the server's verifier decide.
		Some(self.0.clone())
	}

	fn has_certs(&self) -> bool {
		true
	}
}

/// Presents the latest valid client certificate and key loaded from disk.
///
/// A rewrite that is briefly missing, malformed, or mismatched (the certificate
/// replaced before its key) keeps the previous pair until the files agree again.
#[derive(Debug)]
struct ReloadingClientCert {
	inner: Reloading<rustls::sign::CertifiedKey>,
}

impl ReloadingClientCert {
	fn new(
		source: Source<'_>,
		provider: crypto::Provider,
		cert: PathBuf,
		key: PathBuf,
		initial: Arc<rustls::sign::CertifiedKey>,
	) -> Result<Self> {
		let paths = [cert.clone(), key.clone()];
		let build = move || load_key_pair(&provider, &cert, &key);
		Ok(Self {
			inner: Reloading::new(source, &paths, initial, "client certificate", build)?,
		})
	}
}

impl rustls::client::ResolvesClientCert for ReloadingClientCert {
	fn resolve(
		&self,
		_root_hint_subjects: &[&[u8]],
		_sigschemes: &[rustls::SignatureScheme],
	) -> Option<Arc<rustls::sign::CertifiedKey>> {
		Some(self.inner.current())
	}

	fn has_certs(&self) -> bool {
		true
	}
}

// ── Client ──────────────────────────────────────────────────────────

/// The dial side's TLS: who to trust, and the optional mTLS identity to present.
#[serde_with::serde_as]
#[derive(Clone, Default, Debug, usage_rs::Args, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Connect {
	/// Override the process-default rustls provider for this dialer.
	#[usage(skip)]
	#[serde(skip)]
	pub provider: Option<crypto::Provider>,

	/// Group file reloads with other TLS configurations.
	///
	/// This programmatic-only field disables OS file watches, even with the `watch` feature,
	/// and reloads file-backed material only when [`ReloadTrigger::reload`] is called.
	/// Clones share the same reload group. It is not settable from CLI or config files.
	#[usage(skip)]
	#[serde(skip)]
	pub reload: Option<ReloadTrigger>,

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

	/// Present this in-memory [`Identity`] as the mTLS client certificate.
	///
	/// The programmatic alternative to the `cert`/`key` pair, for a peer that
	/// generates its identity at startup rather than loading one from disk.
	/// Setting both is an error. Not settable from the CLI or a config file,
	/// since it never exists on disk.
	#[usage(skip)]
	#[serde(skip)]
	pub identity: Option<Identity>,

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
		default_missing = "true",
		num_args = 0..=1,
		require_equals = true,
	)]
	pub insecure: Option<bool>,

	/// The released `disable_verify` key, kept so [`deprecated`](Self::deprecated) can name [`insecure`](Self::insecure).
	#[serde(default, skip_serializing)]
	#[usage(skip)]
	pub(crate) disable_verify: Option<bool>,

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
	deprecated: ConnectDeprecated,

	/// The custom roots every [`build`](Self::build) of this config (or a clone) trusted, for [`peer`](Self::peer).
	#[usage(skip)]
	#[serde(skip)]
	trusted: TrustedRoots,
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
#[derive(Clone, Default, Debug, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
struct ConnectDeprecated {
	#[usage(long = "tls-root", hide = true)]
	root: Vec<PathBuf>,

	#[usage(
		long = "tls-system-roots",
		hide = true,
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

/// Refuse a TLS server name no handshake can use, so a dial fails before it connects rather than on every retry.
fn server_name(name: &str) -> Result<()> {
	match rustls::pki_types::ServerName::try_from(name) {
		Ok(_) => Ok(()),
		Err(_) => Err(Error::InvalidHostName(name.to_string())),
	}
}

/// The last valid contents of a set of custom root files.
///
/// Quiche consumes concrete DER roots per connection, while rustls consumes a
/// verifier. Keeping the parsed roots here gives both paths identical
/// last-known-good behavior when a file is briefly absent or incomplete during
/// rotation.
#[derive(Clone)]
pub(crate) struct CustomRoots {
	paths: Vec<PathBuf>,
	current: Arc<RwLock<Vec<CertificateDer<'static>>>>,
}

impl CustomRoots {
	fn new(paths: Vec<PathBuf>) -> Result<Self> {
		let current = read_roots(&paths)?;
		Ok(Self {
			paths,
			current: Arc::new(RwLock::new(current)),
		})
	}

	fn load(&self) -> Result<Vec<CertificateDer<'static>>> {
		read_roots(&self.paths)
	}

	/// Only a build that reloads has a second set of roots to install.
	fn replace(&self, roots: Vec<CertificateDer<'static>>) {
		*self.current.write().unwrap_or_else(std::sync::PoisonError::into_inner) = roots;
	}

	pub(crate) fn current(&self) -> Vec<CertificateDer<'static>> {
		self.current
			.read()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}
}

struct ReloadState<T: ?Sized + Send + Sync + 'static> {
	current: RwLock<Arc<T>>,
	build: Box<dyn Fn() -> Result<Arc<T>> + Send + Sync>,
	/// What the files hold, for the reload logs.
	material: &'static str,
	/// Held across each read and install, so a slower read of older files never
	/// replaces a newer one.
	serial: std::sync::Mutex<()>,
}

impl<T: ?Sized + Send + Sync + 'static> ReloadState<T> {
	fn reload(&self) {
		let _serial = self.serial.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		match (self.build)() {
			Ok(next) => {
				*self.current.write().unwrap_or_else(std::sync::PoisonError::into_inner) = next;
				tracing::info!(material = self.material, "reloaded TLS files");
			}
			Err(err) => {
				tracing::warn!(%err, material = self.material, "failed to reload TLS files; retaining the previous ones");
			}
		}
	}

	/// Reread the files once the watch is registered, catching a rotation that
	/// landed between the caller's first load and the watch, which no event reports.
	/// Quiet on success, since it almost always rereads what was just loaded.
	fn resync(&self) {
		let _serial = self.serial.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		match (self.build)() {
			Ok(next) => *self.current.write().unwrap_or_else(std::sync::PoisonError::into_inner) = next,
			Err(err) => {
				tracing::warn!(%err, material = self.material, "failed to reread TLS files; retaining the previous ones")
			}
		}
	}

	fn current(&self) -> Arc<T> {
		self.current
			.read()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.clone()
	}
}

/// A verifier or client certificate replaced after its files change.
struct Reloading<T: ?Sized + Send + Sync + 'static> {
	state: Arc<ReloadState<T>>,
	_watcher: Option<Watcher>,
}

impl<T: ?Sized + Send + Sync + 'static> Reloading<T> {
	fn new(
		source: Source<'_>,
		paths: &[PathBuf],
		initial: Arc<T>,
		material: &'static str,
		build: impl Fn() -> Result<Arc<T>> + Send + Sync + 'static,
	) -> Result<Self> {
		let state = Arc::new(ReloadState {
			current: RwLock::new(initial),
			build: Box::new(build),
			material,
			serial: std::sync::Mutex::new(()),
		});

		let reload = state.clone();
		let watcher = source.watch(paths, move || reload.reload())?;
		if source.resync() {
			state.resync();
		}

		Ok(Self {
			state,
			_watcher: watcher,
		})
	}

	fn current(&self) -> Arc<T> {
		self.state.current()
	}
}

impl<T: ?Sized + Send + Sync + 'static> std::fmt::Debug for Reloading<T> {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_struct("Reloading")
			.field("material", &self.state.material)
			.finish()
	}
}

/// The resolved server-certificate verification policy.
///
/// Computed once by [`Connect::verification`] and used by [`Connect::build`].
#[derive(Clone)]
pub(crate) enum Verification {
	/// No verification at all. Insecure; only via `--connect-tls-insecure`.
	Disabled,

	/// Pin the leaf certificate by SHA-256. The CA chain is not consulted, so
	/// this is mutually exclusive with any roots.
	Fingerprints(Vec<[u8; 32]>),

	/// Standard CA verification. When `system` is set the platform/default trust
	/// store is trusted too; the QUIC backend uses the OS platform verifier.
	/// `custom` are extra PEM roots trusted in addition.
	Roots { custom: CustomRoots, system: bool },
}

impl Connect {
	/// The released spellings in use, each paired with what replaced it.
	///
	/// Two generations of them: the bare `--tls-*` flags, which split by role, and
	/// the `--client-tls-*` pair that replaced those before `connect` did.
	///
	/// Public because this type is flattened into parsers of its own, not only
	/// through MoQ's `connect::Config`. Such a caller should report this and stop
	/// while it still can; [`build`](Self::build) refuses either way, since a
	/// released `--client-tls-root` silently falling back to the system store is a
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

	/// Resolve the verification policy from the configured flags.
	///
	/// Precedence and rules (shared by all backends):
	/// - `--connect-tls-insecure` disables verification, and combining it with any
	///   trust material is rejected rather than silently ignoring that material.
	/// - `--connect-tls-fingerprint` pins the leaf and bypasses the CA chain; combining
	///   it with `--connect-tls-root` or `--connect-tls-system-roots` is rejected rather than
	///   silently ignoring one of them.
	/// - Otherwise, verify against the system roots (default) plus any custom
	///   roots. The system roots are dropped once a custom root is given unless
	///   `--connect-tls-system-roots` re-enables them.
	///
	/// Every combination that would quietly drop one setting is an error. Silently
	/// weakening trust is the worst outcome here: someone moving off
	/// `insecure` by adding a fingerprint would otherwise still accept every
	/// certificate, with the UI showing the pin as configured.
	pub(crate) fn verification(&self) -> Result<Verification> {
		// Every path that resolves a trust policy comes through here, which is what
		// makes this the one place a released spelling has to be caught: the fields
		// below are the canonical ones, so an unrefused `--client-tls-root` would
		// read as "no custom roots" and quietly widen trust to the system store.
		self.refuse_deprecated()?;

		let fingerprints = self.fingerprints()?;
		let roots = self.root.clone();
		let system_roots = self.system_roots;

		if self.insecure.unwrap_or_default() {
			if !fingerprints.is_empty() || !roots.is_empty() || system_roots == Some(true) {
				return Err(Error::DisableVerifyWithTrust);
			}
			return Ok(Verification::Disabled);
		}

		if !fingerprints.is_empty() {
			if !roots.is_empty() || system_roots == Some(true) {
				return Err(Error::FingerprintWithRoots);
			}
			return Ok(Verification::Fingerprints(fingerprints));
		}

		// Default to system roots only when no custom root is given, so passing a
		// root replaces them unless the system roots are explicitly re-enabled.
		let system = system_roots.unwrap_or(roots.is_empty());

		let custom = CustomRoots::new(roots)?;

		// WebPKI needs at least one trusted root to ever succeed, so fail fast
		// instead of producing confusing handshake errors later. With system
		// trust enabled the verifier supplies its own roots, so custom roots are
		// optional.
		if !system && custom.current().is_empty() {
			return Err(Error::NoRoots);
		}

		Ok(Verification::Roots { custom, system })
	}

	/// Parse the configured fingerprints into fixed-size SHA-256 digests.
	fn fingerprints(&self) -> Result<Vec<[u8; 32]>> {
		self.fingerprint.iter().map(|fp| parse_fingerprint(fp)).collect()
	}

	/// Refuse a section parsed from released spellings, naming what replaced each.
	fn refuse_deprecated(&self) -> Result<()> {
		let deprecated = self.deprecated();
		match deprecated.is_empty() {
			true => Ok(()),
			false => Err(Error::Deprecated(deprecated)),
		}
	}

	/// Build a [`rustls::ClientConfig`] from this configuration.
	///
	/// Resolves the verification policy, optionally attaches a client identity
	/// for mTLS, and installs the matching verifier. Refuses a section parsed from
	/// released `--tls-*` / `--client-tls-*` spellings rather than building one that
	/// silently ignored them.
	///
	/// [`host_name`](Self::host_name) is only validated here: a standalone caller must pass
	/// it to its own connector as the server name, as MoQ's transports do.
	pub fn build(&self) -> Result<rustls::ClientConfig> {
		self.build_with(self.reload.as_ref().map_or(Source::Default, Source::Manual))
	}

	fn build_with(&self, source: Source<'_>) -> Result<rustls::ClientConfig> {
		let provider = self.provider.clone().unwrap_or_else(crypto::provider);
		let verification = self.verification()?;
		if let Some(name) = &self.host_name {
			server_name(name)?;
		}
		let reloadable = source.enabled()
			&& (self.cert.is_some()
				|| matches!(&verification, Verification::Roots { custom, .. } if !custom.paths.is_empty()));

		// Allow TLS 1.2 in addition to 1.3 for WebSocket compatibility.
		// QUIC always negotiates TLS 1.3 regardless of this setting.
		let builder = rustls::ClientConfig::builder_with_provider(provider.clone())
			.with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])?;

		let verifier: Arc<dyn rustls::client::danger::ServerCertVerifier> = match verification {
			Verification::Disabled => {
				tracing::warn!(
					"TLS server certificate verification is disabled; A man-in-the-middle attack is possible."
				);
				Arc::new(NoCertificateVerification(provider))
			}
			Verification::Fingerprints(fingerprints) => Arc::new(FingerprintVerifier::new(provider, fingerprints)?),
			Verification::Roots { custom, system } => {
				Self::root_server_verifier(custom, system, provider, self.trusted.clone(), source)?
			}
		};

		let builder = builder.dangerous().with_custom_certificate_verifier(verifier);
		let mut tls = self.with_client_auth(builder, source)?;

		// A resumed session skips both certificate exchanges. Disable resumption when
		// roots or the client certificate can change underneath this config, so
		// removing a CA or reissuing the certificate takes effect on every
		// subsequent handshake.
		if reloadable {
			tls.resumption = rustls::client::Resumption::disabled();
		}

		Ok(tls)
	}

	/// Build a reloadable verifier for custom roots and system/default trust.
	///
	/// Uses the OS-native platform verifier (Keychain/SecTrust, Windows
	/// CryptoAPI, or the native store on Linux) everywhere it works, optionally
	/// extended with `custom` PEM roots. Android's platform verifier needs JNI
	/// setup (see [`init_android`]); until that has run we trust the bundled
	/// Mozilla roots so verification still works out of the box.
	fn root_server_verifier(
		custom: CustomRoots,
		system: bool,
		provider: crypto::Provider,
		trusted: TrustedRoots,
		source: Source<'_>,
	) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>> {
		let initial = Self::build_root_server_verifier(&custom.current(), system, &provider)?;
		trusted.extend(custom.current());

		if !custom.paths.is_empty() {
			let paths = custom.paths.clone();
			let reload = custom.clone();
			let reload_provider = provider.clone();
			let verifier = ReloadingServerVerifier::new(source, &paths, initial, move || {
				let roots = reload.load()?;
				let verifier = Self::build_root_server_verifier(&roots, system, &reload_provider)?;
				trusted.extend(roots.clone());
				reload.replace(roots);
				Ok(verifier)
			})?;
			return Ok(Arc::new(verifier));
		}

		Ok(initial)
	}

	fn build_root_server_verifier(
		custom: &[CertificateDer<'static>],
		system: bool,
		provider: &crypto::Provider,
	) -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>> {
		if !system {
			let roots = root_store(custom)?;
			let verifier =
				rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
					.build()
					.map_err(Error::ServerVerifier)?;
			return Ok(verifier);
		}

		// Android's platform verifier needs JNI init (see `init_android`) and,
		// unlike the other platforms, can't be extended with custom roots. So use
		// it only once initialized and with no custom roots; otherwise trust the
		// bundled Mozilla roots (plus any custom roots) so verification still works.
		#[cfg(target_os = "android")]
		{
			if ANDROID_INITIALIZED.load(std::sync::atomic::Ordering::Acquire) && custom.is_empty() {
				let verifier = rustls_platform_verifier::Verifier::new(provider.clone())?;
				return Ok(Arc::new(verifier));
			}

			let mut roots = rustls::RootCertStore::empty();
			roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
			for cert in custom {
				roots.add(cert.clone()).map_err(Error::AddRoot)?;
			}
			let verifier =
				rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
					.build()
					.map_err(Error::ServerVerifier)?;
			Ok(verifier)
		}

		#[cfg(not(target_os = "android"))]
		{
			let verifier = if custom.is_empty() {
				rustls_platform_verifier::Verifier::new(provider.clone())?
			} else {
				rustls_platform_verifier::Verifier::new_with_extra_roots(custom.iter().cloned(), provider.clone())?
			};
			Ok(Arc::new(verifier))
		}
	}

	/// The identity of a server whose certificate chain, leaf first, a handshake with a
	/// verifier this config [`build`](Self::build)s accepted, or `None` when that verifier
	/// is [`insecure`](Self::insecure) and so authenticated nothing.
	///
	/// It carries every custom [`root`](Self::root) a build of this config has trusted, so
	/// [`PeerIdentity::lineage`] ends at the one the chain verified against even when the
	/// server did not send it. A chain the system store verified reaches only the roots
	/// the server sent. The chain is traced here, once, so call this as the handshake
	/// completes, and only with a chain that handshake accepted.
	///
	/// [`PeerIdentity::expiry`] is the leaf's own `notAfter`, so it can outlast an
	/// intermediate the handshake relied on.
	pub fn peer(&self, chain: Vec<CertificateDer<'static>>) -> Option<PeerIdentity> {
		if self.insecure.unwrap_or_default() {
			return None;
		}
		let provider = self.provider.clone().unwrap_or_else(crypto::provider);
		// The system store may have verified it, so it need not end at a custom root.
		Some(PeerIdentity::new(provider, chain, &self.trusted.current(), false))
	}

	/// Attach the optional mTLS client identity, finishing the rustls builder.
	fn with_client_auth(
		&self,
		builder: rustls::ConfigBuilder<rustls::ClientConfig, rustls::client::WantsClientCert>,
		source: Source<'_>,
	) -> Result<rustls::ClientConfig> {
		if let Some(identity) = &self.identity {
			if self.cert.is_some() || self.key.is_some() {
				return Err(Error::ConflictingClientAuth);
			}
			let resolver = Arc::new(IdentityResolver(identity.pair.sign(builder.crypto_provider())?));
			return Ok(builder.with_client_cert_resolver(resolver));
		}

		let (cert, key) = match (&self.cert, &self.key) {
			(Some(cert), Some(key)) => (cert.clone(), key.clone()),
			(None, None) => return Ok(builder.with_no_client_auth()),
			_ => return Err(Error::IncompleteClientAuth),
		};

		let provider = builder.crypto_provider().clone();
		let initial = load_key_pair(&provider, &cert, &key)?;

		let resolver = Arc::new(ReloadingClientCert::new(source, provider, cert, key, initial)?);

		Ok(builder.with_client_cert_resolver(resolver))
	}
}

/// Keep the DER so one identity can be used by roles with different signing backends.
struct Generated {
	cert: CertificateDer<'static>,
	key: PrivateKeyDer<'static>,
}

impl Generated {
	fn sign(&self, provider: &crypto::Provider) -> Result<Arc<rustls::sign::CertifiedKey>> {
		let signer = provider.key_provider.load_private_key(self.key.clone_key())?;
		Ok(Arc::new(rustls::sign::CertifiedKey::new(
			vec![self.cert.clone()],
			signer,
		)))
	}
}

/// Generate a self-signed certificate and key for `hostnames`.
///
/// Valid for two weeks starting yesterday: WebTransport refuses anything longer,
/// and the backdating absorbs clock drift between two hosts that have never
/// agreed on a time source.
fn generate(hostnames: &[String]) -> Result<Generated> {
	let key_pair = rind_rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;

	let mut params = rcgen::CertificateParams::new(hostnames)?;
	let mut serial = [0; 16];
	rind::rand::fill(&mut serial).map_err(|err| Error::Rcgen(format!("random serial: {err}")))?;
	params.serial_number = Some(rcgen::SerialNumber::from_slice(&serial));
	params.not_before = ::time::OffsetDateTime::now_utc() - ::time::Duration::days(1);
	params.not_after = params.not_before + ::time::Duration::days(14);

	let cert = params.self_signed(&key_pair)?;

	// Convert the rcgen types to the rustls ones.
	let key = PrivatePkcs8KeyDer::from(key_pair.serialize_der());

	Ok(Generated {
		cert: cert.into(),
		key: key.into(),
	})
}

/// Build a [`rustls::RootCertStore`] from a list of custom PEM roots.
fn root_store(custom: &[CertificateDer<'static>]) -> Result<rustls::RootCertStore> {
	let mut roots = rustls::RootCertStore::empty();
	for cert in custom {
		roots.add(cert.clone()).map_err(Error::AddRoot)?;
	}
	Ok(roots)
}

/// Whether [`init_android`] has successfully wired up the platform verifier.
#[cfg(target_os = "android")]
static ANDROID_INITIALIZED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Initialize Android platform certificate verification.
///
/// On Android the OS trust store is only reachable through the JVM, so the
/// platform verifier needs a JNI handle to the application `Context` before it
/// can be used. Call this once at startup (e.g. from `JNI_OnLoad`) with an
/// attached [`jni::Env`] for the calling thread and the application `Context`.
/// The `moq-ffi` bindings call it automatically, so most consumers never touch
/// this directly.
///
/// Until it succeeds, clients fall back to the bundled Mozilla roots, so a
/// missing or failed init degrades to webpki verification rather than failing.
#[cfg(target_os = "android")]
pub fn init_android(env: &mut jni::Env, context: jni::objects::JObject) -> Result<()> {
	rustls_platform_verifier::android::init_with_env(env, context).map_err(Error::AndroidInit)?;
	ANDROID_INITIALIZED.store(true, std::sync::atomic::Ordering::Release);
	Ok(())
}

// ── Listen ──────────────────────────────────────────────────────────

/// TLS configuration for the server.
///
/// Certificate and keys must currently be files on disk.
/// Alternatively, you can generate a self-signed certificate given a list of hostnames.
///
/// In config files, each list field accepts either a single string or a TOML array.
#[serde_with::serde_as]
#[derive(usage_rs::Args, Clone, Default, Debug, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Listen {
	/// Override the process-default rustls provider for this listener.
	///
	/// With client authentication, a TLS 1.3 SHA-256 suite is required to
	/// fingerprint every accepted certificate. An external resolver supplies
	/// its own signing keys.
	#[usage(skip)]
	#[serde(skip)]
	pub provider: Option<crypto::Provider>,

	/// Group file reloads with other TLS configurations.
	///
	/// This programmatic-only field disables OS file watches, even with the `watch` feature,
	/// and reloads file-backed material only when [`ReloadTrigger::reload`] is called.
	/// Clones share the same reload group. It is not settable from CLI or config files.
	#[usage(skip)]
	#[serde(skip)]
	pub reload: Option<ReloadTrigger>,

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

	/// Serve this in-memory [`Identity`] alongside anything loaded from disk.
	///
	/// The programmatic alternative to `generate`, for a peer that hands the same
	/// identity to [`Connect::identity`] so both roles share one fingerprint. Not
	/// settable from the CLI or a config file, since it never exists on disk.
	#[usage(skip)]
	#[serde(skip)]
	pub identity: Option<Identity>,

	/// Consult this resolver first on every handshake; when it returns `None`, the
	/// certificates from `cert`/`key`, `generate` and `identity` answer by SNI as usual.
	///
	/// For an embedder that obtains some or all of its certificates itself, such as
	/// from an ACME CA. A resolver alone is enough to serve. Client authentication
	/// still follows the listener policy. Fingerprints cover only the loaded
	/// certificates, never the resolver's. Not settable from the CLI or a config file.
	#[usage(skip)]
	#[serde(skip)]
	pub resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,

	/// Request an optional client certificate from any issuer, including self-signed.
	///
	/// TLS verifies possession of the leaf key only. Authorize the peer by its
	/// [fingerprint](PeerIdentity::fingerprint), never by the presence of a
	/// certificate, its name or its issuer. Incompatible with [root](Self::root)
	/// and [require](Self::require). Only settable in memory.
	#[usage(skip)]
	#[serde(skip)]
	pub any_client_cert: bool,

	/// Refuse a client that presents no certificate chaining to [`root`](Self::root),
	/// instead of admitting it unauthenticated. Needs `root`.
	///
	/// Set by an embedder for a listener only its own peers dial; a public listener
	/// leaves it off, since some browsers abort a connection whose server asks.
	#[usage(skip)]
	#[serde(skip)]
	pub require: bool,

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

	/// The released `--server-tls-*` spellings and env vars, folded into the fields
	/// above by [`Self::resolved`].
	#[usage(flatten)]
	#[serde(skip)]
	pub(crate) deprecated: ListenDeprecated,
}

/// The released served-identity spellings, kept parsing but hidden.
///
/// The flags themselves mostly survived this rename (`--tls-cert` is still
/// `--tls-cert`); what they carry here is their original env var, which a Usage
/// alias cannot. A relay configured through the environment would otherwise come
/// up with no certificate at all.
#[derive(Clone, Default, Debug, usage_rs::Args)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub(crate) struct ListenDeprecated {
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
	/// Load one served identity and client-auth policy, sharing reloads across listeners.
	///
	/// File-backed certificates reload on the file watcher's thread unless [`Self::reload`] is set.
	pub fn load(&self) -> Result<Serve> {
		self.load_with(self.reload.as_ref().map_or(Source::Default, Source::Manual))
	}

	fn load_with(&self, source: Source<'_>) -> Result<Serve> {
		self.refuse_deprecated()?;
		let provider = self.provider.clone().unwrap_or_else(crypto::provider);
		let certs = Arc::new(ServeCerts::new(provider.clone()));
		certs.load_certs(self)?;
		let ClientAuth { verifier, roots } = self.client_auth(provider, source)?;
		let reload = Reload::spawn(certs.clone(), self.clone(), source)?;
		// Once the watch's own read is done, so startup warns once about what it ended up serving.
		certs.warn_expired();
		Ok(Serve(Arc::new(Serving {
			certs,
			resolver: self.resolver.clone(),
			verifier,
			roots,
			_reload: reload,
		})))
	}

	/// Returns whether any field is set, so a listener given a shared [`Serve`] can
	/// refuse a second policy instead of silently ignoring it.
	pub fn configured(&self) -> bool {
		!self.cert.is_empty()
			|| !self.key.is_empty()
			|| !self.generate.is_empty()
			|| !self.root.is_empty()
			|| self.any_client_cert
			|| self.require
			|| self.identity.is_some()
			|| self.resolver.is_some()
			|| self.reload.is_some()
			|| self.provider.is_some()
	}

	/// The released spellings in use, each paired with what replaced it.
	///
	/// Public for the same reason as [`Connect::deprecated`]: this type is flattened
	/// into custom listener parsers, not only through MoQ's `listen::Config`. The methods that build a server config refuse
	/// anyway, since a dropped `--server-tls-root` would take the mTLS client CAs
	/// with it and leave the listener accepting unauthenticated peers.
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

	/// Refuse a section parsed from released spellings, naming what replaced each.
	fn refuse_deprecated(&self) -> Result<()> {
		let deprecated = self.deprecated();
		match deprecated.is_empty() {
			true => Ok(()),
			false => Err(Error::Deprecated(deprecated)),
		}
	}

	/// Load all configured root CAs into a [`rustls::RootCertStore`].
	pub fn load_roots(&self) -> Result<rustls::RootCertStore> {
		self.refuse_deprecated()?;
		root_store(&read_roots(&self.root)?)
	}

	/// The client-certificate policy for this listener, or `None` to ask for no
	/// certificate at all, with the roots it verifies against.
	///
	/// QUIC and plain TLS share this policy, including TLS on the HTTPS port.
	fn client_auth(&self, provider: crypto::Provider, source: Source<'_>) -> Result<ClientAuth> {
		// An accepted client certificate must always yield a fingerprint for auth.
		if self.any_client_cert || !self.root.is_empty() {
			sha(&provider)?;
		}
		match (self.root.is_empty(), self.require, self.any_client_cert) {
			(false, _, true) | (true, true, true) => Err(Error::ConflictingClientRoots),
			(false, _, false) => self.client_verifier(provider, source),
			(true, true, false) => Err(Error::RequireRoots),
			(true, false, true) => Ok(ClientAuth {
				verifier: Some(Arc::new(NoCertificateVerification(provider))),
				..Default::default()
			}),
			(true, false, false) => Ok(ClientAuth::default()),
		}
	}

	/// Build the client-auth verifier, reloading configured roots in place.
	fn client_verifier(&self, provider: crypto::Provider, source: Source<'_>) -> Result<ClientAuth> {
		self.refuse_deprecated()?;
		let roots = TrustedRoots::default();
		let require = self.require;
		let initial = Self::build_client_verifier(&self.root, require, &provider, &roots)?;

		let verifier = {
			let paths = self.root.clone();
			let reload_paths = paths.clone();
			let reload_provider = provider.clone();
			let reload_roots = roots.clone();
			let verifier = ReloadingClientVerifier::new(source, &paths, initial, move || {
				Self::build_client_verifier(&reload_paths, require, &reload_provider, &reload_roots)
			})?;
			Arc::new(verifier)
		};

		Ok(ClientAuth {
			verifier: Some(verifier),
			roots,
		})
	}

	/// Build a verifier from the root files, adding them to `roots` once it builds.
	/// A client without a certificate is refused when `require` is set.
	fn build_client_verifier(
		paths: &[PathBuf],
		require: bool,
		provider: &crypto::Provider,
		roots: &TrustedRoots,
	) -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>> {
		let certs = read_roots(paths)?;
		let builder = rustls::server::WebPkiClientVerifier::builder_with_provider(
			Arc::new(root_store(&certs)?),
			provider.clone(),
		);
		let builder = match require {
			true => builder,
			false => builder.allow_unauthenticated(),
		};
		let verifier = builder.build().map_err(Error::ClientVerifier)?;
		roots.extend(certs);
		Ok(verifier)
	}

	/// Build a [`rustls::ServerConfig`] for a plain-TLS (non-QUIC) server, e.g. an
	/// RTMPS or HTTPS listener fronting the QUIC endpoint, reusing the same
	/// certificate handling the QUIC listeners use: the [`resolver`](Self::resolver)
	/// first, then on-disk `cert`/`key` pairs, `generate` self-signed certs, and the
	/// in-memory `identity`, with the same client certificate policy.
	///
	/// `alpn` sets the advertised ALPN protocols (e.g.
	/// `vec![b"h2".to_vec(), b"http/1.1".to_vec()]`); pass an empty list for a
	/// protocol like RTMPS that doesn't use ALPN.
	///
	/// Builds through [`load`](Self::load), so each call starts its own reload
	/// watcher for the certificate and root files, and fails with [`Error::Watch`]
	/// when that watcher cannot start.
	pub fn server_config(&self, alpn: Vec<Vec<u8>>) -> Result<Arc<rustls::ServerConfig>> {
		self.load()?.config(alpn)
	}
}

/// One live served identity and client-auth policy shared by a listener group.
///
/// A rotation swaps one complete snapshot: handshakes that already resolved the
/// old certificate finish with it, and a partial or invalid replacement keeps the
/// last valid snapshot serving.
#[derive(Clone, Debug)]
pub struct Serve(Arc<Serving>);

#[derive(Debug)]
struct Serving {
	certs: Arc<ServeCerts>,
	resolver: Option<Arc<dyn rustls::server::ResolvesServerCert>>,
	verifier: Option<Arc<dyn rustls::server::danger::ClientCertVerifier>>,
	roots: TrustedRoots,
	_reload: Reload,
}

/// A listener's client-certificate verifier and the roots behind it.
#[derive(Default)]
pub(crate) struct ClientAuth {
	pub(crate) verifier: Option<Arc<dyn rustls::server::danger::ClientCertVerifier>>,
	roots: TrustedRoots,
}

/// Every custom CA root a verifier has loaded, shared with its reloads: a listener's
/// client verifier, or the server verifiers a [`Connect`] built.
///
/// A rotation adds roots but never drops one. An identity is built after its
/// handshake, sometimes a peer-paced round trip later, so a root rotated out in
/// between must still be here for the lineage to reach the root the handshake
/// verified against. Listing an old root is never wrong: lineage names a root only
/// when the leaf provably descends from it. The set grows only with the
/// operator's own root files.
#[derive(Clone, Default)]
struct TrustedRoots(Arc<RwLock<Arc<[CertificateDer<'static>]>>>);

impl fmt::Debug for TrustedRoots {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("TrustedRoots")
			.field("len", &self.current().len())
			.finish()
	}
}

impl TrustedRoots {
	fn current(&self) -> Arc<[CertificateDer<'static>]> {
		self.0.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
	}

	fn extend(&self, roots: Vec<CertificateDer<'static>>) {
		let mut current = self.0.write().unwrap_or_else(std::sync::PoisonError::into_inner);
		let fresh: Vec<_> = roots.into_iter().filter(|root| !current.contains(root)).collect();
		if !fresh.is_empty() {
			*current = current.iter().cloned().chain(fresh).collect();
		}
	}
}

impl rustls::server::ResolvesServerCert for Serving {
	fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
		// Keeping this owner in the TLS config also keeps its reload watcher alive.
		// Read the name first: the resolver consumes the hello.
		let server_name = hello.server_name().map(str::to_owned);
		if let Some(resolver) = &self.resolver
			&& let Some(certified) = resolver.resolve(hello)
		{
			return Some(certified);
		}
		Some(self.certs.select(server_name.as_deref())?.rustls.clone())
	}
}

impl Serve {
	/// Serves this resolver's current certificate with the listen policy's client
	/// authentication.
	///
	/// Certificate sources in `policy` are refused with
	/// [`Error::ConflictingResolver`]. Client roots keep their usual verification and
	/// reload behavior. External certificates have no reported fingerprints.
	#[deprecated(
		note = "set `Listen::resolver` and call `Listen::load`, which keeps other certificate sources as a fallback"
	)]
	pub fn resolver(resolver: Arc<dyn rustls::server::ResolvesServerCert>, policy: &Listen) -> Result<Self> {
		let in_memory = policy.identity.is_some();
		if !policy.cert.is_empty() || !policy.key.is_empty() || !policy.generate.is_empty() || in_memory {
			#[expect(deprecated, reason = "the deprecated constructor keeps its released error")]
			return Err(Error::ConflictingResolver);
		}
		Listen {
			resolver: Some(resolver),
			..policy.clone()
		}
		.load()
	}

	/// The current certificate fingerprints, from the resolver every listener uses.
	pub fn certificates(&self) -> Certificates {
		Certificates::new(self.0.certs.info.clone())
	}

	/// The leaf certificate a client asking for `server_name` is served, for whoever ties a
	/// credential to the connection it is presented on.
	///
	/// `None` with a [`Listen::resolver`], whose choice it cannot know. Right after a reload it may
	/// name a newer certificate than the handshake that just ended was served.
	pub fn certificate(&self, server_name: Option<&str>) -> Option<CertificateDer<'static>> {
		match self.0.resolver {
			Some(_) => None,
			None => Some(self.0.certs.select(server_name)?.leaf().clone()),
		}
	}

	/// Build a TLS policy with these ALPNs and the shared identity and client verifier.
	pub fn config(&self, alpn: Vec<Vec<u8>>) -> Result<Arc<rustls::ServerConfig>> {
		// The provider that loaded the keys.
		let builder = rustls::ServerConfig::builder_with_provider(self.0.certs.provider.clone())
			.with_safe_default_protocol_versions()?;
		let verifier = self.0.verifier.as_ref();
		let mut config = match verifier {
			Some(verifier) => builder
				.with_client_cert_verifier(verifier.clone())
				.with_cert_resolver(self.0.clone()),
			None => builder.with_no_client_auth().with_cert_resolver(self.0.clone()),
		};
		config.alpn_protocols = alpn;
		if verifier.is_some() {
			config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
			config.send_tls13_tickets = 0;
		}
		Ok(Arc::new(config))
	}

	/// The identity of a client whose certificate chain, leaf first, this listener's
	/// handshake accepted.
	///
	/// It carries every root the listener has trusted, so [`PeerIdentity::lineage`]
	/// ends at the one the chain verified against even when the client did not send
	/// it, and even when that root has since rotated out.
	/// The chain is traced here, once, and every read of the identity reports that verdict:
	/// call this as the handshake completes, and only with a chain it accepted.
	pub fn peer(&self, chain: Vec<CertificateDer<'static>>) -> PeerIdentity {
		let roots = self.0.roots.current();
		// Without roots, `any_client_cert` accepted the leaf on its own.
		let rooted = !roots.is_empty();
		PeerIdentity::new(self.0.certs.provider.clone(), chain, &roots, rooted)
	}
}

/// A peer's certificate chain from a TLS handshake.
///
/// Returned by MoQ's `server::Request::peer_identity` when a client presented a
/// certificate under [`Listen::root`] or [`Listen::any_client_cert`], and by MoQ's
/// `Connection::peer_identity` for the server a dial verified. Built for a
/// listener outside this crate by [`Serve::peer`], and for a dialer by [`Connect::peer`]. Owns the chain (leaf first) so
/// callers can inspect it, e.g. [`expiry`](Self::expiry).
#[derive(Debug, Clone)]
pub struct PeerIdentity {
	provider: crypto::Provider,
	chain: Vec<CertificateDer<'static>>,
	/// Decided once, when this was built, so no later read can disagree with it.
	verdict: Verdict,
}

/// What tracing a chain found.
#[derive(Debug, Clone)]
enum Verdict {
	Traced(Trace),
	Empty,
	NoSha256,
	Untraced(String),
}

/// The certificates a leaf descends from, and how long that holds.
#[derive(Debug, Clone)]
struct Trace {
	/// The leaf's fingerprint, then each ancestor's, nearest first.
	lineage: Vec<String>,
	/// When the leaf stops being trusted, as [`PeerIdentity::expiry`] documents.
	expiry: kio::clock::Wall,
}

// The chain and verdict stay immutable even if a provider primitive panics.
impl std::panic::UnwindSafe for PeerIdentity {}
impl std::panic::RefUnwindSafe for PeerIdentity {}

impl PeerIdentity {
	/// A chain with no listener roots behind it.
	#[cfg(test)]
	pub(crate) fn from_chain(chain: Vec<CertificateDer<'static>>) -> Self {
		Self::new(crypto::provider(), chain, &[], false)
	}

	/// Trace `chain` as of now, requiring it to end at one of `roots` when `rooted`.
	fn new(
		provider: crypto::Provider,
		chain: Vec<CertificateDer<'static>>,
		roots: &[CertificateDer<'static>],
		rooted: bool,
	) -> Self {
		let verdict = trace(&provider, &chain, roots, rooted, UnixTime::now());
		Self {
			provider,
			chain,
			verdict,
		}
	}

	/// The presented certificate chain, leaf first.
	///
	/// Exposes [`rustls::pki_types::CertificateDer`] directly (already part of
	/// this crate's public API via the `rustls` re-export), so a major `rustls`
	/// bump is a breaking change for consumers of this method.
	pub fn chain(&self) -> &[CertificateDer<'static>] {
		&self.chain
	}

	/// The leaf certificate's SHA-256 fingerprint, hex encoded: the same value a
	/// peer serving that certificate reports as its [`Identity::fingerprint`].
	///
	/// `None` for an empty chain, or when the crypto provider has no TLS 1.3 SHA-256 suite.
	pub fn fingerprint(&self) -> Option<String> {
		let leaf = self.chain.first()?;
		Some(hex::encode(sha(&self.provider).ok()?.hash(leaf.as_ref())))
	}

	/// The peer's name: the leaf's first SAN DNS name, else its CN, else its
	/// fingerprint, so it is never empty for a chain that parses.
	pub fn name(&self) -> Option<String> {
		let (_, cert) = x509_parser::parse_x509_certificate(self.chain.first()?).ok()?;
		subject_name(&cert).or_else(|| self.fingerprint())
	}

	/// The leaf's SHA-256 fingerprint, then each certificate the leaf provably descends
	/// from, nearest first, all hex encoded: presented intermediates and roots, and the
	/// configured custom root the chain verified against, whether or not the peer sent it.
	///
	/// A peer sends whatever certificates it likes after its leaf, including public
	/// intermediates it was never issued under, so only one whose key signed a link of
	/// a path up from the leaf is listed. Every path is followed, so the order the peer
	/// sent them in does not matter. A client of a listener with [`Listen::root`] lists
	/// only paths that end at one of those roots.
	///
	/// Traced once, when the identity was built, so it is the same on every call.
	///
	/// Fails when the chain is empty, when no path ends at a root the listener requires, or
	/// when there are more candidates than tracing allows, which a chain a CA issued never
	/// comes near.
	pub fn lineage(&self) -> Result<Vec<String>> {
		match &self.verdict {
			Verdict::Traced(trace) => Ok(trace.lineage.clone()),
			Verdict::Empty => Err(Error::Empty),
			Verdict::NoSha256 => Err(Error::NoSha256),
			Verdict::Untraced(reason) => Err(Error::Lineage(reason.clone())),
		}
	}

	/// The leaf certificate's serial in lowercase hex without leading zeros, or "0" for zero.
	pub fn serial(&self) -> Option<String> {
		let leaf = self.chain.first()?;
		let (_, cert) = x509_parser::parse_x509_certificate(leaf).ok()?;
		Some(cert.serial.to_str_radix(16))
	}

	/// The leaf certificate's issuer, as a distinguished name.
	pub fn issuer(&self) -> Option<String> {
		let leaf = self.chain.first()?;
		let (_, cert) = x509_parser::parse_x509_certificate(leaf).ok()?;
		Some(cert.issuer().to_string())
	}

	/// When the certificate stops vouching for the peer, saturated to the wall range.
	///
	/// For a client of a listener with [`Listen::root`], the earliest `notAfter` among the
	/// certificates [`lineage`](Self::lineage) lists. A configured root's dates count only
	/// where it sits below another root, as TLS trusts the root a path ends at whatever its
	/// dates.
	///
	/// Otherwise the leaf's own `notAfter`: an issuer the peer also sent, even one already
	/// expired, does not shorten it.
	///
	/// `None` when [`lineage`](Self::lineage) fails.
	pub fn expiry(&self) -> Option<kio::clock::Wall> {
		match &self.verdict {
			Verdict::Traced(trace) => Some(trace.expiry),
			_ => None,
		}
	}
}

/// The most certificates issued under the configured roots that tracing accepts in one
/// chain, leaf aside. Path building allows six on a path, so this leaves room for several
/// cross-signed ones.
const MAX_ISSUERS: usize = 16;

/// Trace `chain`, leaf first, as of `now`. When `rooted`, every path must end at one of
/// `roots`; otherwise a path may also end at any certificate the peer sent, and only the
/// leaf's dates count.
fn trace(
	provider: &crypto::Provider,
	chain: &[CertificateDer<'static>],
	roots: &[CertificateDer<'static>],
	rooted: bool,
	now: UnixTime,
) -> Verdict {
	use std::cell::{Cell, RefCell};

	/// Lineage is about issuance, not purpose, so any EKU passes.
	struct AnyUsage;
	impl webpki::ExtendedKeyUsageValidator for AnyUsage {
		fn validate(&self, _: webpki::KeyPurposeIdIter<'_, '_>) -> std::result::Result<(), webpki::Error> {
			Ok(())
		}
	}

	let Some((leaf, presented)) = chain.split_first() else {
		return Verdict::Empty;
	};
	let Ok(sha) = sha(provider) else {
		return Verdict::NoSha256;
	};
	let leaf_cert = match webpki::EndEntityCert::try_from(leaf) {
		Ok(cert) => cert,
		Err(err) => return Verdict::Untraced(err.to_string()),
	};
	let presented = match rooted {
		true => issued(provider, presented, roots),
		false => presented.to_vec(),
	};
	if rooted && presented.len() > MAX_ISSUERS {
		return Verdict::Untraced(format!("more than {MAX_ISSUERS} issuers"));
	}
	let ends = match rooted {
		true => &[][..],
		false => &presented[..],
	};
	// A certificate that is not even a valid anchor cannot be one's issuer.
	let (candidates, anchors): (Vec<&CertificateDer<'_>>, Vec<_>) = ends
		.iter()
		.chain(roots)
		.filter_map(|der| webpki::anchor_from_trusted_cert(der).ok().map(|anchor| (der, anchor)))
		.unzip();

	/// A certificate on some path found.
	struct Found {
		der: Vec<u8>,
		/// Its shortest distance from the leaf.
		depth: usize,
		/// Whether a path needs it to be within its dates.
		dated: bool,
	}
	let certs = RefCell::new(vec![Found {
		der: leaf.to_vec(),
		depth: 0,
		dated: true,
	}]);
	let found = Cell::new(false);
	let record = |path: &webpki::VerifiedPath<'_>| {
		found.set(true);
		let mut certs = certs.borrow_mut();
		let mut add = |der: &[u8], depth: usize, dated: bool| match certs.iter_mut().find(|cert| cert.der == der) {
			Some(cert) => {
				cert.depth = cert.depth.min(depth);
				cert.dated |= dated;
			}
			None => certs.push(Found {
				der: der.to_vec(),
				depth,
				dated,
			}),
		};
		let anchor = anchors
			.iter()
			.position(|anchor| std::ptr::eq(anchor, path.anchor()))
			.map(|slot| candidates[slot].as_ref());
		let mut depth = 0;
		for cert in path.intermediate_certificates() {
			depth += 1;
			// A sent copy of the root that ends the path is still that root.
			add(cert.der().as_ref(), depth, Some(cert.der().as_ref()) != anchor);
		}
		if let Some(der) = anchor {
			// TLS trusts a root whatever its dates.
			add(der, depth + 1, !roots.iter().any(|root| root.as_ref() == der));
		}
		// Refused, so path building keeps looking for the next path.
		Err(webpki::Error::UnknownIssuer)
	};
	let result = leaf_cert.verify_for_usage(
		provider.signature_verification_algorithms.all,
		&anchors,
		&presented,
		now,
		AnyUsage,
		None,
		Some(&record),
	);
	// Only exhausting the budget stops the search early; any other error means
	// every candidate path was tried.
	if let Err(
		err @ (webpki::Error::MaximumSignatureChecksExceeded
		| webpki::Error::MaximumPathBuildCallsExceeded
		| webpki::Error::MaximumNameConstraintComparisonsExceeded),
	) = result
	{
		return Verdict::Untraced(err.to_string());
	}

	let mut certs = certs.into_inner();
	if rooted && !found.get() {
		return Verdict::Untraced("no valid path to a trusted root".into());
	}
	// Stable, so certificates at one depth keep the order they were found in.
	certs.sort_by_key(|cert| cert.depth);
	let mut expiry = wall(u64::MAX);
	// Unrooted, an issuer the peer also sent may be one nothing relied on, so only the leaf
	// (depth 0) counts.
	for cert in certs.iter().filter(|cert| cert.dated && (rooted || cert.depth == 0)) {
		match x509_parser::parse_x509_certificate(&cert.der) {
			Ok((_, cert)) => expiry = expiry.min(not_after(&cert)),
			Err(err) => return Verdict::Untraced(err.to_string()),
		}
	}
	Verdict::Traced(Trace {
		lineage: certs.iter().map(|cert| hex::encode(sha.hash(&cert.der))).collect(),
		expiry,
	})
}

/// The `presented` certificates that one of `roots` signed, directly or through another
/// presented one, so path building spends its budget on nothing else.
///
/// Stops once more than [`MAX_ISSUERS`] are found, so the work stays linear in what the
/// peer sent.
fn issued(
	provider: &crypto::Provider,
	presented: &[CertificateDer<'static>],
	roots: &[CertificateDer<'static>],
) -> Vec<CertificateDer<'static>> {
	fn parse<'a>(der: &'a CertificateDer<'static>) -> Option<Parsed<'a>> {
		let (_, cert) = x509_parser::parse_x509_certificate(der).ok()?;
		Some((der, cert))
	}
	let mut pending: Vec<Parsed<'_>> = presented.iter().filter_map(parse).collect();
	let mut issuers: Vec<Parsed<'_>> = roots.iter().filter_map(parse).collect();
	let trusted = issuers.len();
	let mut next = 0;
	while next < issuers.len() && issuers.len() - trusted <= MAX_ISSUERS {
		let issuer = &issuers[next].1;
		let (signed, rest): (Vec<_>, Vec<_>) = pending
			.into_iter()
			.partition(|(_, cert)| signed_by(provider, cert, issuer));
		issuers.extend(signed);
		pending = rest;
		next += 1;
	}
	issuers.drain(trusted..).map(|(der, _)| der.clone()).collect()
}

type Parsed<'a> = (
	&'a CertificateDer<'static>,
	x509_parser::certificate::X509Certificate<'a>,
);

/// Whether `issuer`'s key signed `cert`, and `cert` names it as the issuer.
fn signed_by(
	provider: &crypto::Provider,
	cert: &x509_parser::certificate::X509Certificate<'_>,
	issuer: &x509_parser::certificate::X509Certificate<'_>,
) -> bool {
	if cert.issuer().as_raw() != issuer.subject().as_raw() {
		return false;
	}
	let oid = cert.signature_algorithm.algorithm.as_bytes();
	provider
		.signature_verification_algorithms
		.all
		.iter()
		// The identifier's DER opens with the OID's own tag and length.
		.filter(|alg| alg.signature_alg_id().get(2..).is_some_and(|id| id.starts_with(oid)))
		.any(|alg| {
			alg.verify_signature(
				&issuer.public_key().subject_public_key.data,
				cert.tbs_certificate.as_ref(),
				&cert.signature_value.data,
			)
			.is_ok()
		})
}

/// The certificate's first SAN DNS name, else its CN.
fn subject_name(cert: &x509_parser::certificate::X509Certificate<'_>) -> Option<String> {
	let san = cert.subject_alternative_name().ok().flatten().and_then(|san| {
		san.value.general_names.iter().find_map(|name| match name {
			x509_parser::extensions::GeneralName::DNSName(dns) => Some((*dns).to_string()),
			_ => None,
		})
	});
	let cn = || {
		cert.subject()
			.iter_common_name()
			.next()
			.and_then(|cn| cn.as_str().ok())
			.map(str::to_string)
	};
	san.or_else(cn)
}

/// The certificate's `notAfter`, saturated to the wall range.
fn not_after(cert: &x509_parser::certificate::X509Certificate<'_>) -> kio::clock::Wall {
	// Before 1970 reads as the epoch and past 2554 as the last wall time: no
	// representable now compares differently against the saturated value.
	wall(u64::try_from(cert.validity().not_after.timestamp()).unwrap_or(0))
}

/// The wall time `secs` after the Unix epoch, saturated to the wall range.
fn wall(secs: u64) -> kio::clock::Wall {
	kio::clock::Wall::UNIX_EPOCH.saturating_add(std::time::Duration::from_secs(secs))
}

/// One certificate a server is serving, reported by [`Certificates::served`].
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Certificate {
	/// The first SAN DNS name, else the CN, else the fingerprint, as [`PeerIdentity::name`] reports
	/// it. `None` when the certificate does not parse or the fingerprint is also missing.
	pub name: Option<String>,
	/// The SHA-256 fingerprint, hex encoded, or `None` when the crypto provider has no TLS 1.3
	/// SHA-256 suite.
	pub fingerprint: Option<String>,
	/// When the certificate expires (`notAfter`), saturated to the wall range, or `None` when it
	/// does not parse.
	pub expiry: Option<kio::clock::Wall>,
}

impl Certificate {
	fn new(der: &CertificateDer<'_>, sha: Option<&crypto::Sha256>) -> Self {
		let fingerprint = sha.map(|sha| hex::encode(sha.hash(der.as_ref())));
		let parsed = x509_parser::parse_x509_certificate(der).ok().map(|(_, cert)| cert);
		Self {
			name: parsed
				.as_ref()
				.and_then(|cert| subject_name(cert).or_else(|| fingerprint.clone())),
			expiry: parsed.as_ref().map(not_after),
			fingerprint,
		}
	}
}

/// The certificates a server is currently serving, and how their reloads have gone.
#[derive(Debug, Default)]
pub(crate) struct Info {
	pub(crate) certs: Vec<Arc<Certified>>,
	/// What [`Certificates`] reports: one per entry of `certs`, or the fixed set from
	/// [`Certificates::from_pem`], which has no keys to serve.
	served: Vec<Certificate>,
	reload_failures: u64,
}

/// A live handle to the certificates a MoQ server is serving.
///
/// Cheap to clone, and every read reflects the latest hot reload of the files on
/// disk, so a caller can build one at startup and hold it for the process
/// lifetime. Obtained from `server::Server::certificates` on a MoQ transport, or
/// [`Serve::certificates`]; the default is an empty set.
#[derive(Clone, Debug, Default)]
pub struct Certificates {
	info: Arc<RwLock<Info>>,
}

impl Certificates {
	pub(crate) fn new(info: Arc<RwLock<Info>>) -> Self {
		Self { info }
	}

	/// A fixed handle reporting the certificates in the PEM `chain`, one
	/// fingerprint each and in file order.
	///
	/// For an external listener with fixed TLS material that publishes what it serves.
	/// Nothing hot reloads here:
	/// such a listener fixes its TLS material when it is built, so the
	/// fingerprints are computed once and never change.
	pub fn from_pem(chain: &[u8]) -> Result<Self> {
		use rustls::pki_types::pem::PemObject;

		let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_slice_iter(chain)
			.collect::<std::result::Result<_, _>>()
			.map_err(Error::Read)?;
		if certs.is_empty() {
			return Err(Error::Empty);
		}
		let sha = sha(&crypto::provider())?;
		Ok(Self::new(Arc::new(RwLock::new(Info {
			served: certs.iter().map(|cert| Certificate::new(cert, Some(&sha))).collect(),
			..Default::default()
		}))))
	}

	/// The SHA-256 fingerprints of the certificates being served right now, hex
	/// encoded, one per certificate and in configuration order.
	///
	/// Covers only the loaded certificates: those a [`Listen::resolver`] serves are
	/// never listed.
	///
	/// Empty when the server has no TLS-bearing backend, or when its crypto provider has no TLS 1.3
	/// SHA-256 suite. Re-read this per use rather than caching it: a cert rotation on disk changes
	/// the values.
	pub fn fingerprints(&self) -> Vec<String> {
		self.read()
			.served
			.iter()
			.filter_map(|cert| cert.fingerprint.clone())
			.collect()
	}

	/// The certificates being served right now, in configuration order.
	///
	/// Covers the same certificates as [`Self::fingerprints`], so it is empty for a listener with
	/// no TLS or only a [`Listen::resolver`]. An expired certificate is still served and listed.
	pub fn served(&self) -> Vec<Certificate> {
		self.read().served.clone()
	}

	/// How many times reloading the certificates from disk has failed, each of which kept the
	/// previous set.
	///
	/// Counts reloads, not rotations: files written in place, or a certificate and key replaced
	/// one at a time, can fail in between and then succeed. Always 0 for [`Self::from_pem`], which never reloads.
	pub fn reload_failures(&self) -> u64 {
		self.read().reload_failures
	}

	fn read(&self) -> std::sync::RwLockReadGuard<'_, Info> {
		// A panicking writer can't leave the cert list half-updated (it is
		// replaced wholesale), so a poisoned lock is still safe to read.
		self.info.read().unwrap_or_else(std::sync::PoisonError::into_inner)
	}
}

/// Delegates each server-certificate check to the latest valid root verifier.
#[derive(Debug)]
struct ReloadingServerVerifier {
	inner: Reloading<dyn rustls::client::danger::ServerCertVerifier>,
}

impl ReloadingServerVerifier {
	fn new(
		source: Source<'_>,
		paths: &[PathBuf],
		initial: Arc<dyn rustls::client::danger::ServerCertVerifier>,
		build: impl Fn() -> Result<Arc<dyn rustls::client::danger::ServerCertVerifier>> + Send + Sync + 'static,
	) -> Result<Self> {
		Ok(Self {
			inner: Reloading::new(source, paths, initial, "server roots", build)?,
		})
	}
}

impl rustls::client::danger::ServerCertVerifier for ReloadingServerVerifier {
	fn verify_server_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		intermediates: &[CertificateDer<'_>],
		server_name: &ServerName<'_>,
		ocsp_response: &[u8],
		now: UnixTime,
	) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
		self.inner
			.current()
			.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		self.inner.current().verify_tls12_signature(message, cert, dss)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		self.inner.current().verify_tls13_signature(message, cert, dss)
	}

	fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
		self.inner.current().supported_verify_schemes()
	}

	fn requires_raw_public_keys(&self) -> bool {
		self.inner.current().requires_raw_public_keys()
	}
}

/// Delegates each client-certificate check to the latest valid root verifier.
#[derive(Debug)]
struct ReloadingClientVerifier {
	inner: Reloading<dyn rustls::server::danger::ClientCertVerifier>,
}

impl ReloadingClientVerifier {
	fn new(
		source: Source<'_>,
		paths: &[PathBuf],
		initial: Arc<dyn rustls::server::danger::ClientCertVerifier>,
		build: impl Fn() -> Result<Arc<dyn rustls::server::danger::ClientCertVerifier>> + Send + Sync + 'static,
	) -> Result<Self> {
		Ok(Self {
			inner: Reloading::new(source, paths, initial, "client roots", build)?,
		})
	}
}

impl rustls::server::danger::ClientCertVerifier for ReloadingClientVerifier {
	fn offer_client_auth(&self) -> bool {
		self.inner.current().offer_client_auth()
	}

	fn client_auth_mandatory(&self) -> bool {
		self.inner.current().client_auth_mandatory()
	}

	fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
		// A live verifier cannot return a borrowed slice from a replaceable value.
		// Empty hints ask clients to offer any configured identity, which rustls
		// then verifies against the current roots.
		&[]
	}

	fn verify_client_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		intermediates: &[CertificateDer<'_>],
		now: UnixTime,
	) -> std::result::Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
		self.inner.current().verify_client_cert(end_entity, intermediates, now)
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		self.inner.current().verify_tls12_signature(message, cert, dss)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		self.inner.current().verify_tls13_signature(message, cert, dss)
	}

	fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
		self.inner.current().supported_verify_schemes()
	}

	fn requires_raw_public_keys(&self) -> bool {
		self.inner.current().requires_raw_public_keys()
	}
}

// ── NoCertificateVerification ───────────────────────────────────────

#[derive(Debug)]
struct NoCertificateVerification(crypto::Provider);

impl rustls::client::danger::ServerCertVerifier for NoCertificateVerification {
	fn verify_server_cert(
		&self,
		_end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_server_name: &ServerName<'_>,
		_ocsp: &[u8],
		_now: UnixTime,
	) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
		Ok(rustls::client::danger::ServerCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
	}

	fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
		self.0.signature_verification_algorithms.supported_schemes()
	}
}

// Skip issuer checks in either direction, but always verify CertificateVerify
// with the presented leaf key and the negotiated signature scheme.
impl rustls::server::danger::ClientCertVerifier for NoCertificateVerification {
	fn client_auth_mandatory(&self) -> bool {
		false
	}

	fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
		&[]
	}

	fn verify_client_cert(
		&self,
		_end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_now: UnixTime,
	) -> std::result::Result<rustls::server::danger::ClientCertVerified, rustls::Error> {
		Ok(rustls::server::danger::ClientCertVerified::assertion())
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::client::danger::ServerCertVerifier::verify_tls12_signature(self, message, cert, dss)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::client::danger::ServerCertVerifier::verify_tls13_signature(self, message, cert, dss)
	}

	fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
		rustls::client::danger::ServerCertVerifier::supported_verify_schemes(self)
	}
}

// ── FingerprintVerifier ─────────────────────────────────────────────

/// Accepts a server whose leaf certificate has one of these SHA-256 fingerprints,
/// ignoring the CA chain and the server name.
///
/// What [`Connect::fingerprint`] installs; public for a dialer that learns a pin
/// per connection and swaps it into a clone of a built config.
#[derive(Debug)]
pub struct FingerprintVerifier {
	provider: crypto::Provider,
	fingerprints: Vec<[u8; 32]>,
}

impl FingerprintVerifier {
	/// Pin `fingerprints`, verifying handshake signatures with `provider`.
	///
	/// Fails with [`Error::NoSha256`] when `provider` has no TLS 1.3 SHA-256 suite to hash leaves with.
	pub fn new(provider: crypto::Provider, fingerprints: Vec<[u8; 32]>) -> Result<Self> {
		sha(&provider)?;
		Ok(Self { provider, fingerprints })
	}
}

impl rustls::client::danger::ServerCertVerifier for FingerprintVerifier {
	fn verify_server_cert(
		&self,
		end_entity: &CertificateDer<'_>,
		_intermediates: &[CertificateDer<'_>],
		_server_name: &ServerName<'_>,
		_ocsp: &[u8],
		_now: UnixTime,
	) -> std::result::Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
		let fingerprint = crypto::Sha256::new(&self.provider)
			.ok_or_else(|| rustls::Error::General("the crypto provider lacks SHA-256".into()))?
			.hash(end_entity);
		if self.fingerprints.contains(&fingerprint) {
			Ok(rustls::client::danger::ServerCertVerified::assertion())
		} else {
			Err(rustls::Error::General("fingerprint mismatch".into()))
		}
	}

	fn verify_tls12_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
	}

	fn verify_tls13_signature(
		&self,
		message: &[u8],
		cert: &CertificateDer<'_>,
		dss: &rustls::DigitallySignedStruct,
	) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
		rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
	}

	fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
		self.provider.signature_verification_algorithms.supported_schemes()
	}
}

// ── ServeCerts ──────────────────────────────────────────────────────

#[derive(Debug)]
pub(crate) struct ServeCerts {
	pub info: Arc<RwLock<Info>>,
	provider: crypto::Provider,
	/// The self-signed certificate, kept so a reload doesn't mint a new one.
	generated: RwLock<Option<Arc<Certified>>>,
	/// Held across each read and install, so the startup reread and a watcher reload
	/// on another thread never let an older read replace a newer one.
	serial: std::sync::Mutex<()>,
}

impl ServeCerts {
	pub fn new(provider: crypto::Provider) -> Self {
		Self {
			info: Arc::new(RwLock::new(Info::default())),
			provider,
			generated: RwLock::new(None),
			serial: std::sync::Mutex::new(()),
		}
	}

	pub fn load_certs(&self, config: &Listen) -> Result<()> {
		if config.cert.len() != config.key.len() {
			return Err(Error::CertKeyCountMismatch);
		}
		// An in-memory identity and a resolver are certificate sources like the other
		// two, so a listener configured with only one of them still has something to
		// serve. With only a resolver, the loaded set is empty.
		let programmatic = config.identity.is_some() || config.resolver.is_some();
		if config.cert.is_empty() && config.generate.is_empty() && !programmatic {
			return Err(Error::NoCertSource);
		}

		let _serial = self.serial.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		let mut certs = Vec::new();

		// Load the certificate and key files based on their index.
		for (cert, key) in config.cert.iter().zip(config.key.iter()) {
			certs.push(Arc::new(self.load(cert, key)?));
		}

		// Generate a self-signed certificate if requested.
		if !config.generate.is_empty() {
			certs.push(self.generated(&config.generate)?);
		}

		if let Some(identity) = &config.identity {
			certs.push(Arc::new(Certified::signed(
				&self.provider,
				identity.pair.sign(&self.provider)?,
			)));
		}

		self.set_certs(certs);
		Ok(())
	}

	/// The self-signed certificate, minted on the first load and reused afterwards.
	///
	/// Rotating a file-backed pair triggers a reload of every source, and a fresh
	/// self-signed leaf would break anyone who pinned the old one even though nothing
	/// asked for it to change.
	fn generated(&self, hostnames: &[String]) -> Result<Arc<Certified>> {
		let mut generated = self.generated.write().expect("generated write lock poisoned");
		if let Some(existing) = generated.as_ref() {
			return Ok(existing.clone());
		}

		let certified = Arc::new(Certified::signed(
			&self.provider,
			generate(hostnames)?.sign(&self.provider)?,
		));
		*generated = Some(certified.clone());
		Ok(certified)
	}

	// Load a certificate and corresponding key from a file, but don't add it to the certs
	fn load(&self, chain_path: &Path, key_path: &Path) -> Result<Certified> {
		Ok(Certified::signed(
			&self.provider,
			load_key_pair(&self.provider, chain_path, key_path)?,
		))
	}

	// Replace the certificates
	pub fn set_certs(&self, certs: Vec<Arc<Certified>>) {
		let served = certs.iter().map(|ck| ck.details.clone()).collect();

		let mut info = self.info.write().expect("info write lock poisoned");
		info.certs = certs;
		info.served = served;
	}

	/// Load `config` again, counting a failure, which keeps serving the previous set.
	fn reload(&self, config: &Listen) -> Result<()> {
		self.load_certs(config).inspect_err(|_| {
			self.info.write().expect("info write lock poisoned").reload_failures += 1;
		})
	}

	/// Warn about each loaded certificate that has expired. It is served anyway: refusing it
	/// would turn an expired certificate into a harder outage.
	fn warn_expired(&self) {
		// The host's clock, like rustls's own validity checks.
		let now = wall(UnixTime::now().as_secs());
		for cert in Certificates::new(self.info.clone()).served() {
			if let Some(expiry) = cert.expiry
				&& expiry < now
			{
				tracing::warn!(
					name = cert.name,
					fingerprint = cert.fingerprint,
					not_after = expiry.saturating_duration_since(kio::clock::Wall::UNIX_EPOCH).as_secs(),
					"serving an expired TLS certificate"
				);
			}
		}
	}

	/// The certificate to serve for `server_name`, or the first configured one when
	/// nothing matches. `None` only when nothing is configured at all.
	///
	/// Every backend resolves the SNI through the same snapshot.
	pub(crate) fn select(&self, server_name: Option<&str>) -> Option<Arc<Certified>> {
		let info = self.info.read().expect("info read lock poisoned");
		if info.certs.is_empty() {
			// A resolver-only listener lands here for every name its resolver
			// declines, and the remote peer picks that name, so keep it quiet.
			tracing::debug!(?server_name, "no certificate loaded");
			return None;
		}

		if let Some(name) = server_name
			&& let Ok(dns_name) = ServerName::try_from(name)
		{
			for ck in info.certs.iter() {
				// A malformed leaf can't match a name, but it also shouldn't take the
				// whole selection down: skip it and let the next candidate answer.
				let Ok(leaf) = webpki::EndEntityCert::try_from(ck.leaf()) else {
					tracing::warn!("failed to parse served certificate");
					continue;
				};

				if leaf.verify_is_valid_for_subject_name(&dns_name).is_ok() {
					return Some(ck.clone());
				}
			}
		}

		// The client asked for a hostname none of the certificates cover (or sent no
		// SNI at all). Serve the first one and let it decide whether to trust it.
		// Only a named miss among several identities can point at a missing
		// certificate: no SNI (an IP-address health probe) and a lone identity are
		// ordinary, and warning on every such handshake floods the logs.
		if server_name.is_some() && info.certs.len() > 1 {
			tracing::warn!(?server_name, "no SNI certificate found");
		} else {
			tracing::debug!(?server_name, "no SNI certificate found");
		}
		info.certs.first().cloned()
	}
}

impl rustls::server::ResolvesServerCert for ServeCerts {
	fn resolve(&self, client_hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
		Some(self.select(client_hello.server_name())?.rustls.clone())
	}
}

// ── Reload ──────────────────────────────────────────────────────────

/// Holds the certificate reload watcher for as long as the listener that started it.
///
/// Dropping the listener never waits for a read in progress.
#[derive(Debug)]
pub(crate) struct Reload {
	/// Named for the drop alone: nothing reads it, and losing it stops the watcher.
	/// `None` when reloads are disabled or there are no file-backed pairs.
	_watcher: Option<Watcher>,
}

impl Reload {
	/// Start watching the file-backed pairs in `config`, if it has any.
	///
	/// The watch is registered before this returns, so it covers the listener from
	/// the moment it goes live. The watcher holds only a weak reference, so it never
	/// keeps the certificates alive after the listener is gone.
	fn spawn(certs: Arc<ServeCerts>, config: Listen, source: Source<'_>) -> Result<Self> {
		let paths: Vec<PathBuf> = config.cert.iter().chain(config.key.iter()).cloned().collect();
		if paths.is_empty() {
			return Ok(Self { _watcher: None });
		}
		let weak = Arc::downgrade(&certs);
		let reload = config.clone();
		let watcher = source.watch(&paths, move || {
			let Some(certs) = weak.upgrade() else { return };
			tracing::info!("reloading server certificates");
			match certs.reload(&reload) {
				Ok(()) => certs.warn_expired(),
				Err(err) => tracing::warn!(%err, "failed to reload server certificates"),
			}
		})?;

		// The certificates were loaded before the watch existed, so anything that
		// landed in between produced no event and would sit unseen until the next
		// unrelated change. Read once more now that nothing further can be missed.
		if source.resync()
			&& let Err(err) = certs.reload(&config)
		{
			// The previously loaded set is still being served, so this is not fatal:
			// a rotation caught mid-write reloads again on the event it will emit.
			tracing::warn!(%err, "failed to re-read server certificates after watching");
		}

		Ok(Self { _watcher: watcher })
	}
}

/// An explicit TLS session secret log shared by an endpoint's handshakes.
///
/// On Unix, new files are private and existing files accessible to group or other users
/// are refused; their permissions are never changed. Elsewhere, ACLs are not checked, so
/// callers must secure the file themselves. Open failures stop initialization.
#[derive(Debug)]
pub struct KeyLog(std::sync::Mutex<std::fs::File>);

impl KeyLog {
	/// Open a regular file (private on Unix) for appending NSS-format session secrets.
	pub fn open(path: &std::path::Path) -> Result<Self> {
		// Refuse an existing FIFO or device before an append open could block.
		if fs::metadata(path).is_ok_and(|metadata| !metadata.is_file()) {
			return Err(Error::KeyLog(io::Error::new(
				io::ErrorKind::InvalidInput,
				"key log must be a regular file",
			)));
		}
		let mut options = std::fs::OpenOptions::new();
		options.create(true).append(true);
		#[cfg(unix)]
		{
			use std::os::unix::fs::OpenOptionsExt;
			options.mode(0o600);
		}
		let file = options.open(path).map_err(Error::KeyLog)?;
		let metadata = file.metadata().map_err(Error::KeyLog)?;
		if !metadata.is_file() {
			return Err(Error::KeyLog(std::io::Error::new(
				std::io::ErrorKind::InvalidInput,
				"key log must be a regular file",
			)));
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			if metadata.permissions().mode() & 0o077 != 0 {
				return Err(Error::KeyLog(std::io::Error::new(
					std::io::ErrorKind::PermissionDenied,
					"key log is accessible to other users",
				)));
			}
		}
		Ok(Self(std::sync::Mutex::new(file)))
	}
}

impl rustls::KeyLog for KeyLog {
	fn log(&self, label: &str, client_random: &[u8], secret: &[u8]) {
		use std::io::Write;
		// Separate endpoints can open the same append path. Emit one complete record
		// rather than letting formatting interleave fragments through independent handles.
		let line = format!("{label} {} {}\n", hex::encode(client_random), hex::encode(secret));
		let mut file = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
		if let Err(error) = file.write_all(line.as_bytes()) {
			tracing::error!(%error, "failed to write TLS key log");
		}
	}
}
