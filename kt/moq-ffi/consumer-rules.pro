# Bundled into the AAR and applied to every app that shrinks with R8.

# libmoq_ffi.so binds this JNI method by name.
-keep class dev.moq.ffi.MoqInitProvider {
    native <methods>;
}

# rustls-platform-verifier's Android component, reached only from native code.
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }
