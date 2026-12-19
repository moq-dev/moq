// Package moq is the raw UniFFI binding layer for Media over QUIC, published as
// moq.dev/moq-ffi. Most callers want the ergonomic
// moq.dev/moq wrapper, which builds on this package.
//
// The exported API is generated from rs/moq-ffi via uniffi-bindgen-go and
// dropped in alongside this file (moq.go) by sh/go/package-ffi.sh; the in-tree
// source therefore does not build on its own. Run sh/go/check.sh to stage a
// complete copy into dist/ and exercise it.
//
// Each platform's static archive and its system link flags live in their own
// module, moq.dev/moq-ffi/lib/<goos>_<goarch>, which the matching
// lib_<goos>_<goarch>.go file imports.
package moq
