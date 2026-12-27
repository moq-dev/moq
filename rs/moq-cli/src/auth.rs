//! `moq auth`: generate, sign, and verify the JWT tokens a relay authenticates with.
//!
//! The `moq-auth` library underneath stays free of CLI concerns.

use anyhow::Context;
use std::net::SocketAddr;
use std::{io, path::PathBuf};

use moq_auth::serve::{Keys, Policy};
use moq_auth::{Algorithm, Permissions, Prefix};

/// Generate, sign, and verify the JWT tokens a relay authenticates with.
#[derive(usage_rs::Args, Clone, Debug)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct Args {
	#[usage(subcommand)]
	command: Command,
}

impl Args {
	/// Whether this subcommand runs a multi-threaded HTTP server (`auth serve`) rather than
	/// a single-request client call (`sessions` / `revalidate`).
	pub fn needs_multi_thread(&self) -> bool {
		matches!(self.command, Command::Serve(_))
	}

	/// Run purely local synchronous subcommands (`generate`, `sign`, `verify`, `public`) without
	/// starting a Tokio runtime or initializing rustls. Returns `Ok(Some(self))` for async
	/// subcommands (`serve`, `sessions`, `revalidate`).
	pub fn try_run_sync(self) -> anyhow::Result<Option<Self>> {
		match self.command {
			Command::Generate {
				algorithm,
				id,
				out,
				out_dir,
				public,
				public_dir,
				root,
				publish,
				subscribe,
				push,
				listen,
			} => {
				let id = match id {
					Some(id) => moq_auth::KeyId::decode(&id)?,
					None => moq_auth::KeyId::random(),
				};

				let mut key = moq_auth::Key::generate(algorithm, Some(id.clone()))?;
				if [&publish, &subscribe, &push, &listen]
					.iter()
					.any(|role| !role.is_empty())
				{
					let prefixes = |role: Vec<Prefix>| role.into_iter().collect::<moq_auth::Prefixes>();
					key = key.with_scope(
						moq_auth::Scope::new(root, prefixes(publish), prefixes(subscribe))
							.with_push(prefixes(push))
							.with_listen(prefixes(listen)),
					)?;
				}

				// `-` is stdout, the default for the private key.
				let named = |dir: Option<PathBuf>, path: Option<PathBuf>| match dir {
					Some(dir) => Some(dir.join(format!("{id}.jwk"))),
					None => path,
				};
				let private = named(out_dir, out).unwrap_or_else(|| PathBuf::from("-"));

				// Both halves in one place would leave the signing key where the public one is
				// published. Each file is created, then the two are compared by identity, which
				// catches every alias of one file (a symlink, a hard link, a case-folded name, or
				// stdout redirected into the other file).
				// The public key is derived first, so a symmetric key fails without leaving a file.
				let public = named(public_dir, public)
					.map(|path| anyhow::Ok((key.public()?, Output::create(&path, false)?, path)))
					.transpose()?;
				let output = Output::create(&private, true)?;
				if let Some((_, public, path)) = &public
					&& public.is(&output)?
				{
					if public.created {
						std::fs::remove_file(path)?;
					}
					anyhow::bail!(
						"--out and --public name the same destination; give each key its own file, or --out-dir/--public-dir their own directories"
					);
				}

				// Written through the handles just compared, never reopened by path, so swapping a
				// path for a symlink after the check cannot redirect a key. The public key goes
				// first, so a failed write never replaces the signing key.
				if let Some((public, out, _)) = &public {
					out.write(public)?;
				}
				output.write(&key)?;
				Ok(None)
			}

			Command::Sign {
				key,
				root,
				publish,
				subscribe,
				push,
				listen,
				expires,
				ttl,
				unbounded,
				issued,
				id,
			} => {
				let key = read_key(&key)?;
				let expires = match (unbounded, expires) {
					(true, _) => None,
					(false, Some(expires)) => Some(expires.into()),
					(false, None) => Some(
						kio::clock::wall()
							.checked_add(ttl.into())
							.context("--ttl reaches past the system clock's range")?,
					),
				};

				let payload = moq_auth::Claims::default()
					.with_root(root)
					.with_publish(publish)
					.with_subscribe(subscribe)
					.with_push(push)
					.with_listen(listen)
					.with_expires(expires)
					.with_issued(issued.map(Into::into))
					.with_id(id.as_deref().map(moq_auth::TokenId::decode).transpose()?);

				let token = key.sign(&payload)?;
				println!("{token}");
				Ok(None)
			}

			Command::Verify { key, token } => {
				if is_dash(&key) && is_dash(&token) {
					anyhow::bail!("--key and --in cannot both read from stdin");
				}
				let key = read_key(&key)?;
				let token = read_token(&token)?;
				let payload = key.verify(&token)?;

				println!("{}", serde_json::to_string_pretty(&payload)?);
				Ok(None)
			}

			Command::Public { key, out } => {
				let private = read_key(&key)?;
				let public = private
					.public()
					.context("failed to derive public key (symmetric keys have no public key)")?;
				let out = out.unwrap_or_else(|| PathBuf::from("-"));
				let output = Output::create(&out, false)?;
				let input = if is_dash(&key) {
					same_file::Handle::stdin()?
				} else {
					same_file::Handle::from_path(&key)?
				};
				let aliases = output.handle.as_ref().is_some_and(|output| {
					output.as_file().metadata().is_ok_and(|meta| meta.is_file()) && output == &input
				});
				if aliases {
					anyhow::bail!("--out must not name the private key from --key");
				}
				output.write(&public)?;
				Ok(None)
			}

			other => Ok(Some(Self { command: other })),
		}
	}

	/// Run the requested command, writing the key, token, or payload to the chosen
	/// destination (stdout by default). `serve` runs until a platform shutdown signal.
	///
	/// `cli` holds the settings the command line gave, which `serve` layers over its file.
	pub async fn run(self, cli: &usage_rs::config::CliLayer) -> anyhow::Result<()> {
		let Some(this) = self.try_run_sync()? else {
			return Ok(());
		};
		match this.command {
			// A container runs `moq` as PID 1, where a signal without a handler is
			// dropped. Only `serve` races one: `sign` and `verify` block on stdin, so a
			// handler would swallow the signal that used to end them. The handlers are
			// installed before `serve` logs that it is listening.
			Command::Serve(serve) => {
				let mut signals = crate::Signals::new()?;
				tokio::select! {
					() = signals.recv() => {}
					res = serve.run(cli) => res?,
				}
			}
			Command::Sessions(filter) => filter.get("/sessions").await?,
			Command::Revalidate(filter) => filter.post("/sessions/revalidate").await?,
			_ => unreachable!("synchronous subcommands return in try_run_sync"),
		}

		Ok(())
	}
}

#[derive(usage_rs::Subcommands, Clone, Debug)]
enum Command {
	/// Generate a new signing key.
	///
	/// A random key ID is assigned unless --id is specified.
	/// Output is base64url-encoded JSON.
	Generate {
		/// The algorithm to use.
		#[usage(long, default = "HS256")]
		algorithm: Algorithm,

		/// The key ID. Randomly generated if not provided.
		#[usage(long)]
		id: Option<String>,

		/// Write the key to a file path. Use `-` for stdout.
		#[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		out: Option<PathBuf>,

		/// Write the key to a directory as {kid}.jwk.
		#[usage(long, conflicts = "--out", value_hint = usage_rs::ValueHint::DirPath)]
		out_dir: Option<PathBuf>,

		/// Write the public key to a file path (asymmetric algorithms only). Use `-` for stdout.
		#[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		public: Option<PathBuf>,

		/// Write the public key to a directory as {kid}.jwk (asymmetric algorithms only).
		#[usage(long, conflicts = "--public", value_hint = usage_rs::ValueHint::DirPath)]
		public_dir: Option<PathBuf>,

		/// Root path for the optional key scope. Only applied alongside --publish, --subscribe, --push, or --listen.
		#[usage(long, default = "")]
		root: String,

		/// Publish prefixes the key may grant (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		publish: Vec<Prefix>,

		/// Subscribe prefixes the key may grant (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		subscribe: Vec<Prefix>,

		/// Push prefixes the key may grant (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		push: Vec<Prefix>,

		/// Listen prefixes the key may grant (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		listen: Vec<Prefix>,
	},

	/// Sign a token, writing it to stdout.
	Sign {
		/// Path to the signing key file. Use `-` for stdin.
		#[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		key: PathBuf,

		/// The root path for the token.
		#[usage(long, default = "")]
		root: String,

		/// Prefixes the user can publish (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		publish: Vec<Prefix>,

		/// Prefixes the user can subscribe to (repeatable); each covers its path and everything beneath it, `""` everything.
		#[usage(long)]
		subscribe: Vec<Prefix>,

		/// Prefixes the user can push tracks to a listener at (repeatable); never implied by --publish.
		#[usage(long)]
		push: Vec<Prefix>,

		/// Prefixes the user can listen for pushed tracks at (repeatable); never implied by --subscribe.
		#[usage(long)]
		listen: Vec<Prefix>,

		/// Expiration time as a unix timestamp, instead of `--ttl` from now.
		#[usage(long, conflicts("--ttl", "--unbounded"))]
		expires: Option<UnixTimestamp>,

		/// How long the token lasts from now, written as its `exp`.
		#[usage(long, default = "1h", conflicts = "--unbounded")]
		ttl: moq_tokio::cli::Duration,

		/// Write no `exp`, so the token never expires.
		#[usage(long)]
		unbounded: bool,

		/// Issued-at time as a unix timestamp.
		#[usage(long)]
		issued: Option<UnixTimestamp>,

		/// The token ID, written as its `jti`, such as one you record to revoke it. None unless given.
		#[usage(long)]
		id: Option<String>,
	},

	/// Answer a relay's auth requests with keys, public rules, an mTLS grant, tiers, and session limits.
	Serve(Serve),

	/// List live sessions on a relay's internal listener.
	Sessions(SessionFilter),

	/// Ask a relay to re-check matching sessions now.
	Revalidate(SessionFilter),

	/// Verify a token, writing its verified claims to stdout as normalized JSON.
	Verify {
		/// Path to the key file. Use `-` for stdin (requires `--in` to be a file).
		#[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		key: PathBuf,

		/// Path to read the token from. Use `-` for stdin.
		#[usage(long = "in", default = "-", value_hint = usage_rs::ValueHint::FilePath)]
		token: PathBuf,
	},

	/// Derive and write the public half of a private key.
	Public {
		/// Path to the private key file. Use `-` for stdin.
		#[usage(long, value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		key: PathBuf,

		/// Write the public key to a file path. Use `-` for stdout.
		#[usage(long, default = "-", value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"))]
		out: Option<PathBuf>,
	},
}

/// Filter flags shared by `moq auth sessions` and `moq auth revalidate`.
#[derive(usage_rs::Args, Clone, Debug)]
#[usage(unknown_flags = "error", args_override_self = false)]
pub struct SessionFilter {
	/// The relay's internal listener, e.g. `http://127.0.0.1:9101`.
	#[usage(long)]
	internal_url: url::Url,

	/// Session id.
	#[usage(long)]
	id: Option<String>,

	/// A prefix covering the dialed path, e.g. `demo` for `demo` and every path beneath it.
	#[usage(long)]
	prefix: Option<String>,

	/// Peer IP or CIDR; the port is dropped.
	#[usage(long)]
	remote: Option<String>,

	/// How the session reached the relay: `quic`, `websocket`, `tcp`, ...
	#[usage(long)]
	transport: Option<String>,

	/// The relay's node name.
	#[usage(long)]
	node: Option<String>,

	/// The relay's local socket, exact including port.
	#[usage(long)]
	local: Option<String>,

	/// SNI or the host the client addressed.
	#[usage(long)]
	server_name: Option<String>,

	/// Negotiated application protocol.
	#[usage(long)]
	alpn: Option<String>,

	/// SETUP role: `publisher` or `subscriber`.
	#[usage(long)]
	role: Option<String>,

	/// Certificate SAN/CN/fingerprint.
	#[usage(long)]
	tls_name: Option<String>,

	/// Certificate SHA-256, hex.
	#[usage(long)]
	tls_fingerprint: Option<String>,

	/// Certificate issuer DN.
	#[usage(long)]
	tls_issuer: Option<String>,

	/// The peer identity an embedder's transport verified, exact.
	#[usage(long)]
	identity: Option<String>,
}

impl SessionFilter {
	fn query(&self) -> Vec<(&'static str, &str)> {
		let mut query = Vec::new();
		if let Some(value) = &self.id {
			query.push(("id", value.as_str()));
		}
		if let Some(value) = &self.prefix {
			query.push(("prefix", value.as_str()));
		}
		if let Some(value) = &self.remote {
			query.push(("remote", value.as_str()));
		}
		if let Some(value) = &self.transport {
			query.push(("transport", value.as_str()));
		}
		if let Some(value) = &self.node {
			query.push(("node", value.as_str()));
		}
		if let Some(value) = &self.local {
			query.push(("local", value.as_str()));
		}
		if let Some(value) = &self.server_name {
			query.push(("server_name", value.as_str()));
		}
		if let Some(value) = &self.alpn {
			query.push(("alpn", value.as_str()));
		}
		if let Some(value) = &self.role {
			query.push(("role", value.as_str()));
		}
		if let Some(value) = &self.tls_name {
			query.push(("tls.name", value.as_str()));
		}
		if let Some(value) = &self.tls_fingerprint {
			query.push(("tls.fingerprint", value.as_str()));
		}
		if let Some(value) = &self.tls_issuer {
			query.push(("tls.issuer", value.as_str()));
		}
		if let Some(value) = &self.identity {
			query.push(("identity", value.as_str()));
		}
		query
	}

	fn url(&self, path: &str) -> url::Url {
		let mut url = self.internal_url.clone();
		let base = url.path().trim_end_matches('/');
		url.set_path(&format!("{base}{path}"));
		// Appended to any filter already in `--internal-url`, never replacing it: the relay
		// refuses a field given twice, so a flag repeating one fails rather than widening.
		let query = self.query();
		if !query.is_empty() {
			url.query_pairs_mut().extend_pairs(query);
		}
		url
	}

	async fn get(&self, path: &str) -> anyhow::Result<()> {
		self.send(reqwest::Method::GET, path).await
	}

	async fn post(&self, path: &str) -> anyhow::Result<()> {
		self.send(reqwest::Method::POST, path).await
	}

	async fn send(&self, method: reqwest::Method, path: &str) -> anyhow::Result<()> {
		let response = reqwest::Client::new()
			.request(method, self.url(path))
			.send()
			.await
			.with_context(|| format!("failed to reach {}", self.internal_url))?;
		let status = response.status();
		let body = response.text().await.context("failed to read the reply")?;
		if !status.is_success() {
			anyhow::bail!("{status}: {body}");
		}
		match serde_json::from_str::<serde_json::Value>(&body) {
			Ok(value) => println!("{}", serde_json::to_string_pretty(&value)?),
			Err(_) => println!("{body}"),
		}
		Ok(())
	}
}

/// The reference auth server: the policy a relay used to hold, behind `--auth-url`.
///
/// Every flag also reads from the TOML `file` under its dotted setting key, such as
/// `mtls.publish` for `--mtls-publish`; a flag given on the command line wins. Only
/// the file can scope particular certificates, under `[mtls.certificates.<sha256>]`.
#[derive(usage_rs::Args, Clone, Debug, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields)]
pub struct Serve {
	/// A TOML file of settings, watched so a policy edit applies without a restart.
	#[usage(value_hint = usage_rs::ValueHint::FilePath, extensions("toml"))]
	#[serde(skip)]
	file: Option<PathBuf>,

	/// Where to answer: a socket address, or a `unix:///path` URL for a unix socket, the
	/// same URL a relay's `--auth-url` names it by.
	#[usage(long, default = "127.0.0.1:4440", setting = "listen")]
	listen: String,

	/// A file holding the secret every request must carry as its HTTP Basic password;
	/// relays send it from `--auth-url https://relay:<secret>@host/`. A non-loopback
	/// `--listen` address needs it.
	#[usage(long, value_hint = usage_rs::ValueHint::FilePath, setting = "listen_secret")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	listen_secret: Option<PathBuf>,

	/// The key file a `jwt` is verified against.
	#[usage(long, conflicts("--key-dir", "--key-set"), value_hint = usage_rs::ValueHint::FilePath, extensions("jwk", "json"), setting = "key")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	key: Option<PathBuf>,

	/// A directory of `{kid}.jwk` files, selected by the token's `kid`.
	#[usage(long, conflicts("--key", "--key-set"), value_hint = usage_rs::ValueHint::DirPath, setting = "key_dir")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	key_dir: Option<PathBuf>,

	/// A JWK Set file, selecting one verification key by the token's `kid`.
	#[usage(long, conflicts("--key", "--key-dir"), value_hint = usage_rs::ValueHint::FilePath, extensions("json", "jwks"), setting = "key_set")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	key_set: Option<PathBuf>,

	#[usage(flatten)]
	#[serde(default)]
	public: PublicRules,

	#[usage(flatten)]
	#[serde(default)]
	mtls: MtlsRules,

	/// The tier label stamped on every grant, handed to the relay's stats: `/`-joined
	/// segments of ASCII letters, digits, `.`, `_`, and `-`.
	#[usage(long, setting = "tier")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	tier: Option<String>,

	/// How often the relay re-checks each grant, at least 1s. Off by default; needs `--expires`.
	#[usage(long, setting = "revalidate")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	revalidate: Option<moq_tokio::cli::Duration>,

	/// How long a grant with no bound of its own lasts: anonymous sessions, tokens without `exp`, certificates without one. Off by default.
	#[usage(long, setting = "expires")]
	#[serde(default, skip_serializing_if = "Option::is_none")]
	expires: Option<moq_tokio::cli::Duration>,

	#[usage(flatten)]
	#[serde(default)]
	limits: SessionLimits,
}

/// What an anonymous session may do.
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
struct PublicRules {
	/// Prefixes an anonymous session may publish, rooted at `/` (repeatable); each covers its path and everything beneath it.
	#[usage(name = "public-publish", long = "public-publish", setting = "public.publish")]
	publish: Vec<Prefix>,

	/// Prefixes an anonymous session may subscribe to, rooted at `/` (repeatable).
	#[usage(name = "public-subscribe", long = "public-subscribe", setting = "public.subscribe")]
	subscribe: Vec<Prefix>,

	/// Where anonymous sessions may push tracks, rooted at `/` (repeatable).
	/// Relays 0.22.0 through 0.22.6 refuse grants with push or listen. Earlier relays ignore these fields.
	#[usage(name = "public-push", long = "public-push", setting = "public.push")]
	push: Vec<Prefix>,

	/// Where anonymous sessions may listen for pushed tracks, rooted at `/` (repeatable).
	/// Relays 0.22.0 through 0.22.6 refuse grants with push or listen. Earlier relays ignore these fields.
	#[usage(name = "public-listen", long = "public-listen", setting = "public.listen")]
	listen: Vec<Prefix>,
}

/// What a session presenting a verified certificate may do.
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
struct MtlsRules {
	/// Prefixes a session with a verified certificate may publish, rooted at `/` (repeatable).
	#[usage(name = "mtls-publish", long = "mtls-publish", setting = "mtls.publish")]
	publish: Vec<Prefix>,

	/// Prefixes a session with a verified certificate may subscribe to, rooted at `/` (repeatable).
	#[usage(name = "mtls-subscribe", long = "mtls-subscribe", setting = "mtls.subscribe")]
	subscribe: Vec<Prefix>,

	/// Where sessions with a verified certificate may push tracks, rooted at `/` (repeatable).
	/// Relays 0.22.0 through 0.22.6 refuse grants with push or listen. Earlier relays ignore these fields.
	#[usage(name = "mtls-push", long = "mtls-push", setting = "mtls.push")]
	push: Vec<Prefix>,

	/// Where sessions with a verified certificate may listen for pushed tracks, rooted at `/` (repeatable).
	/// Relays 0.22.0 through 0.22.6 refuse grants with push or listen. Earlier relays ignore these fields.
	#[usage(name = "mtls-listen", long = "mtls-listen", setting = "mtls.listen")]
	listen: Vec<Prefix>,

	/// Cluster link role (peer or upstream) for every verified certificate. Give devices that
	/// aren't relays their own rule with `link = "none"`. Push or listen rights alone admit only
	/// Kixel links on relays with Kixel tunnels enabled. Ordinary MoQ sessions need publish or subscribe.
	#[usage(
		name = "mtls-link",
		long = "mtls-link",
		choices("peer", "upstream"),
		setting = "mtls.link"
	)]
	#[serde(skip_serializing_if = "Option::is_none")]
	link: Option<moq_auth::Link>,

	/// Rules for particular certificates, keyed by the SHA-256 of a leaf or of a
	/// certificate it was issued under.
	#[usage(skip)]
	#[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
	certificates: std::collections::BTreeMap<moq_auth::serve::Fingerprint, moq_auth::serve::Rule>,
}

/// Caps on live sessions.
#[derive(usage_rs::Args, Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[usage(unknown_flags = "error", args_override_self = false)]
#[serde(deny_unknown_fields, default)]
struct SessionLimits {
	/// The most live sessions presenting one token. Needs `--revalidate`.
	#[usage(name = "limits-token", long = "limits-token", setting = "limits.token")]
	#[serde(skip_serializing_if = "Option::is_none")]
	token: Option<usize>,

	/// The most live sessions from one remote address. Needs `--revalidate`.
	#[usage(name = "limits-remote", long = "limits-remote", setting = "limits.remote")]
	#[serde(skip_serializing_if = "Option::is_none")]
	remote: Option<usize>,

	/// The released spelling of [`Self::token`].
	#[usage(name = "limit-token", long = "limit-token", hide = true)]
	#[serde(skip)]
	legacy_token: Option<usize>,

	/// The released spelling of [`Self::remote`].
	#[usage(name = "limit-remote", long = "limit-remote", hide = true)]
	#[serde(skip)]
	legacy_remote: Option<usize>,
}

impl SessionLimits {
	/// The released spellings in use, each paired with what replaced it.
	fn deprecated(&self) -> moq_tokio::cli::Deprecated {
		let mut found = moq_tokio::cli::Deprecated::default();
		if self.legacy_token.is_some() {
			found.flag("--limit-token", None, "--limits-token");
		}
		if self.legacy_remote.is_some() {
			found.flag("--limit-remote", None, "--limits-remote");
		}
		found
	}
}

/// Every setting `moq auth serve` merges from its file, declared for the merge's registry.
#[expect(
	dead_code,
	reason = "declares the settings for the usage registry; nothing reads the fields"
)]
#[derive(usage_rs::Config)]
struct ServeSettings {
	#[usage(cli("--listen"))]
	listen: Option<String>,
	#[usage(cli("--listen-secret"))]
	listen_secret: Option<String>,
	#[usage(cli("--key"))]
	key: Option<String>,
	#[usage(cli("--key-dir"))]
	key_dir: Option<String>,
	#[usage(cli("--key-set"))]
	key_set: Option<String>,
	#[usage(flatten)]
	public: PublicSettings,
	#[usage(flatten)]
	mtls: MtlsSettings,
	#[usage(cli("--tier"))]
	tier: Option<String>,
	#[usage(cli("--revalidate"))]
	revalidate: Option<String>,
	#[usage(cli("--expires"))]
	expires: Option<String>,
	#[usage(flatten)]
	limits: LimitSettings,
}

#[expect(
	dead_code,
	reason = "declares the settings for the usage registry; nothing reads the fields"
)]
#[derive(usage_rs::Config)]
#[usage(prefix = "public")]
struct PublicSettings {
	#[usage(cli("--public-publish"))]
	publish: Option<Vec<String>>,
	#[usage(cli("--public-subscribe"))]
	subscribe: Option<Vec<String>>,
	#[usage(cli("--public-push"))]
	push: Option<Vec<String>>,
	#[usage(cli("--public-listen"))]
	listen: Option<Vec<String>>,
}

#[expect(
	dead_code,
	reason = "declares the settings for the usage registry; nothing reads the fields"
)]
#[derive(usage_rs::Config)]
#[usage(prefix = "mtls")]
struct MtlsSettings {
	#[usage(cli("--mtls-publish"))]
	publish: Option<Vec<String>>,
	#[usage(cli("--mtls-subscribe"))]
	subscribe: Option<Vec<String>>,
	#[usage(cli("--mtls-push"))]
	push: Option<Vec<String>>,
	#[usage(cli("--mtls-listen"))]
	listen: Option<Vec<String>>,
	#[usage(cli("--mtls-link"))]
	link: Option<String>,
}

#[expect(
	dead_code,
	reason = "declares the settings for the usage registry; nothing reads the fields"
)]
#[derive(usage_rs::Config)]
#[usage(prefix = "limits")]
struct LimitSettings {
	#[usage(cli("--limits-token"))]
	token: Option<u64>,
	#[usage(cli("--limits-remote"))]
	remote: Option<u64>,
}

impl Serve {
	/// These flags over the settings in [`file`](Self::file), read from disk now.
	fn merged(&self, cli: &usage_rs::config::CliLayer, env: &usage_rs::config::EnvLayer) -> anyhow::Result<Self> {
		let deprecated = self.limits.deprecated();
		anyhow::ensure!(deprecated.is_empty(), "{deprecated}");
		let value = self
			.file
			.as_ref()
			.map(|path| {
				let text =
					std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
				toml::from_str::<toml::Value>(&text).with_context(|| format!("failed to parse {}", path.display()))
			})
			.transpose()?;
		let file = self
			.file
			.as_deref()
			.zip(value.as_ref())
			.map(|(path, value)| moq_tokio::cli::FileSource { path, value });
		let (mut merged, _) = moq_tokio::cli::Merge {
			registry: ServeSettings::SETTINGS_REGISTRY,
			cli,
			env,
			file,
		}
		.apply(self.clone())
		.map_err(|err| anyhow::anyhow!("{err}"))?;
		merged.file = self.file.clone();
		Ok(merged)
	}

	/// The policy these settings describe.
	fn policy(&self) -> anyhow::Result<Policy> {
		let revalidate = self.revalidate.map(std::time::Duration::from);
		let expires = self.expires.map(Into::into);
		if revalidate.is_some() && expires.is_none() {
			anyhow::bail!("--revalidate needs --expires, so a grant re-checked through an outage still has a bound");
		}
		// Only a re-check tells the session table a slot is still live; without one,
		// a relay that died without an `end` would hold its slots forever.
		if (self.limits.token.is_some() || self.limits.remote.is_some()) && revalidate.is_none() {
			anyhow::bail!(
				"--limits-token and --limits-remote need --revalidate, which ages out the slots of dead relays"
			);
		}
		let public = &self.public;
		let mtls = &self.mtls;
		// The parser refuses two key sources on the command line; a file can add another.
		let sources = [&self.key, &self.key_dir, &self.key_set];
		if sources.iter().filter(|source| source.is_some()).count() > 1 {
			anyhow::bail!("--key, --key-dir, and --key-set conflict; pick one");
		}

		let prefixes = |role: &[Prefix]| role.iter().cloned().collect::<moq_auth::Prefixes>();
		let mut policy = Policy::default();
		policy.keys = match (&self.key, &self.key_dir, &self.key_set) {
			(Some(key), _, _) => Some(Keys::File(key.clone())),
			(None, Some(dir), _) => Some(Keys::Dir(dir.clone())),
			(None, None, Some(set)) => Some(Keys::Set(set.clone())),
			(None, None, None) => None,
		};
		policy.public = Permissions::new(prefixes(&public.publish), prefixes(&public.subscribe))
			.with_push(prefixes(&public.push))
			.with_listen(prefixes(&public.listen));
		policy.mtls = Permissions::new(prefixes(&mtls.publish), prefixes(&mtls.subscribe))
			.with_push(prefixes(&mtls.push))
			.with_listen(prefixes(&mtls.listen));
		if mtls.link.is_some() && policy.mtls.is_empty() && mtls.certificates.is_empty() {
			anyhow::bail!(
				"--mtls-link needs --mtls-publish, --mtls-subscribe, --mtls-push, --mtls-listen, or a certificate rule"
			);
		}
		policy.mtls_link = mtls.link;
		policy.certificates = mtls.certificates.clone();
		policy.tier = self.tier.clone();
		policy.revalidate = revalidate;
		policy.expires = expires;
		policy.limits.token = self.limits.token;
		policy.limits.remote = self.limits.remote;
		Ok(policy)
	}

	/// Where to listen, refusing a non-loopback address without `--listen-secret`.
	fn listener(&self) -> anyhow::Result<Listen> {
		if self.listen.starts_with("unix:") {
			// Parsed as a relay parses its `--auth-url`, so one string names the socket on both sides.
			let path = url::Url::parse(&self.listen)
				.ok()
				.and_then(|url| url.to_file_path().ok())
				.with_context(|| format!("--listen expects unix:///absolute/path, got {}", self.listen))?;
			// A unix URL carries no userinfo for a client to send the secret from.
			if self.listen_secret.is_some() {
				anyhow::bail!(
					"--listen-secret guards a TCP listener; a unix socket is guarded by its file permissions"
				);
			}
			return Ok(Listen::Unix(path));
		}
		let addr: SocketAddr = self
			.listen
			.parse()
			.with_context(|| format!("--listen expects a socket address or unix:///path, got {}", self.listen))?;
		if !addr.ip().is_loopback() && self.listen_secret.is_none() {
			anyhow::bail!(
				"--listen {addr} is not a loopback address; pass --listen-secret, so only relays can record sessions and fill the session limits"
			);
		}
		Ok(Listen::Tcp(addr))
	}

	/// Re-read the file and answer with its policy, leaving `server` as it was when
	/// either is refused.
	fn apply(
		&self,
		server: &moq_auth::serve::Server,
		cli: &usage_rs::config::CliLayer,
		env: &usage_rs::config::EnvLayer,
	) -> anyhow::Result<Self> {
		let serve = self.merged(cli, env)?;
		server.update(serve.policy()?)?;
		Ok(serve)
	}

	/// The settings only a restart applies: the listener and its secret.
	fn restart_only(&self) -> (&str, Option<&PathBuf>) {
		(&self.listen, self.listen_secret.as_ref())
	}

	/// The secret in [`listen_secret`](Self::listen_secret), without its trailing newline.
	fn secret(&self) -> anyhow::Result<Option<String>> {
		let Some(path) = &self.listen_secret else {
			return Ok(None);
		};
		let text = std::fs::read_to_string(path).with_context(|| format!("failed to read {}", path.display()))?;
		let secret = text.trim_end_matches(['\r', '\n']);
		if secret.is_empty() {
			anyhow::bail!("--listen-secret {} is empty", path.display());
		}
		Ok(Some(secret.to_string()))
	}

	/// Reload `server`'s policy each time the file changes, keeping the last valid one
	/// when an edit does not parse or is refused. Never returns without a file.
	async fn reload(
		&self,
		running: &Self,
		server: &moq_auth::serve::Server,
		cli: &usage_rs::config::CliLayer,
	) -> anyhow::Result<()> {
		let Some(path) = &self.file else {
			return std::future::pending().await;
		};
		let mut watcher = moq_tokio::watch::Files::new(std::slice::from_ref(path))
			.with_context(|| format!("failed to watch {}", path.display()))?;
		let reload = |quiet: bool| match self.apply(server, cli, &usage_rs::config::EnvLayer::from_process()) {
			Ok(serve) if serve.restart_only() != running.restart_only() => tracing::error!(
				file = %path.display(),
				"reloaded the policy; listener changes take effect on restart"
			),
			Ok(_) if quiet => {}
			Ok(_) => tracing::info!(file = %path.display(), "reloaded the policy"),
			Err(err) => tracing::error!(file = %path.display(), "keeping the last valid policy: {err:#}"),
		};
		// An edit between the first read and the watch produced no event, so read once
		// more now that nothing further can be missed. Quiet on success, since it almost
		// always rereads what was just loaded.
		reload(true);
		loop {
			watcher.changed().await;
			reload(false);
		}
	}

	async fn run(self, cli: &usage_rs::config::CliLayer) -> anyhow::Result<()> {
		let serve = self.merged(cli, &usage_rs::config::EnvLayer::from_process())?;
		let listen = serve.listener()?;
		let mut server = moq_auth::serve::Server::new(serve.policy()?)?;
		if let Some(secret) = serve.secret()? {
			server = server.with_secret(secret)?;
		}
		let reload = self.reload(&serve, &server, cli);
		let auth = async {
			match listen {
				Listen::Tcp(addr) => {
					let listener = moq_tokio::bind::tcp(addr).with_context(|| format!("failed to bind {addr}"))?;
					// Log the bound address, so `--listen 127.0.0.1:0` reports the port the OS picked.
					let addr = listener.local_addr().context("failed to read the bound address")?;
					tracing::info!(%addr, "auth server listening");
					// A relay sends every client's admission from its own address.
					moq_relay::listener::Server::tcp(listener)
						.without_source_limit()
						.serve(server.router())
						.await?;
				}
				#[cfg(unix)]
				Listen::Unix(path) => {
					unlink_socket(&path)?;
					let listener = tokio::net::UnixListener::bind(&path)
						.with_context(|| format!("failed to bind {}", path.display()))?;
					tracing::info!(path = %path.display(), "auth server listening");
					let listener = listener.into_std().context("failed to serve the auth listener")?;
					moq_relay::listener::Server::unix(listener)
						.serve(server.router())
						.await?;
				}
				#[cfg(not(unix))]
				Listen::Unix(path) => anyhow::bail!("unix sockets are not supported here: {}", path.display()),
			}
			anyhow::Ok(())
		};
		tokio::select! {
			res = auth => res,
			res = reload => res,
		}
	}
}

#[derive(Debug)]
enum Listen {
	Tcp(SocketAddr),
	Unix(PathBuf),
}

/// Remove the socket file a previous run left at `path`, which would refuse the bind.
/// Anything that is not a socket stays put: a typo must not delete a file.
#[cfg(unix)]
fn unlink_socket(path: &std::path::Path) -> anyhow::Result<()> {
	use std::os::unix::fs::FileTypeExt;
	match std::fs::symlink_metadata(path) {
		Ok(meta) if meta.file_type().is_socket() => {
			std::fs::remove_file(path).with_context(|| format!("failed to remove the stale socket {}", path.display()))
		}
		Ok(_) => anyhow::bail!("{} exists and is not a socket; refusing to replace it", path.display()),
		Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
		Err(err) => Err(err).with_context(|| format!("failed to inspect {}", path.display())),
	}
}

fn is_dash(path: &std::path::Path) -> bool {
	path == std::path::Path::new("-")
}

/// A destination for a key, opened without truncating anything so it can be compared first.
struct Output {
	/// The file, or `None` for stdout.
	handle: Option<same_file::Handle>,
	/// Whether this run created the file, so a refusal can remove it again.
	created: bool,
	/// Whether it holds a private key, so it is kept owner-only.
	secret: bool,
}

impl Output {
	/// Open `path` for a key, or stdout for `-`, creating a missing file owner-only when `secret`.
	fn create(path: &std::path::Path, secret: bool) -> anyhow::Result<Self> {
		if is_dash(path) {
			return Ok(Self {
				handle: None,
				created: false,
				secret,
			});
		}
		// Without following a symlink, so a refusal never removes one the operator made.
		let created = std::fs::symlink_metadata(path).is_err();
		let mut options = std::fs::OpenOptions::new();
		options.write(true).create(true).truncate(false);
		// Owner-only from the start: chmod before the write would not revoke a descriptor another
		// user opened in between.
		#[cfg(unix)]
		if secret {
			use std::os::unix::fs::OpenOptionsExt;
			options.mode(0o600);
		}
		let file = options
			.open(path)
			.with_context(|| format!("failed to create {}", path.display()))?;
		Ok(Self {
			handle: Some(same_file::Handle::from_file(file)?),
			created,
			secret,
		})
	}

	/// Replace the contents with `key`, or print it for stdout.
	fn write(&self, key: &moq_auth::Key) -> anyhow::Result<()> {
		let encoded = key.to_base64()?;
		let Some(handle) = &self.handle else {
			println!("{encoded}");
			return Ok(());
		};
		let mut file = handle.as_file();
		// A pipe or FIFO (`--public /dev/stdout | cmd`) keeps nothing to tighten or truncate, and
		// truncating one fails.
		if file.metadata()?.is_file() {
			// The open's mode only applies to a new file; tighten an existing one before the write.
			// Windows has no mode bits; the file inherits the directory's ACL.
			#[cfg(unix)]
			if self.secret {
				use std::os::unix::fs::PermissionsExt;
				file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
			}
			file.set_len(0)?;
		}
		#[cfg(not(unix))]
		let _ = self.secret;
		io::Write::write_all(&mut file, encoded.as_bytes()).context("failed to write key")
	}

	/// Whether both are stdout, or both are one file however it was named, stdout included.
	fn is(&self, other: &Self) -> anyhow::Result<bool> {
		Ok(match (&self.handle, &other.handle) {
			(None, None) => true,
			(Some(a), Some(b)) => a == b,
			(Some(file), None) | (None, Some(file)) => *file == same_file::Handle::stdout()?,
		})
	}
}

fn read_key(path: &std::path::Path) -> anyhow::Result<moq_auth::Key> {
	if is_dash(path) {
		let contents = io::read_to_string(io::stdin())?;
		contents.parse().context("failed to parse key from stdin")
	} else {
		moq_auth::Key::from_file(path).with_context(|| format!("failed to read key from {}", path.display()))
	}
}

fn read_token(path: &std::path::Path) -> anyhow::Result<String> {
	let raw = if is_dash(path) {
		io::read_to_string(io::stdin())?
	} else {
		std::fs::read_to_string(path).with_context(|| format!("failed to read token from {}", path.display()))?
	};
	Ok(raw.trim().to_string())
}

#[derive(Clone, Copy, Debug)]
struct UnixTimestamp(kio::clock::Wall);

impl From<UnixTimestamp> for kio::clock::Wall {
	fn from(value: UnixTimestamp) -> Self {
		value.0
	}
}

impl std::str::FromStr for UnixTimestamp {
	type Err = anyhow::Error;

	fn from_str(s: &str) -> Result<Self, Self::Err> {
		let timestamp = s.parse::<i64>().context("expected unix timestamp")?;
		let timestamp = timestamp.try_into().context("timestamp out of range")?;
		// Past 2554 saturates, like a decoded token time.
		Ok(Self(
			kio::clock::Wall::UNIX_EPOCH.saturating_add(std::time::Duration::from_secs(timestamp)),
		))
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	/// Drive the same Usage grammar the binary exposes, rather than building
	/// `Command` directly, so the flags stay part of what's under test.
	async fn run(args: &[&str]) -> anyhow::Result<()> {
		// `main` installs rind's provider before any subcommand, and reqwest reads it.
		moq_tokio::crypto::install_default();
		let mut cli =
			crate::args::Invocation::try_parse_from(args.iter().copied()).map_err(|err| anyhow::anyhow!("{err}"))?;
		match cli.stages.remove(0) {
			crate::args::Command::Auth(auth) => auth.run(&cli.settings).await,
			other => anyhow::bail!("parsed something other than `moq auth`: {}", other.name()),
		}
	}

	/// `moq auth serve` with `args`, merged over its file the way `run` merges it, without
	/// the process environment.
	fn merged(args: &[&str]) -> anyhow::Result<(Serve, usage_rs::config::CliLayer)> {
		let (serve, settings) = parsed(args);
		let merged = serve.merged(&settings, &usage_rs::config::EnvLayer::new([]))?;
		Ok((merged, settings))
	}

	/// `moq auth serve` with `args` as the command line gave them, and the settings it gave.
	fn parsed(args: &[&str]) -> (Serve, usage_rs::config::CliLayer) {
		let mut cli = crate::args::Invocation::try_parse_from(args.iter().copied()).unwrap();
		let crate::args::Command::Auth(Args {
			command: Command::Serve(serve),
		}) = cli.stages.remove(0)
		else {
			panic!("expected serve");
		};
		(serve, cli.settings)
	}

	fn parse(args: &[&str]) -> anyhow::Result<Args> {
		let mut cli =
			crate::args::Invocation::try_parse_from(args.iter().copied()).map_err(|err| anyhow::anyhow!("{err}"))?;
		match cli.stages.remove(0) {
			crate::args::Command::Auth(auth) => Ok(auth),
			other => anyhow::bail!("parsed something other than `moq auth`: {}", other.name()),
		}
	}

	fn serve(args: &[&str]) -> Serve {
		match parse(args).unwrap().command {
			Command::Serve(serve) => serve,
			other => panic!("expected serve, got {other:?}"),
		}
	}

	#[test]
	fn listen_secret_reads_one_line() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("secret");
		let secret = |text: &str| {
			std::fs::write(&path, text).unwrap();
			serve(&["moq", "auth", "serve", "--listen-secret", path.to_str().unwrap()]).secret()
		};
		assert_eq!(secret("hunter2\n").unwrap().as_deref(), Some("hunter2"));
		assert!(secret("\n").unwrap_err().to_string().contains("empty"));
		assert_eq!(serve(&["moq", "auth", "serve"]).secret().unwrap(), None);
	}

	#[test]
	fn sign_writes_an_hour_of_exp_by_default() {
		let Command::Sign { ttl, unbounded, .. } = parse(&["moq", "auth", "sign", "--key", "k.jwk"]).unwrap().command
		else {
			panic!("expected sign");
		};
		assert_eq!(std::time::Duration::from(ttl), std::time::Duration::from_secs(3600));
		assert!(!unbounded);
		for args in [
			&["--unbounded", "--ttl", "1d"][..],
			&["--unbounded", "--expires", "1"],
			&["--ttl", "1d", "--expires", "1"],
		] {
			let argv: Vec<&str> = ["moq", "auth", "sign", "--key", "k.jwk"]
				.iter()
				.chain(args)
				.copied()
				.collect();
			assert!(parse(&argv).is_err(), "{args:?} must conflict");
		}
	}

	#[test]
	fn verification_key_sources_conflict_in_the_parser() {
		let flags = ["--key", "--key-dir", "--key-set"];
		for first in flags {
			assert!(parse(&["moq", "auth", "serve", first, "unused"]).is_ok());
			for second in flags {
				if first == second {
					continue;
				}
				let err = parse(&["moq", "auth", "serve", first, "unused", second, "unused"])
					.expect_err("key sources must conflict before loading files");
				assert!(
					err.to_string().contains(first) && err.to_string().contains(second),
					"{err}"
				);
			}
		}
	}

	/// The released `--limit-*` spellings name their `--limits-*` replacement instead of
	/// starting a server without the limits.
	#[test]
	fn released_limit_flags_name_their_replacement() {
		for (old, new) in [
			("--limit-token", "--limits-token"),
			("--limit-remote", "--limits-remote"),
		] {
			let Err(err) = merged(&["moq", "auth", "serve", old, "3"]) else {
				panic!("{old} must not start a server");
			};
			assert!(err.to_string().contains(&format!("{old} -> {new}")), "{err}");
		}
	}

	#[cfg(unix)]
	#[test]
	fn a_non_utf8_path_merges_without_a_file() {
		use std::os::unix::ffi::OsStrExt;
		let (mut serve, settings) = parsed(&["moq", "auth", "serve", "--key", "unused"]);
		let key = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/keys/\xff.jwk"));
		serve.key = Some(key.clone());
		let merged = serve.merged(&settings, &usage_rs::config::EnvLayer::new([])).unwrap();
		assert_eq!(merged.key, Some(key));
	}

	#[test]
	fn serve_refuses_a_public_bind_without_a_secret() {
		// Public, anyone could record sessions under a victim's address.
		let err = serve(&["moq", "auth", "serve", "--listen", "0.0.0.0:4440"])
			.listener()
			.unwrap_err();
		assert!(err.to_string().contains("--listen-secret"), "{err}");
		assert!(matches!(
			serve(&[
				"moq",
				"auth",
				"serve",
				"--listen",
				"0.0.0.0:4440",
				"--listen-secret",
				"secret.txt"
			])
			.listener(),
			Ok(Listen::Tcp(_))
		));
		assert!(
			matches!(serve(&["moq", "auth", "serve"]).listener(), Ok(Listen::Tcp(addr)) if addr.ip().is_loopback())
		);
		// A Windows file URL needs a drive letter, so only unix paths resolve these.
		#[cfg(unix)]
		{
			assert!(matches!(
				serve(&["moq", "auth", "serve", "--listen", "unix:///run/moq-auth.sock"]).listener(),
				Ok(Listen::Unix(path)) if path == std::path::Path::new("/run/moq-auth.sock")
			));
			// The released spelling is the same URL.
			assert!(matches!(
				serve(&["moq", "auth", "serve", "--listen", "unix:/run/moq-auth.sock"]).listener(),
				Ok(Listen::Unix(path)) if path == std::path::Path::new("/run/moq-auth.sock")
			));
			let err = serve(&[
				"moq",
				"auth",
				"serve",
				"--listen",
				"unix:///run/moq-auth.sock",
				"--listen-secret",
				"secret.txt",
			])
			.listener()
			.unwrap_err();
			assert!(err.to_string().contains("unix socket"), "{err}");
		}
		// A relay could not reach a relative path or a host, so neither listens.
		for listen in ["unix:moq-auth.sock", "unix://host/moq-auth.sock"] {
			let err = serve(&["moq", "auth", "serve", "--listen", listen])
				.listener()
				.unwrap_err();
			assert!(err.to_string().contains("unix:///absolute/path"), "{listen}: {err}");
		}
		assert!(
			serve(&["moq", "auth", "serve", "--listen", "nowhere"])
				.listener()
				.is_err()
		);
	}

	#[test]
	fn serve_flags_become_the_policy() {
		let policy = serve(&[
			"moq",
			"auth",
			"serve",
			"--key-dir",
			"/keys",
			"--public-subscribe",
			"anon",
			"--mtls-publish",
			"",
			"--mtls-subscribe",
			"",
			"--mtls-link",
			"upstream",
			"--tier",
			"internal",
			"--revalidate",
			"30s",
			"--expires",
			"2h",
			"--limits-token",
			"3",
			"--limits-remote",
			"8",
		])
		.policy()
		.unwrap();
		assert!(matches!(&policy.keys, Some(Keys::Dir(dir)) if dir == std::path::Path::new("/keys")));
		assert_eq!(policy.public.subscribe, ["anon".parse().unwrap()].into_iter().collect());
		assert!(policy.public.publish.is_empty());
		assert_eq!(policy.mtls.publish, ["".parse().unwrap()].into_iter().collect());
		assert_eq!(policy.mtls_link, Some(moq_auth::Link::Upstream));
		assert_eq!(policy.tier.as_deref(), Some("internal"));
		assert_eq!(policy.revalidate, Some(std::time::Duration::from_secs(30)));
		assert_eq!(policy.expires, Some(std::time::Duration::from_secs(7200)));
		assert_eq!(policy.limits.token, Some(3));
		assert_eq!(policy.limits.remote, Some(8));

		let set = serve(&["moq", "auth", "serve", "--key-set", "/keys.jwks"])
			.policy()
			.unwrap();
		assert!(matches!(&set.keys, Some(Keys::Set(path)) if path == std::path::Path::new("/keys.jwks")));
		assert!(parse(&["moq", "auth", "serve", "--key", "/key.jwk", "--key-set", "/keys.jwks"]).is_err());

		// Nothing configured is a server that refuses everyone, and like 0.14, never
		// re-checks or closes a session on its own.
		let bare = serve(&["moq", "auth", "serve"]).policy().unwrap();
		assert!(bare.keys.is_none());
		assert!(bare.public.is_empty() && bare.mtls.is_empty());
		assert_eq!(bare.mtls_link, None);
		assert_eq!(bare.revalidate, None);
		assert_eq!(bare.expires, None);

		for (args, needs) in [
			// The contract refuses a cadence without a bound.
			(&["--revalidate", "1m"][..], "--revalidate needs --expires"),
			// Only a re-check keeps a slot alive.
			(&["--limits-token", "3"], "need --revalidate"),
			(&["--limits-remote", "3", "--expires", "1h"], "need --revalidate"),
		] {
			let argv: Vec<&str> = ["moq", "auth", "serve"].iter().chain(args).copied().collect();
			let err = serve(&argv).policy().unwrap_err().to_string();
			assert!(err.contains(needs), "{args:?}: {err}");
		}

		let expiring = serve(&["moq", "auth", "serve", "--expires", "1h"]).policy().unwrap();
		assert_eq!(expiring.revalidate, None);

		// The server refuses a cadence the grant can't write, so the flag needs no check of its own.
		let args = ["moq", "auth", "serve", "--revalidate", "999ms", "--expires", "1h"];
		let short = serve(&args).policy().unwrap();
		assert!(matches!(
			moq_auth::serve::Server::new(short),
			Err(moq_auth::Error::ShortRevalidate)
		));
	}

	#[test]
	fn mtls_link_needs_a_grant_or_a_certificate_rule() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("auth.toml");
		let from_file = |name: &str, grants: &str| {
			std::fs::write(&file, format!("[mtls]\nlink = \"{name}\"\n{grants}")).unwrap();
			merged(&["moq", "auth", "serve", file.to_str().unwrap()])
				.unwrap()
				.0
				.policy()
		};
		for (name, link) in [("peer", moq_auth::Link::Peer), ("upstream", moq_auth::Link::Upstream)] {
			let args = ["moq", "auth", "serve", "--mtls-link", name];
			for bare in [serve(&args).policy(), from_file(name, "")] {
				assert_eq!(
					bare.unwrap_err().to_string(),
					"--mtls-link needs --mtls-publish, --mtls-subscribe, --mtls-push, --mtls-listen, or a certificate rule"
				);
			}
			for (flags, toml) in [
				(&["--mtls-push", "out"][..], "push = [\"out\"]"),
				(&["--mtls-listen", "in"], "listen = [\"in\"]"),
				(
					&["--mtls-push", "out", "--mtls-listen", "in"],
					"push = [\"out\"]\nlisten = [\"in\"]",
				),
			] {
				let policy = serve(&[&args[..], flags].concat()).policy().unwrap();
				assert_eq!(policy.mtls_link, Some(link));
				assert!(policy.mtls.publish.is_empty() && policy.mtls.subscribe.is_empty());
				assert_eq!(!policy.mtls.push.is_empty(), flags.contains(&"--mtls-push"));
				assert_eq!(!policy.mtls.listen.is_empty(), flags.contains(&"--mtls-listen"));
				let file = from_file(name, toml).unwrap();
				assert_eq!(file.mtls_link, Some(link));
				assert_eq!(file.mtls, policy.mtls);
			}
			let rule = format!("[mtls.certificates.{}]\nlisten = [\"in\"]", "ab".repeat(32));
			let scoped = from_file(name, &rule).unwrap();
			assert!(scoped.mtls.is_empty());
			assert_eq!(scoped.mtls_link, Some(link));
		}
	}

	#[test]
	fn the_settings_registry_matches_the_flags() {
		let drift =
			ServeSettings::SETTINGS_REGISTRY.drift(<Serve as usage_rs::argv::spec::CommandArgs>::SETTINGS_BINDINGS);
		assert!(drift.is_empty(), "{drift:#?}");
	}

	#[tokio::test]
	async fn push_and_listen_flags_replace_file_grants_and_respect_certificate_rules() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("auth.toml");
		let inherited = "ab".repeat(32);
		let scoped = "3f".repeat(32);
		let revoked = "9c".repeat(32);
		std::fs::write(
			&file,
			format!(
				r#"
[public]
push = ["public-out"]
listen = ["public-in"]

[mtls]
push = ["cert-out"]
listen = ["cert-in"]
link = "peer"

[mtls.certificates.{inherited}]
subscribe = ["news"]

[mtls.certificates.{scoped}]
publish = ["affiliate"]
push = []
listen = []
link = "none"

[mtls.certificates.{revoked}]
publish = []
subscribe = []
push = []
listen = []
"#
			),
		)
		.unwrap();
		let path = file.to_str().unwrap();
		let anonymous = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
		let certificate = |leaf: &str| {
			let mut request = anonymous.clone();
			request.tls = Some(moq_auth::Peer::new("client", leaf));
			request
		};
		let prefixes = |paths: &[&str]| {
			paths
				.iter()
				.map(|path| path.parse::<Prefix>().unwrap())
				.collect::<moq_auth::Prefixes>()
		};

		let (settings, _) = merged(&["moq", "auth", "serve", path]).unwrap();
		let policy = settings.policy().unwrap();
		let public = policy.decide(&anonymous).await.unwrap();
		assert_eq!(public.push, prefixes(&["public-out"]));
		assert_eq!(public.listen, prefixes(&["public-in"]));
		let mtls = policy.decide(&certificate(&inherited)).await.unwrap();
		assert_eq!(mtls.push, prefixes(&["cert-out"]));
		assert_eq!(mtls.listen, prefixes(&["cert-in"]));

		let (settings, _) = merged(&[
			"moq",
			"auth",
			"serve",
			path,
			"--public-push",
			"a",
			"--public-push",
			"b",
			"--public-listen",
			"c",
			"--mtls-push",
			"d",
			"--mtls-listen",
			"e",
			"--mtls-listen",
			"f",
		])
		.unwrap();
		let policy = settings.policy().unwrap();
		let public = policy.decide(&anonymous).await.unwrap();
		assert_eq!(public.push, prefixes(&["a", "b"]));
		assert_eq!(public.listen, prefixes(&["c"]));
		let mtls = policy.decide(&certificate(&inherited)).await.unwrap();
		assert_eq!(mtls.subscribe.path, prefixes(&["news"]));
		assert_eq!(mtls.push, prefixes(&["d"]));
		assert_eq!(mtls.listen, prefixes(&["e", "f"]));

		let affiliate = policy.decide(&certificate(&scoped)).await.unwrap();
		assert_eq!(affiliate.publish.path, prefixes(&["affiliate"]));
		assert!(affiliate.push.is_empty() && affiliate.listen.is_empty());
		assert!(policy.decide(&certificate(&revoked)).await.is_err());
	}

	/// The file holds every setting and the certificate rules; a flag beats the file,
	/// and a file key the server does not know is refused.
	#[test]
	fn the_file_merges_under_the_flags() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("auth.toml");
		let leaf = "ab".repeat(32);
		std::fs::write(
			&file,
			format!(
				r#"
listen = "0.0.0.0:4440"
listen_secret = "/etc/moq/auth.secret"
tier = "from-file"
revalidate = "30s"
expires = "2h"

[mtls]
subscribe = [""]
link = "peer"

[mtls.certificates.{leaf}]
publish = {{ path = ["alice"], rate = 1000000 }}
link = "none"
"#
			),
		)
		.unwrap();
		let path = file.to_str().unwrap();

		let (serve, _) = merged(&["moq", "auth", "serve", path, "--tier", "from-flag"]).unwrap();
		assert!(matches!(serve.listener(), Ok(Listen::Tcp(addr)) if !addr.ip().is_loopback()));
		assert_eq!(
			serve.listen_secret.as_deref(),
			Some(std::path::Path::new("/etc/moq/auth.secret"))
		);
		let policy = serve.policy().unwrap();
		assert_eq!(policy.tier.as_deref(), Some("from-flag"));
		assert_eq!(policy.revalidate, Some(std::time::Duration::from_secs(30)));
		assert_eq!(policy.mtls.subscribe, ["".parse().unwrap()].into_iter().collect());
		assert_eq!(policy.mtls_link, Some(moq_auth::Link::Peer));
		let rule = &policy.certificates[&leaf.parse().unwrap()];
		let publish = rule.publish.as_ref().expect("the rule names publish");
		assert_eq!(publish.path, ["alice".parse().unwrap()].into_iter().collect());
		assert_eq!(publish.rate, moq_auth::Rate::from_bps(1_000_000).ok());
		assert_eq!(rule.subscribe, None);
		assert_eq!(rule.link, Some(moq_auth::serve::RuleLink::None));

		// A flag replaces the file's list rather than adding to it.
		let (serve, _) = merged(&["moq", "auth", "serve", path, "--mtls-subscribe", "room"]).unwrap();
		assert_eq!(serve.mtls.subscribe, vec!["room".parse::<Prefix>().unwrap()]);

		for (body, needs) in [
			("lisen = \"127.0.0.1:1\"", "lisen"),
			("[mtls.certificates.nothex]\npublish = [\"\"]", "SHA-256"),
			(&format!("[mtls.certificates.{leaf}]\npublsh = [\"\"]"), "publsh"),
			(&format!("[mtls.certificates.{leaf}]\nlink = \"sideways\""), "sideways"),
		] {
			std::fs::write(&file, body).unwrap();
			let err = format!("{:#}", merged(&["moq", "auth", "serve", path]).err().unwrap());
			assert!(err.contains(needs), "{body}: {err}");
		}

		std::fs::write(
			&file,
			format!("key_set = \"/keys.jwks\"\n[mtls.certificates.{leaf}]\npublish = [\"alice\"]"),
		)
		.unwrap();
		let (serve, _) = merged(&["moq", "auth", "serve", path, "--key", "/key.jwk"]).unwrap();
		let err = serve.policy().unwrap_err().to_string();
		assert!(err.contains("conflict"), "{err}");
		let (serve, _) = merged(&["moq", "auth", "serve", path]).unwrap();
		// The literal `alice` names one broadcast, so the rule is valid.
		serve.policy().unwrap();
	}

	/// A file edit narrows or revokes at the next re-check, and an edit that does not
	/// load leaves the last valid policy answering.
	#[tokio::test]
	async fn an_edit_reloads_the_policy_and_a_bad_one_keeps_the_last() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("auth.toml");
		let leaf = "ab".repeat(32);
		let write = |body: &str| std::fs::write(&file, body).unwrap();
		write(&format!("[mtls.certificates.{leaf}]\npublish = [\"\"]"));
		// Reloads start from the command line, never from a merge that already holds the file.
		let (serve, cli) = parsed(&["moq", "auth", "serve", file.to_str().unwrap()]);
		let env = usage_rs::config::EnvLayer::new([]);
		let server = moq_auth::serve::Server::new(serve.merged(&cli, &env).unwrap().policy().unwrap()).unwrap();

		let mut session = moq_auth::Request::new("relay", moq_auth::Transport::Quic, "/");
		session.tls = Some({
			let mut peer = moq_auth::Peer::new("alice", leaf.clone());
			peer.chain = vec![leaf.clone()];
			peer.issuer = "CN=affiliates".into();
			peer
		});
		let publish = |grant: Option<moq_auth::Grant>| grant.unwrap().publish.path;
		assert_eq!(
			publish(server.answer(&session).await.unwrap()),
			["".parse().unwrap()].into_iter().collect()
		);

		session.event = moq_auth::Event::Revalidate { auth: None };
		write(&format!("[mtls.certificates.{leaf}]\npublish = [\"alice\"]"));
		serve.apply(&server, &cli, &env).unwrap();
		let narrowed = ["alice".parse().unwrap()].into_iter().collect();
		assert_eq!(publish(server.answer(&session).await.unwrap()), narrowed);

		for broken in [
			format!("[mtls.certificates.{leaf}]\npublish = [\"alice\""),
			format!("[mtls.certificates.{leaf}]\npublish = [\"alice\"]\ntier = \"not a tier\""),
			"revalidate = \"1m\"".to_string(),
		] {
			write(&broken);
			assert!(serve.apply(&server, &cli, &env).is_err(), "{broken}");
			assert_eq!(publish(server.answer(&session).await.unwrap()), narrowed, "{broken}");
		}

		write("");
		serve.apply(&server, &cli, &env).unwrap();
		assert!(server.answer(&session).await.is_err(), "deleting the rule revokes it");

		let defaults = "[mtls]\nlink = \"peer\"\npush = [\"out\"]\nlisten = [\"in\"]";
		write(defaults);
		serve.apply(&server, &cli, &env).unwrap();
		let granted = server.answer(&session).await.unwrap().unwrap();
		assert_eq!(granted.link, Some(moq_auth::Link::Peer));
		assert!(!granted.push.is_empty() && !granted.listen.is_empty());

		write("[mtls]\nlink = \"peer\"");
		assert!(serve.apply(&server, &cli, &env).is_err());
		assert_eq!(server.answer(&session).await.unwrap().unwrap(), granted);

		write(&format!(
			"{defaults}\n[mtls.certificates.{leaf}]\npush = []\nlisten = []"
		));
		serve.apply(&server, &cli, &env).unwrap();
		assert!(server.answer(&session).await.is_err());

		write("[mtls]");
		serve.apply(&server, &cli, &env).unwrap();
		assert!(server.answer(&session).await.is_err());
	}

	/// A rule is a prefix, covering its path and everything beneath it.
	#[test]
	fn serve_accepts_prefix_rules() {
		for (flag, rule) in [
			("--public-publish", "anon"),
			("--public-subscribe", "event/cam1.hang"),
			("--mtls-publish", ""),
			("--mtls-subscribe", "origin"),
		] {
			serve(&["moq", "auth", "serve", flag, rule]).policy().unwrap();
		}
		let policy = serve(&["moq", "auth", "serve", "--public-publish", "anon"])
			.policy()
			.unwrap();
		assert_eq!(
			policy.public.publish,
			["anon".parse::<Prefix>().unwrap()].into_iter().collect()
		);
	}

	/// A wildcard rule is refused where it is parsed, naming the prefix to write instead.
	#[test]
	fn serve_refuses_a_wildcard_rule() {
		for flag in ["--mtls-push", "--mtls-listen"] {
			let err = parse(&["moq", "auth", "serve", "--mtls-link", "peer", flag, "inbox/**"]).unwrap_err();
			assert!(format!("{err:#}").contains("wildcard"), "{flag}: {err:#}");
		}
		for rule in ["anon/**", "**", "*", "*/chat", "cam-*.hang"] {
			let err = parse(&["moq", "auth", "serve", "--public-publish", rule]).unwrap_err();
			assert!(format!("{err:#}").contains("wildcard"), "{rule}: {err:#}");
		}
		let err = parse(&["moq", "auth", "serve", "--public-publish", "anon/**"]).unwrap_err();
		assert!(format!("{err:#}").contains("`anon` covers `anon`"), "{err:#}");
	}

	#[cfg(unix)]
	#[test]
	fn unlink_socket_leaves_anything_but_a_socket_alone() {
		let dir = tempfile::tempdir().unwrap();

		let file = dir.path().join("config");
		std::fs::write(&file, "keep me").unwrap();
		let err = unlink_socket(&file).unwrap_err();
		assert!(err.to_string().contains("not a socket"), "{err}");
		assert_eq!(std::fs::read_to_string(&file).unwrap(), "keep me");

		unlink_socket(&dir.path().join("missing")).unwrap();

		let stale = dir.path().join("auth.sock");
		drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
		unlink_socket(&stale).unwrap();
		assert!(!stale.exists());
	}

	#[tokio::test(start_paused = true)]
	async fn generate_writes_a_usable_keypair() {
		let dir = tempfile::tempdir().unwrap();
		let private = dir.path().join("private.jwk");
		let public = dir.path().join("public.jwk");

		run(&[
			"moq",
			"auth",
			"generate",
			// ES256 rather than an RSA algorithm: keygen dominates this test's runtime.
			"--algorithm",
			"ES256",
			"--out",
			private.to_str().unwrap(),
			"--public",
			public.to_str().unwrap(),
		])
		.await
		.unwrap();

		// Sign through the CLI grammar rather than the library, so the value parsers
		// behind --expires / --issued are covered too.
		run(&[
			"moq",
			"auth",
			"sign",
			"--key",
			private.to_str().unwrap(),
			"--root",
			"demo",
			"--publish",
			"alice",
			"--issued",
			"1700000000",
			"--expires",
			"4102444800",
		])
		.await
		.unwrap();

		// What the relay actually does with these two files: the public half has to
		// verify what the private half signed. `sign` only prints to stdout, so the
		// token itself comes from the library.
		let token = moq_auth::Key::from_file(&private)
			.unwrap()
			.sign(
				&moq_auth::Claims::default()
					.with_root("demo")
					.with_publish(["alice".parse().unwrap()]),
			)
			.unwrap();
		let path = dir.path().join("alice.jwt");
		std::fs::write(&path, &token).unwrap();

		run(&[
			"moq",
			"auth",
			"verify",
			"--key",
			public.to_str().unwrap(),
			"--in",
			path.to_str().unwrap(),
		])
		.await
		.unwrap();
	}

	/// `--push` or `--listen` alone scopes a key, which then signs exactly that role.
	#[tokio::test(start_paused = true)]
	async fn push_and_listen_scope_a_key_and_its_tokens() {
		for role in ["--push", "--listen"] {
			let dir = tempfile::tempdir().unwrap();
			let path = dir.path().join("private.jwk");
			let key = path.to_str().unwrap();
			run(&["moq", "auth", "generate", "--out", key, "--root", "demo", role, "inbox"])
				.await
				.unwrap();
			let inbox = || moq_auth::Prefixes::from("inbox".parse::<Prefix>().unwrap());
			let scope = moq_auth::Scope::default();
			let mut scope = match role {
				"--push" => scope.with_push(inbox()),
				_ => scope.with_listen(inbox()),
			};
			scope.root = "demo".into();
			assert_eq!(moq_auth::Key::from_file(&path).unwrap().scope, Some(scope));

			for (flag, signs) in [
				(role, true),
				("--publish", false),
				("--subscribe", false),
				(if role == "--push" { "--listen" } else { "--push" }, false),
			] {
				let signed = run(&["moq", "auth", "sign", "--key", key, "--root", "demo/inbox", flag, "a"]).await;
				assert_eq!(signed.is_ok(), signs, "{flag} under {role}");
			}
		}
	}

	#[tokio::test]
	async fn generate_to_a_directory_names_the_file_after_the_kid() {
		let dir = tempfile::tempdir().unwrap();

		run(&["moq", "auth", "generate", "--out-dir", dir.path().to_str().unwrap()])
			.await
			.unwrap();

		let written: Vec<_> = std::fs::read_dir(dir.path())
			.unwrap()
			.map(|e| e.unwrap().path())
			.collect();
		assert_eq!(written.len(), 1, "expected exactly one key, got {written:?}");
		let key = moq_auth::Key::from_file(&written[0]).unwrap();
		let kid = key.kid.as_ref().expect("generate assigns a kid");
		assert_eq!(written[0].file_name().unwrap().to_str().unwrap(), format!("{kid}.jwk"));
	}

	#[tokio::test(start_paused = true)]
	async fn public_derives_a_verification_key_and_refuses_aliasing() {
		let dir = tempfile::tempdir().unwrap();
		let private = dir.path().join("private.jwk");
		let public = dir.path().join("public.jwk");

		run(&[
			"moq",
			"auth",
			"generate",
			"--algorithm",
			"ES256",
			"--out",
			private.to_str().unwrap(),
		])
		.await
		.unwrap();
		run(&[
			"moq",
			"auth",
			"public",
			"--key",
			private.to_str().unwrap(),
			"--out",
			public.to_str().unwrap(),
		])
		.await
		.unwrap();

		let token = moq_auth::Key::from_file(&private)
			.unwrap()
			.sign(
				&moq_auth::Claims::default()
					.with_root("demo")
					.with_publish(["alice".parse().unwrap()]),
			)
			.unwrap();
		moq_auth::Key::from_file(&public).unwrap().verify(&token).unwrap();

		let err = run(&[
			"moq",
			"auth",
			"public",
			"--key",
			private.to_str().unwrap(),
			"--out",
			private.to_str().unwrap(),
		])
		.await
		.unwrap_err();
		assert!(err.to_string().contains("must not name the private key"), "{err:#}");
		assert!(moq_auth::Key::from_file(&private).is_ok());
	}

	#[tokio::test]
	async fn public_rejects_symmetric_keys() {
		let dir = tempfile::tempdir().unwrap();
		let private = dir.path().join("private.jwk");
		run(&[
			"moq",
			"auth",
			"generate",
			"--algorithm",
			"HS256",
			"--out",
			private.to_str().unwrap(),
		])
		.await
		.unwrap();
		let err = run(&["moq", "auth", "public", "--key", private.to_str().unwrap()])
			.await
			.unwrap_err();
		assert!(err.to_string().contains("symmetric keys have no public key"), "{err:#}");
	}

	// Both halves in one place would interleave on stdout, or leave the private key in the
	// file meant to be published, so it's rejected before any key is written.
	#[tokio::test]
	async fn both_keys_to_one_destination_is_rejected() {
		let dir = tempfile::tempdir().unwrap();
		let path = |name: &str| dir.path().join(name).to_str().unwrap().to_string();
		let (file, linked, link) = (path("key.jwk"), path("linked.jwk"), path("link.jwk"));
		// One existing file under two names.
		std::fs::write(&linked, "").unwrap();
		std::fs::hard_link(&linked, &link).unwrap();
		let mut cases = vec![
			vec!["--public".to_string(), "-".to_string()],
			vec!["--out".to_string(), file.clone(), "--public".to_string(), file.clone()],
			vec![
				"--out".to_string(),
				linked.clone(),
				"--public".to_string(),
				link.clone(),
			],
			vec!["--out-dir".to_string(), path(""), "--public-dir".to_string(), path("")],
		];
		// The same new file through a symlinked directory, and through a dangling symlink whose
		// target the refusal creates but whose link it keeps, since the operator made it.
		#[cfg(unix)]
		{
			std::os::unix::fs::symlink(dir.path(), path("alias")).unwrap();
			std::os::unix::fs::symlink(path("target.jwk"), path("dangling.jwk")).unwrap();
			cases.push(vec![
				"--out".to_string(),
				file.clone(),
				"--public".to_string(),
				path("alias/key.jwk"),
			]);
			cases.push(vec![
				"--out".to_string(),
				path("target.jwk"),
				"--public".to_string(),
				path("dangling.jwk"),
			]);
		}
		// The same new file under a case-folded name, where the filesystem folds case.
		if std::fs::exists(path("LINKED.JWK")).unwrap() {
			cases.push(vec![
				"--out".to_string(),
				path("Key.jwk"),
				"--public".to_string(),
				file.clone(),
			]);
		}

		for args in &cases {
			let mut argv = vec!["moq", "auth", "generate", "--algorithm", "ES256"];
			argv.extend(args.iter().map(String::as_str));
			let err = run(&argv).await.unwrap_err();
			assert!(err.to_string().contains("same destination"), "{args:?}: {err}");
		}
		let mut written: Vec<_> = std::fs::read_dir(dir.path())
			.unwrap()
			.map(|entry| entry.unwrap().file_name().into_string().unwrap())
			.filter(|name| !["alias", "dangling.jwk", "target.jwk"].contains(&name.as_str()))
			.collect();
		written.sort();
		assert_eq!(written, ["link.jwk", "linked.jwk"], "a file was left behind");
		assert_eq!(std::fs::read_to_string(&linked).unwrap(), "", "a key was written");
		#[cfg(unix)]
		{
			assert!(std::fs::symlink_metadata(path("dangling.jwk")).unwrap().is_symlink());
			assert_eq!(
				std::fs::read_to_string(path("target.jwk")).unwrap(),
				"",
				"a key was written"
			);
		}
	}

	// chmod after creating would not revoke a descriptor another user opened in between.
	#[cfg(unix)]
	#[test]
	fn a_secret_output_is_created_owner_only() {
		use std::os::unix::fs::PermissionsExt;

		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("key.jwk");
		let _output = Output::create(&path, true).unwrap();
		let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
		assert_eq!(mode, 0o600);
	}

	// `--public /dev/stdout | cmd` hands the CLI a pipe, which cannot be truncated.
	#[cfg(unix)]
	#[test]
	fn a_key_writes_into_a_pipe() {
		use std::io::Read;
		use std::os::fd::AsRawFd;

		let (mut reader, writer) = std::io::pipe().unwrap();
		let path = PathBuf::from(format!("/dev/fd/{}", writer.as_raw_fd()));
		let key = moq_auth::Key::generate(Algorithm::ES256, None).unwrap();
		Output::create(&path, false).unwrap().write(&key).unwrap();
		drop(writer);
		let mut written = String::new();
		reader.read_to_string(&mut written).unwrap();
		assert_eq!(written, key.to_base64().unwrap());
	}

	#[tokio::test]
	async fn both_inputs_from_stdin_is_rejected() {
		let err = run(&["moq", "auth", "verify", "--key", "-", "--in", "-"])
			.await
			.unwrap_err();
		assert!(err.to_string().contains("cannot both read from stdin"), "{err}");
	}

	#[test]
	fn revalidate_and_sessions_flags_parse() {
		let args = parse(&[
			"moq",
			"auth",
			"revalidate",
			"--internal-url",
			"http://127.0.0.1:9101",
			"--id",
			"abc",
			"--prefix",
			"demo",
			"--remote",
			"203.0.113.0/24",
			"--tls-name",
			"edge0",
			"--identity",
			"ed25519:9c41",
		])
		.unwrap();
		match args.command {
			Command::Revalidate(filter) => {
				assert_eq!(filter.id.as_deref(), Some("abc"));
				assert_eq!(filter.prefix.as_deref(), Some("demo"));
				assert_eq!(filter.remote.as_deref(), Some("203.0.113.0/24"));
				assert_eq!(filter.tls_name.as_deref(), Some("edge0"));
				assert_eq!(filter.identity.as_deref(), Some("ed25519:9c41"));
			}
			other => panic!("expected revalidate, got {other:?}"),
		}

		assert!(matches!(
			parse(&["moq", "auth", "sessions", "--internal-url", "http://127.0.0.1:9101"])
				.unwrap()
				.command,
			Command::Sessions(_)
		));
	}

	/// A filter already in `--internal-url` survives the flags, so a revalidation meant
	/// for one peer never widens to everything under `--prefix`.
	#[test]
	fn session_flags_add_to_the_internal_urls_filter() {
		let filter = |args: &[&str]| match parse(args).unwrap().command {
			Command::Sessions(filter) => filter,
			other => panic!("expected sessions, got {other:?}"),
		};
		let url = filter(&[
			"moq",
			"auth",
			"sessions",
			"--internal-url",
			"http://127.0.0.1:9101/relay/?identity=ed25519%3A9c41",
			"--prefix",
			"demo",
		])
		.url("/sessions");
		assert_eq!(url.path(), "/relay/sessions");
		assert_eq!(url.query(), Some("identity=ed25519%3A9c41&prefix=demo"));

		let url = filter(&["moq", "auth", "sessions", "--internal-url", "http://127.0.0.1:9101"]).url("/sessions");
		assert_eq!(url.query(), None);
	}

	#[tokio::test]
	async fn revalidate_posts_against_the_internal_listener() {
		// A real HTTP listener, so this runs on the wall clock.
		kio::clock::host_time();
		let sessions = moq_relay::session::Registry::new();
		let mut request = moq_auth::Request::new("relay-1", moq_auth::Transport::Quic, "/demo/room");
		request.id = "abc".into();
		request.remote = Some("203.0.113.9:4433".parse().unwrap());
		request.query = Some("jwt=secret".into());
		let _reg = sessions.register(request);

		let mut internal_config = moq_relay::internal::Config::default();
		internal_config.listen = Some("127.0.0.1:0".parse().unwrap());
		let internal = moq_relay::internal::Internal::new(internal_config, moq_net::stats::Registry::disabled())
			.with_sessions(sessions)
			.bind()
			.expect("bind internal listener");
		let listen = internal.addr().expect("internal listener is configured");
		tokio::spawn(async move {
			let _ = internal.run().await;
		});

		let url = format!("http://{listen}");

		run(&["moq", "auth", "revalidate", "--internal-url", &url, "--id", "abc"])
			.await
			.expect("revalidate");

		run(&["moq", "auth", "sessions", "--internal-url", &url, "--prefix", "demo"])
			.await
			.expect("sessions");

		// A flag repeating a field the URL already filters on is refused, not merged away.
		let repeated = format!("{url}/?prefix=demo");
		run(&[
			"moq",
			"auth",
			"sessions",
			"--internal-url",
			&repeated,
			"--prefix",
			"other",
		])
		.await
		.expect_err("a field given twice");
	}

	#[test]
	fn timestamp_before_the_epoch_is_rejected() {
		assert!("-1".parse::<UnixTimestamp>().is_err());
		assert!("not-a-number".parse::<UnixTimestamp>().is_err());
	}

	#[test]
	fn timestamp_past_the_wall_range_saturates() {
		let last = kio::clock::Wall::UNIX_EPOCH.saturating_add(std::time::Duration::MAX);
		let parse = |text: &str| kio::clock::Wall::from(text.parse::<UnixTimestamp>().unwrap());
		assert_eq!(parse(&i64::MAX.to_string()), last);
		assert!(parse("18446744073") < last);
	}
}
