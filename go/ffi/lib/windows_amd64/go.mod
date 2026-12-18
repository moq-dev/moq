module moq.dev/moq-ffi/lib/windows_amd64

go 1.21

// The bindings this archive matches, at the same version. With moq.dev/moq-ffi
// requiring this module back, upgrading either one upgrades both, so a build
// never pairs one release's archive with another's bindings. sh/go/package-ffi.sh
// rewrites the in-tree v0.0.0 placeholder when it packages a release.
require moq.dev/moq-ffi v0.0.0
