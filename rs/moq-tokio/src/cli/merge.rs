//! Merging a TOML config file under the command line and environment.

use std::collections::HashSet;
use std::path::Path;

use serde::Serialize;
use serde::de::DeserializeOwned;
use usage_rs::config::{
	CliLayer, EnvLayer, FileScope, Layer, LayerCtx, LayerError, LayerOutput, Layers, Origin, Registry, Resolved,
	SourceKind, Value, resolve,
};

#[cfg(doc)]
use super::Deprecated;

/// Merge CLI, environment, and an optional TOML file with recorded provenance.
///
/// Precedence is CLI > env > file > defaults, declared here: [`Layers`] is
/// highest-first, and a key the command line or the environment actually supplied
/// is never taken from the file. Presence comes from [`CliLayer`] / [`EnvLayer`],
/// not from whether a standing value looks empty, so a file that sets a list to
/// `[]` or a bool to `false` survives.
///
/// `parsed` is the struct Usage filled from argv+env+defaults. File keys that
/// neither the command line nor the environment set replace those defaults.
///
/// With a file, the merge is a TOML round-trip, so a `#[serde(skip)]` field comes
/// back as its default; without one, `parsed` is returned unchanged. The released
/// CLI spellings live on such fields: collect [`Deprecated`] from `parsed` before
/// calling this, and from the result for the file's own released keys
/// ([`Deprecated::extend`] drops the repeats when no file was given).
pub struct Merge<'a> {
	/// The settings declared by the root CLI.
	pub registry: Registry,
	/// Values explicitly supplied on the command line.
	pub cli: &'a CliLayer,
	/// Values explicitly supplied through the environment.
	pub env: &'a EnvLayer,
	/// An optional TOML document and its provenance.
	pub file: Option<FileSource<'a>>,
}

impl Merge<'_> {
	/// Apply CLI, environment, file, and default precedence to `parsed`.
	pub fn apply<T>(self, parsed: T) -> Result<(T, Origins), String>
	where
		T: Serialize + DeserializeOwned,
	{
		let file_layer = self.file.map(|source| TomlLayer {
			path: source.path,
			value: source.value,
		});
		let mut layers = Layers::new().then(self.cli).then(self.env);
		if let Some(ref file) = file_layer {
			layers = layers.then(file);
		}
		let resolved = resolve(self.registry, layers).map_err(|err| err.to_string())?;

		// Only a file needs the TOML round trip, which refuses non-UTF-8 paths.
		let Some(source) = self.file else {
			return Ok((parsed, Origins(Some(resolved))));
		};
		let occupied = occupied_keys(self.registry, &resolved);
		let mut merged = toml::Value::try_from(&parsed).map_err(|err| err.to_string())?;
		overlay_unoccupied(&mut merged, source.value, "", &occupied);
		let config: T = merged.try_into().map_err(|err: toml::de::Error| err.to_string())?;
		Ok((config, Origins(Some(resolved))))
	}
}

/// Provenance from a [`Merge`] without exposing resolved setting values through formatting.
///
/// The underlying resolution retains values so the merge can apply precedence, but callers only
/// need to ask where a setting came from. Keeping that resolution behind this type makes a traced
/// configuration unable to print URLs, credentials, or other resolved values by accident.
#[derive(Clone, Default)]
pub struct Origins(Option<Resolved>);

impl Origins {
	/// Return the origin of the winning value for a dotted setting key.
	pub fn origin_key(&self, key: &str) -> Option<&Origin> {
		self.0.as_ref()?.origin_key(key)
	}
}

impl PartialEq for Origins {
	fn eq(&self, _: &Self) -> bool {
		true
	}
}

impl std::fmt::Debug for Origins {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Origins(..)")
	}
}

/// A TOML document to merge, named for provenance.
#[derive(Clone, Copy)]
pub struct FileSource<'a> {
	/// Path shown in origin descriptions.
	pub path: &'a Path,
	/// Already-parsed document.
	pub value: &'a toml::Value,
}

fn occupied_keys(registry: Registry, resolved: &Resolved) -> HashSet<String> {
	let mut keys: HashSet<String> = registry
		.props
		.iter()
		.filter(|meta| {
			matches!(
				resolved.origin_key(meta.key).map(|origin| origin.kind),
				Some(kind) if kind == SourceKind::CLI || kind == SourceKind::ENV
			)
		})
		.map(|meta| meta.key.to_string())
		.collect();
	// Occupying one name occupies the other so a CLI flag still beats a file key
	// written under the serde alias.
	let aliases: Vec<String> = keys.iter().filter_map(|key| dial_alias(key)).collect();
	keys.extend(aliases);
	keys
}

/// The dial group is `connect.*` in the registry and `client.*` on some serde
/// structs (moq-bench). File keys and occupancy checks have to name both.
fn dial_alias(key: &str) -> Option<String> {
	key.strip_prefix("connect.")
		.map(|rest| format!("client.{rest}"))
		.or_else(|| key.strip_prefix("client.").map(|rest| format!("connect.{rest}")))
}

/// Registry key for a file path, mapping `client.*` onto `connect.*` when needed.
fn registry_key(ctx: &LayerCtx, key: &str) -> String {
	if ctx.registry().lookup(key).is_some() {
		return key.to_string();
	}
	if let Some(aliased) = dial_alias(key)
		&& ctx.registry().lookup(&aliased).is_some()
	{
		return aliased;
	}
	key.to_string()
}

fn overlay_unoccupied(base: &mut toml::Value, overlay: &toml::Value, path: &str, occupied: &HashSet<String>) {
	if !path.is_empty() && occupied.contains(path) {
		return;
	}
	match (base, overlay) {
		(toml::Value::Table(base), toml::Value::Table(overlay)) => {
			for (key, value) in overlay {
				let child = if path.is_empty() {
					key.clone()
				} else {
					format!("{path}.{key}")
				};
				match base.get_mut(key) {
					Some(existing) => overlay_unoccupied(existing, value, &child, occupied),
					None if occupied.contains(child.as_str()) => {}
					None => {
						if value.is_table() && occupied.iter().any(|key| key.starts_with(&format!("{child}."))) {
							base.insert(key.clone(), toml::Value::Table(toml::Table::new()));
							overlay_unoccupied(base.get_mut(key).expect("just inserted"), value, &child, occupied);
						} else {
							base.insert(key.clone(), value.clone());
						}
					}
				}
			}
		}
		(base, overlay) => *base = overlay.clone(),
	}
}

/// A TOML document as a [`usage_rs::config`] layer: every key present in the file,
/// including empty lists and `false` booleans.
struct TomlLayer<'a> {
	path: &'a Path,
	value: &'a toml::Value,
}

impl Layer for TomlLayer<'_> {
	fn source(&self) -> SourceKind {
		SourceKind::FILE
	}

	fn load(&self, ctx: &LayerCtx) -> Result<LayerOutput, LayerError> {
		let mut out = LayerOutput::new();
		flatten_file(self.path, String::new(), self.value, ctx, &mut out, &|key| {
			ctx.registry().names_file_value(&registry_key(ctx, key))
		});
		Ok(out)
	}
}

fn flatten_file(
	path: &Path,
	prefix: String,
	value: &toml::Value,
	ctx: &LayerCtx,
	out: &mut LayerOutput,
	names: &dyn Fn(&str) -> bool,
) {
	match value {
		toml::Value::Table(_) if !prefix.is_empty() && names(&prefix) => {
			push_shaped(path, prefix, table_value(value), ctx, out);
		}
		toml::Value::Table(table) => {
			for (key, inner) in table {
				let child = if prefix.is_empty() {
					key.clone()
				} else {
					format!("{prefix}.{key}")
				};
				flatten_file(path, child, inner, ctx, out, names);
			}
		}
		toml::Value::Array(_) => push_shaped(path, prefix, table_value(value), ctx, out),
		scalar => {
			let origin = Origin::file(format!("{}#{prefix}", path.display()), FileScope::Project);
			match ctx.entry_for_key(&registry_key(ctx, &prefix), &scalar_text(scalar), origin) {
				Ok(entry) => out.push(entry),
				Err(warning) => out.warn(warning),
			}
		}
	}
}

fn push_shaped(path: &Path, key: String, value: Value, ctx: &LayerCtx, out: &mut LayerOutput) {
	let origin = Origin::file(format!("{}#{key}", path.display()), FileScope::Project);
	match ctx.entry_from_value(&registry_key(ctx, &key), value, origin) {
		Ok(entry) => out.push(entry),
		Err(warning) => out.warn(warning),
	}
}

fn table_value(value: &toml::Value) -> Value {
	match value {
		toml::Value::Table(table) => Value::Map(
			table
				.iter()
				.map(|(key, inner)| (key.clone(), table_value(inner)))
				.collect(),
		),
		toml::Value::Array(items) => Value::List(items.iter().map(table_value).collect()),
		toml::Value::Boolean(flag) => Value::Bool(*flag),
		toml::Value::Integer(int) => Value::Int(*int),
		toml::Value::Float(float) => Value::Float(*float),
		other => Value::String(scalar_text(other)),
	}
}

fn scalar_text(value: &toml::Value) -> String {
	match value {
		toml::Value::String(text) => text.clone(),
		other => other.to_string(),
	}
}

#[cfg(test)]
mod test;
