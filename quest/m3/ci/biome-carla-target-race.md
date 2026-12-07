# [XS] Prevent check biome from racing carla_bridge's mbx target symlink

## Goal

Stop `just ci`'s `check biome` from failing with `"Dereferenced symlink ... demo/carla/bridge/target ... No such file or directory"` when it runs concurrently with `check carla_bridge` creating that crate's mbx build-output symlink.

## Plan

- Seen on [moq-dev/moq#10687](https://github.com/moq-dev/moq/pull/10687): `biome.jsonc` excludes `!!**/target`, but Biome still warns on a dangling symlink and `--error-on-warnings` turns it into a failure.
- Ensure the mbx target directory is created before the symlink (and/or avoid letting Biome dereference ignored `target` symlinks).
- Verify `just ci` no longer flakes when `demo/carla/bridge/target` points at a newly created mbx target.

## Closes

- [#10736](https://github.com/moq-dev/moq/issues/10736)
