# Migrating moq-msf

How to update your code for each breaking change, newest first.

## 0.5 -> 0.22

### `Packaging` and `Role` are `#[non_exhaustive]`, and `Packaging` gains variants ([#9553](https://github.com/moq-dev/moq/pull/9553), [#10304](https://github.com/moq-dev/moq/pull/10304), [#10313](https://github.com/moq-dev/moq/pull/10313))

`Packaging` and `Role` are `#[non_exhaustive]`: add a wildcard arm (`_ =>`) to each exhaustive `match` on them.
`Packaging` has three new variants, `Raw` (`"raw"`), `Cts` (`"cts"`), and `Mpeg2ts` (`"mpeg2ts"`, MSFTS). Those strings used to parse as `Packaging::Unknown("raw")`, `Unknown("cts")`, and `Unknown("mpeg2ts")`: match the new variants where you matched those.

### `Track::init_data` shares referenced payloads ([#7949](https://github.com/moq-dev/moq/pull/7949))

`Track::init_data` is now `Option<Arc<str>>` instead of `Option<String>`.
Convert owned strings with `.into()` when assigning the field. Use `.as_deref()`
to read it as `Option<&str>`. Tracks resolving the same `initRef` share one allocation.

### `Catalog` parses through `FromStr` ([#6471](https://github.com/moq-dev/moq/pull/6471))

The inherent `Catalog::from_str` is replaced by `impl FromStr for Catalog`, with the same `serde_json::Error`.
Call `json.parse::<Catalog>()`, or bring `std::str::FromStr` into scope to keep calling `Catalog::from_str`.

### `Track::stalled` is removed ([#4915](https://github.com/moq-dev/moq/pull/4915))

The non-standard `stalled` track field is gone and no longer written.
Drop it from any `Track` you build.
