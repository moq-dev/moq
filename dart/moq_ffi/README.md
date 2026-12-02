# moq\_ffi

**Experimental:** the API may change in any release, and nobody has run it on iOS or in a Flutter application yet.

Raw Dart and Flutter bindings for the MoQ protocol stack. Most applications
should use the higher-level [`moq`](https://pub.dev/packages/moq) package.

Native libraries are supplied through Dart Native Assets. Published releases
download a checksum-verified library for the target platform. A checkout of the
MoQ monorepo builds `rs/moq-ffi` locally instead.

Apple platforms are arm64 only, and the hook fails any build that includes
`x86_64`. Set `EXCLUDED_ARCHS = x86_64` on a Flutter macOS Runner target (its
release build is universal by default), and build iOS simulator targets for the
active arch only or set `EXCLUDED_ARCHS[sdk=iphonesimulator*] = x86_64`. This
holds for a pinned library and a monorepo checkout too.

To supply your own build, point the hook at it from your application's
`pubspec.yaml`:

```yaml
hooks:
  user_defines:
    moq_ffi:
      library: path/to/libmoq_ffi.dylib
```

The path is resolved relative to the `pubspec.yaml` that declares it. This is
the only override: build hooks run with a filtered environment, so an
environment variable cannot reach one.

The native libraries carry the native audio and video encoders and decoders
alongside sessions, announcements, broadcasts, tracks, groups, frames, catalogs,
and JSON tracks.
