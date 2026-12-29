//! The hand-written relay pages against the relay itself: every flag, `MOQ_*` variable, config
//! key, and HTTP route they cite exists, the defaults they state are the ones in force, and
//! `http.md` documents every route served.

mod cite;

use std::collections::BTreeSet;

use axum::http::{Method, Request, header};
use cite::{Claim, Page, Program, fences, spans};
use tower_service::Service as _;

const CONFIG: Page = Page {
	path: "doc/bin/relay/config.md",
	text: include_str!("../../../../doc/bin/relay/config.md"),
};
const HTTP: Page = Page {
	path: "doc/bin/relay/http.md",
	text: include_str!("../../../../doc/bin/relay/http.md"),
};
const README: Page = Page {
	path: "rs/moq-relay/README.md",
	text: include_str!("../../README.md"),
};
const PAGES: [Page; 3] = [CONFIG, HTTP, README];

/// Every `(method, path)` a router serves, a wildcard path under its fixed prefix.
async fn served(mut router: axum::Router) -> BTreeSet<(String, String)> {
	// axum lists its paths only in `Debug`: `paths: {RouteId(0): "/metrics", ..}`. Were that to
	// change, every documented route would read as unserved below rather than pass unchecked.
	let debug = format!("{router:?}");
	let paths = debug
		.split_once("paths: {")
		.and_then(|(_, rest)| rest.split_once("},"))
		.map(|(paths, _)| paths.split('"').skip(1).step_by(2))
		.expect("axum's Router lists its paths");

	let mut served = BTreeSet::new();
	for path in paths {
		// No route takes DELETE, so the refusal lists what it does take without running it.
		let probe = Request::delete(path.replace(['{', '*', '}'], ""))
			.body(axum::body::Body::empty())
			.unwrap();
		let response = router.call(probe).await.unwrap();
		let allow = response.headers().get(header::ALLOW).expect("a refused method");
		for method in allow.to_str().unwrap().split(',') {
			if method != Method::HEAD {
				let fixed = path.split("/{").next().unwrap();
				served.insert((method.to_string(), fixed.to_string()));
			}
		}
	}
	served
}

async fn public() -> BTreeSet<(String, String)> {
	let _ = rind_rustls::default_provider().install_default();
	let mut config = moq_relay::web::Config::default();
	// Its catch-all takes every path, which the page describes as the WebSocket fallback.
	config.ws = Some(false);
	let cluster = crate::spawn_cluster(Default::default());
	let mut auth = moq_relay::auth::Config::default();
	auth.public = vec![moq_auth::Prefix::all()];
	let auth = auth
		.init("test", &moq_tokio::tls::Connect::default(), false)
		.expect("auth init");
	let web = moq_relay::web::Builder::new(auth, cluster, crate::certificates(), config).build();
	served(web.routes()).await
}

async fn internal() -> BTreeSet<(String, String)> {
	let internal = moq_relay::internal::Internal::new(Default::default(), moq_net::stats::Registry::disabled());
	served(internal.routes()).await
}

/// The path of `cited`, without its placeholders and query.
fn fixed(cited: &str) -> String {
	let path = cited.split(['?', '<']).next().unwrap();
	path.trim_end_matches('/').to_string()
}

#[tokio::test]
async fn http_page_documents_exactly_the_served_routes() {
	let (public, internal) = (public().await, internal().await);
	let (first, second) = HTTP.text.split_once("\n## Internal\n").expect("an Internal section");

	let endpoint = |cited: &str| {
		let (method, path) = cited.trim().split_once(' ')?;
		(path.starts_with('/') && method.parse::<Method>().is_ok()).then(|| (method.to_string(), fixed(path)))
	};
	let documented: BTreeSet<_> = spans(first).iter().filter_map(|(_, code)| endpoint(code)).collect();
	assert_eq!(
		documented, public,
		"{} documents other public routes than web.rs serves",
		HTTP.path
	);

	let documented: BTreeSet<_> = second
		.lines()
		.filter_map(|line| line.strip_prefix("### "))
		.flat_map(|heading| heading.split(','))
		.filter_map(endpoint)
		.collect();
	assert_eq!(
		documented, internal,
		"{} documents other internal routes than internal.rs serves",
		HTTP.path
	);
}

/// Routes cited in passing, in either page's prose, `curl` examples, and `listen` comments.
#[tokio::test]
async fn cited_routes_are_served() {
	let paths =
		|served: BTreeSet<(String, String)>| -> BTreeSet<_> { served.into_iter().map(|(_, path)| path).collect() };
	let (public, internal) = (paths(public().await), paths(internal().await));
	let any: BTreeSet<_> = public.union(&internal).cloned().collect();

	let mut wrong = Vec::new();
	let mut check = |page: &Page, line: usize, cited: &str, served: &BTreeSet<String>| {
		let path = fixed(cited);
		if !served.contains(&path) {
			wrong.push(format!("{}:{line}: `{path}` is not served", page.path));
		}
	};

	for (line, code) in spans(HTTP.text) {
		if code.starts_with('/') {
			check(&HTTP, line, &code, &any);
		}
	}
	for (start, body) in fences(HTTP.text, &["bash"]) {
		for (offset, line) in body.iter().enumerate() {
			for (at, _) in line.match_indices("http://") {
				let url = line[at..].split(['\'', '"', ' ']).next().unwrap();
				let url = url::Url::parse(url).unwrap();
				let served = match url.port() {
					Some(9101) => &internal,
					_ => &public,
				};
				// `/announced` and `/fetch` take the rest of the path, and no other route does.
				let path = served.iter().find(|path| {
					url.path().starts_with(&format!("{path}/")) && ["/announced", "/fetch"].contains(&path.as_str())
				});
				check(&HTTP, start + offset, path.map_or(url.path(), String::as_str), served);
			}
		}
	}
	for (start, body) in fences(CONFIG.text, &["toml"]) {
		let mut section = "";
		for (offset, line) in body.iter().enumerate() {
			let served = match section {
				"[web.http]" => &public,
				"[internal]" => &internal,
				_ => &any,
			};
			if line.starts_with('[') {
				section = line.split(' ').next().unwrap();
			} else if let Some((_, comment)) = line.split_once('#')
				&& line.starts_with("listen")
			{
				for word in comment.split([' ', ',']).filter(|word| word.starts_with('/')) {
					check(&CONFIG, start + offset, word.trim_end_matches('.'), served);
				}
			}
		}
	}
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn relay<'a>(runtime: &'a [(&'static str, String)]) -> Program<'a> {
	Program {
		name: "moq-relay",
		root: moq_relay::spec().root,
		stage: None,
		runtime,
	}
}

#[test]
fn cited_flags_and_variables_exist() {
	let relay = relay(&[]);
	let wrong: Vec<_> = PAGES.iter().flat_map(|page| relay.audit(page, true)).collect();
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// `key` or, for `# key = value`, the setting it offers, with the rest of the line.
fn setting(line: &str) -> Option<(&str, &str)> {
	let line = line.strip_prefix("# ").unwrap_or(line);
	let (key, value) = line.split_once(" = ")?;
	let named = key.chars().all(|c| c.is_ascii_lowercase() || c == '_' || c == '.');
	named.then_some((key, value))
}

/// Every TOML example loads, with the settings it leaves commented out too.
///
/// Unix only, as `[listen.unix]` is.
#[cfg(unix)]
#[test]
fn toml_examples_load() {
	for page in PAGES {
		for (start, body) in fences(page.text, &["toml"]) {
			let offered: Vec<_> = body
				.iter()
				.map(|line| match setting(line) {
					Some(_) => line.strip_prefix("# ").unwrap_or(line),
					None => line,
				})
				.collect();
			for toml in [body.join("\n"), offered.join("\n")] {
				if let Err(err) = toml::from_str::<moq_relay::Config>(&toml) {
					panic!("{}:{start}: {err}", page.path);
				}
			}
		}
	}
}

/// Sections and dotted keys cited in prose, such as `[runtime] workers` and `listen.tls.cert`.
#[test]
fn cited_keys_exist() {
	let settings = moq_relay::settings();
	let keys: Vec<&str> = settings
		.props
		.iter()
		.filter(|prop| prop.deprecated.is_none())
		.map(|prop| prop.key)
		.collect();
	let sections: BTreeSet<&str> = keys.iter().map(|key| key.split('.').next().unwrap()).collect();

	let mut wrong = Vec::new();
	for page in PAGES {
		for (line, code) in spans(page.text) {
			let code = code.split(" = ").next().unwrap();
			let key = match code.strip_prefix('[').and_then(|code| code.split_once(']')) {
				Some((section, "")) => section.to_string(),
				Some((section, key)) => format!("{section}.{}", key.trim()),
				None if code.contains('.') && sections.contains(code.split('.').next().unwrap()) => code.to_string(),
				None => continue,
			};
			let nested = format!("{key}.");
			if !keys.iter().any(|known| *known == key || known.starts_with(&nested)) {
				wrong.push(format!("{}:{line}: no setting `{key}`", page.path));
			}
		}
	}
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Every default a TOML comment states: `key = value # .. "x" (default)`, or of `value` itself.
#[test]
fn toml_defaults_match() {
	let quic = moq_relay::Config::default().quic.resolve();
	let congestion = toml::Value::try_from(quic.congestion_control).unwrap();
	let idle = moq_tokio::cli::Duration::from(quic.idle_timeout.expect("an idle timeout"));
	let runtime = [
		("--quic-congestion-control", congestion.as_str().unwrap().to_string()),
		("--quic-idle-timeout", idle.to_string()),
	];
	let relay = relay(&runtime);
	let settings = moq_relay::settings();

	let mut wrong = Vec::new();
	let mut checked = 0;
	for page in PAGES {
		for (start, body) in fences(page.text, &["toml"]) {
			let mut section = String::new();
			for (offset, line) in body.iter().enumerate() {
				if let Some((name, _)) = line.strip_prefix('[').and_then(|line| line.split_once(']')) {
					section = format!("{name}.");
				}
				let Some((key, rest)) = setting(line) else { continue };
				let Some((before, after)) = rest.split_once("(default") else {
					continue;
				};
				// `(default when ..)` depends on other settings.
				if after.starts_with(' ') {
					continue;
				}
				let quoted = before.split('"').skip(1).step_by(2);
				let value = match before.ends_with("\" ") {
					true => quoted.last(),
					false => quoted.take(1).last(),
				};
				let key = format!("{section}{key}");
				let prop = settings.props.iter().find(|prop| prop.key == key).expect("a setting");
				let claim = Claim {
					line: start + offset,
					command: Vec::new(),
					flag: prop.cli.first().expect("a flag"),
					value: value.expect("a quoted value"),
				};
				if let Err(err) = relay.default(&claim) {
					wrong.push(format!("{}:{}: {err}", page.path, claim.line));
				}
				checked += 1;
			}
		}
	}
	assert!(wrong.is_empty(), "{}", wrong.join("\n"));
	assert!(checked > 0, "no TOML comment states a default any more");
}
