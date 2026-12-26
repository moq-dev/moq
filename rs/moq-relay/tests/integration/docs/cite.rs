//! What a hand-written doc page cites of a command line, checked against its compiled spec.
//!
//! `moq-cli` includes this module too, for the pages that cite `moq`.

use std::ffi::OsStr;

use usage_rs::spec::{CommandMeta, FlagMeta};
use usage_rs::{Error, Event, Parser};

/// The programs these pages cite whose specs a test here can read.
const PROGRAMS: [&str; 2] = ["moq", "moq-relay"];

/// A doc page, read through a path literal so `sh/rs/reads.sh` runs its tests when it changes.
pub struct Page<'a> {
	pub path: &'a str,
	pub text: &'a str,
}

/// A program that pages cite.
pub struct Program<'a> {
	pub name: &'a str,
	pub root: &'static CommandMeta<'static>,
	/// The command line after a `--`, for a program that splits on it.
	pub stage: Option<&'static CommandMeta<'static>>,
	/// The defaults the running program applies to flags whose spec declares none.
	pub runtime: &'a [(&'a str, String)],
}

/// A default a page states for a flag.
pub struct Claim<'a> {
	pub line: usize,
	/// The command the page names before the flag, such as `import`.
	pub command: Vec<String>,
	pub flag: &'a str,
	pub value: &'a str,
}

/// A piece of code on a page.
struct Cite {
	line: usize,
	kind: Kind,
	text: String,
}

#[derive(PartialEq)]
enum Kind {
	/// A logical line of a shell example.
	Shell,
	/// An inline code span.
	Span,
	/// A comment in a shell or TOML example.
	Comment,
}

impl Program<'_> {
	/// Everything wrong with how `page` cites this program, empty when it is accurate.
	///
	/// A page about the program (`own`) also owes it every flag and variable cited
	/// without a command, and every default it states.
	pub fn audit(&self, page: &Page<'_>, own: bool) -> Vec<String> {
		let mut wrong = Vec::new();
		let mut report = |line: usize, what: String| wrong.push(format!("{}:{line}: {what}", page.path));

		for cite in cites(page.text) {
			let (segments, _) = lex(&cite.text);
			let mut loose = own && cite.kind != Kind::Shell;
			for words in &segments {
				let words = match words.iter().position(|word| !word.contains('=')) {
					Some(start) => &words[start..],
					None => continue,
				};
				let ours = words[0] == self.name;
				// `import ts` in prose names a command without its program.
				let bare = own
					&& cite.kind == Kind::Span
					&& self.root.subcommands().iter().any(|sub| sub.cmd().name == words[0]);
				if (ours || bare)
					&& let Err(err) = self.command(&words[usize::from(ours)..])
				{
					report(cite.line, format!("`{}`: {err}", words.join(" ")));
				}
				loose &= !bare && !PROGRAMS.contains(&words[0].as_str());
			}
			if !own {
				continue;
			}
			if loose {
				for name in flags(&cite.text) {
					if !self.declares(name) {
						report(cite.line, format!("`{}` has no flag `{name}`", self.name));
					}
				}
			}
			for name in envs(&cite.text) {
				let known = self.flags(&[]).iter().any(|flag| match name.strip_suffix('*') {
					Some(prefix) => flag.env().is_some_and(|env| env.starts_with(prefix)),
					None => flag.env() == Some(name),
				});
				if !known {
					report(cite.line, format!("`{}` reads no variable `{name}`", self.name));
				}
			}
		}

		if own {
			for claim in claims(page.text) {
				if let Err(err) = self.default(&claim) {
					report(claim.line, err);
				}
			}
		}
		wrong
	}

	/// The visible flags of the command at `path` and everything beneath it.
	pub fn flags(&self, path: &[String]) -> Vec<&'static FlagMeta<'static>> {
		fn walk(command: &CommandMeta<'static>, found: &mut Vec<&'static FlagMeta<'static>>) {
			found.extend(command.flags().iter().filter(|flag| !flag.hide()));
			for sub in command.subcommands().iter().filter(|sub| !sub.hide()) {
				walk(sub, found);
			}
		}

		let mut command = self.root;
		for name in path {
			match command.subcommands().iter().find(|sub| sub.cmd().name == *name) {
				Some(sub) => command = sub,
				None => return Vec::new(),
			}
		}
		let mut found = Vec::new();
		walk(command, &mut found);
		found
	}

	/// Whether any command takes `name`, or for `--listen-*`, a flag that starts so.
	fn declares(&self, name: &str) -> bool {
		self.flags(&[]).iter().any(|flag| match name.strip_suffix('*') {
			Some(prefix) => flag.flag().longs.iter().any(|long| long.starts_with(&prefix[2..])),
			None => flag.flag().longs.contains(&&name[2..]),
		})
	}

	/// Run the words after the program name through its grammar.
	fn command(&self, words: &[String]) -> Result<(), String> {
		for words in alternatives(words) {
			let mut root = self.root;
			for chunk in words.split(|word| word == "--") {
				grammar(root, chunk)?;
				root = self.stage.unwrap_or(root);
			}
		}
		Ok(())
	}

	/// Check a stated default against the spec, the runtime, or else `--help`.
	pub fn default(&self, claim: &Claim<'_>) -> Result<(), String> {
		let runtime = self.runtime.iter().find(|(flag, _)| *flag == claim.flag);
		let runtime = runtime.map(|(_, value)| value.as_str());
		let agrees = |flag: &FlagMeta<'_>| match (flag.default(), runtime) {
			([], None) => {
				// A private constant backs this one, so what `--help` says of it is the nearest check.
				help(flag)
					.split(". ")
					.filter(|sentence| sentence.contains("efault") || sentence.starts_with("Omit it"))
					.flat_map(|sentence| sentence.split_whitespace())
					.any(|word| same(word.trim_matches(['`', '"', ',', ';', '.']), claim.value))
			}
			([], Some(value)) => same(value, claim.value),
			(values, _) => values.iter().any(|value| same(value, claim.value)),
		};
		let agrees = alternatives(&claim.command)
			.iter()
			.flat_map(|command| self.flags(command))
			.filter(|flag| flag.flag().longs.contains(&&claim.flag[2..]))
			.any(agrees);
		match agrees {
			true => Ok(()),
			false => Err(format!("`{}` does not default to `{}`", claim.flag, claim.value)),
		}
	}
}

/// Whether two values are spelled alike, or are one duration, such as `30s` and `30 seconds`.
pub fn same(a: &str, b: &str) -> bool {
	let duration = |text: &str| text.parse::<moq_tokio::cli::Duration>().ok();
	a == b || duration(a).is_some_and(|a| Some(a) == duration(b))
}

/// A flag's `--help` text on one line.
pub fn help(flag: &FlagMeta<'_>) -> String {
	let text = flag.long_help().or(flag.help()).unwrap_or_default();
	text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Every default `text` states beside a flag: `` `--flag` (default `x` `` or `` `--flag` defaults to `x` ``.
pub fn claims(text: &str) -> Vec<Claim<'_>> {
	let mut claims = Vec::new();
	for (index, line) in text.lines().enumerate() {
		for flag in flags(line) {
			// `flags` borrows from `line`, so this is where it was found.
			let start = flag.as_ptr() as usize - line.as_ptr() as usize;
			let rest = line[start + flag.len()..].trim_start_matches(['`', '*', ',', ' ', '(']);
			let Some(rest) = rest.strip_prefix("default ").or(rest.strip_prefix("defaults to ")) else {
				continue;
			};
			let value = match rest.strip_prefix('`') {
				Some(quoted) => quoted.split('`').next(),
				None => rest.split([' ', ',', ';', ')']).next(),
			};
			let command = match line[..start].rsplit_once('`') {
				Some((_, command)) => command.split_whitespace().map(String::from).collect(),
				None => Vec::new(),
			};
			claims.push(Claim {
				line: index + 1,
				command,
				flag,
				value: value.unwrap_or_default(),
			});
		}
	}
	claims
}

/// The body of each fenced block in `lang`, with the line number it starts on.
pub fn fences<'a>(text: &'a str, langs: &[&str]) -> Vec<(usize, Vec<&'a str>)> {
	let mut found = Vec::new();
	let mut lines = text.lines().enumerate();
	while let Some((index, line)) = lines.next() {
		let Some(lang) = line.trim_start().strip_prefix("```") else {
			continue;
		};
		let body: Vec<_> = lines
			.by_ref()
			.map(|(_, line)| line)
			.take_while(|line| line.trim_start() != "```")
			.collect();
		if langs.contains(&lang) {
			found.push((index + 2, body));
		}
	}
	found
}

/// The inline code outside fences, with its line number and a table's `\|` unescaped.
pub fn spans(text: &str) -> Vec<(usize, String)> {
	let mut found = Vec::new();
	let mut fenced = false;
	for (index, line) in text.lines().enumerate() {
		if line.trim_start().starts_with("```") {
			fenced = !fenced;
		} else if !fenced {
			let code = line.split('`').skip(1).step_by(2);
			found.extend(code.map(|code| (index + 1, code.replace("\\|", "|"))));
		}
	}
	found
}

fn cites(text: &str) -> Vec<Cite> {
	let mut cites: Vec<Cite> = spans(text)
		.into_iter()
		.map(|(line, text)| Cite {
			line,
			kind: Kind::Span,
			text,
		})
		.collect();
	let comment = |line: usize, text: &str| Cite {
		line,
		kind: Kind::Comment,
		text: text.trim().to_string(),
	};

	for (start, body) in fences(text, &["bash", "text"]) {
		let mut lines = body.iter().enumerate();
		while let Some((offset, line)) = lines.next() {
			let mut text = line.to_string();
			while let Some(joined) = text.strip_suffix('\\') {
				text = format!("{joined}{}", lines.next().expect("a continued line").1);
			}
			let line = start + offset;
			if let (_, Some(note)) = lex(&text) {
				cites.push(comment(line, &note));
			}
			cites.push(Cite {
				line,
				kind: Kind::Shell,
				text,
			});
		}
	}
	for (start, body) in fences(text, &["toml"]) {
		for (offset, line) in body.iter().enumerate() {
			if let Some((_, note)) = line.split_once('#') {
				cites.push(comment(start + offset, note));
			}
		}
	}
	cites
}

/// The `--flag`s in `text`, and any `--prefix-*`.
fn flags(text: &str) -> Vec<&str> {
	names(text, "--", |c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// The `MOQ_*` variables in `text`, and any `MOQ_PREFIX_*`.
fn envs(text: &str) -> Vec<&str> {
	names(text, "MOQ_", |c| {
		c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'
	})
}

/// Each whole word in `text` that opens with `prefix`, extends through `part`, and may end in `*`.
fn names<'a>(text: &'a str, prefix: &str, part: impl Fn(char) -> bool) -> Vec<&'a str> {
	let mut found = Vec::new();
	for (start, _) in text.match_indices(prefix) {
		let inside = text[..start]
			.chars()
			.next_back()
			.is_some_and(|c| c.is_alphanumeric() || c == '-' || c == '_');
		let rest = &text[start + prefix.len()..];
		let len = rest.find(|c| !part(c)).unwrap_or(rest.len());
		let glob = rest[len..].starts_with('*');
		if !inside && (len > 0 || glob) {
			found.push(&text[start..start + prefix.len() + len + usize::from(glob)]);
		}
	}
	found
}

/// Split a shell line into the words of each command, and its trailing comment.
///
/// Only what the pages use: quotes, pipes, redirects, and `<placeholder>`s, which stay one word.
fn lex(text: &str) -> (Vec<Vec<String>>, Option<String>) {
	let mut segments = vec![Vec::new()];
	let mut word: Option<String> = None;
	// Whether the next word is a redirect's file.
	let mut redirect = false;
	let mut rest = text;
	loop {
		let next = rest.chars().next();
		let after = &rest[next.map_or(0, char::len_utf8)..];
		let ends = match next {
			None => true,
			Some('#') => word.is_none(),
			Some('>') => true,
			Some('<') => after.starts_with(' ') || !after.contains('>'),
			Some(c) => c.is_whitespace() || "|;&".contains(c),
		};
		if ends && let Some(word) = word.take() {
			// `...` elides the connection flags.
			if !std::mem::take(&mut redirect) && word != "..." {
				segments.last_mut().expect("a segment").push(word);
			}
		}
		rest = after;
		match next {
			None => break,
			Some('#') if ends => return (segments, Some(after.to_string())),
			Some('<' | '>') if ends => redirect = true,
			Some('|' | ';' | '&') => segments.push(Vec::new()),
			_ if ends => {}
			Some('<') => {
				let (inside, after) = after.split_once('>').expect("checked above");
				word.get_or_insert_default().push_str(&format!("<{inside}>"));
				rest = after;
			}
			Some(quote @ ('\'' | '"')) => {
				let (inside, after) = after.split_once(quote).unwrap_or((after, ""));
				word.get_or_insert_default().push_str(inside);
				rest = after;
			}
			Some(c) => word.get_or_insert_default().push(c),
		}
	}
	(segments, None)
}

/// Every command line that `<a|b>` in `words` stands for, without the brackets of `[optional]`.
fn alternatives(words: &[String]) -> Vec<Vec<String>> {
	let mut lines = vec![Vec::new()];
	for word in words {
		let word = word
			.strip_prefix('[')
			.and_then(|word| word.strip_suffix(']'))
			.unwrap_or(word);
		let choices: Vec<&str> = match word.strip_prefix('<').and_then(|word| word.strip_suffix('>')) {
			Some(choices) if choices.contains('|') => choices.split('|').collect(),
			_ => vec![word],
		};
		lines = lines
			.iter()
			.flat_map(|line: &Vec<String>| {
				choices.iter().map(|choice| {
					let mut line = line.clone();
					line.push(choice.to_string());
					line
				})
			})
			.collect();
	}
	lines
}

/// Parse `words` against `root`, refusing anything it does not declare or hides as a released spelling.
fn grammar(root: &'static CommandMeta<'static>, words: &[String]) -> Result<(), String> {
	let argv: Vec<&OsStr> = words.iter().map(OsStr::new).collect();
	let mut parser = Parser::new(root.cmd(), &argv);
	let mut path = vec![root];
	while let Some(event) = parser.next_event() {
		match event {
			Ok(Event::Command(command)) => {
				let subcommands = path.last().expect("the root").subcommands();
				let sub = subcommands
					.iter()
					.find(|sub| sub.cmd().name == command.name)
					.expect("a declared subcommand");
				if sub.hide() {
					return Err(format!("`{}` is a released spelling", command.name));
				}
				path.push(sub);
			}
			Ok(Event::Flag { flag, .. }) => {
				let mut declared = path.iter().rev().flat_map(|command| command.flags());
				if declared.any(|meta| meta.flag().key == flag.key && meta.hide()) {
					return Err(format!("`--{}` is a released spelling", flag.longs[0]));
				}
			}
			Ok(_) => {}
			Err(Error::Help { .. }) => return Ok(()),
			// Prose names a flag without its value.
			Err(Error::MissingFlagValue { flag })
				if words
					.last()
					.is_some_and(|word| word.strip_prefix("--").is_some_and(|name| flag.longs.contains(&name))) =>
			{
				return Ok(());
			}
			// `<verb>` stands for the rest of the line.
			Err(Error::UnexpectedArg { token }) if token.starts_with(b"<") => return Ok(()),
			Err(Error::UnknownFlag { token }) => {
				return Err(format!("no flag `{}`", String::from_utf8_lossy(token)));
			}
			Err(Error::UnexpectedArg { token }) => {
				return Err(format!("no command `{}`", String::from_utf8_lossy(token)));
			}
			Err(err) => return Err(format!("{err:?}")),
		}
	}
	Ok(())
}
