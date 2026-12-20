module moq.dev/moq-ffi

go 1.21

// Each lib module ships at this module's own version: sh/go/package-ffi.sh
// rewrites the in-tree v0.0.0 placeholders when it packages a release.
require (
	moq.dev/moq-ffi/lib/darwin_arm64 v0.0.0
	moq.dev/moq-ffi/lib/linux_amd64 v0.0.0
	moq.dev/moq-ffi/lib/linux_arm64 v0.0.0
	moq.dev/moq-ffi/lib/windows_amd64 v0.0.0
)
