# Bundled into the AAR and applied to every app that shrinks with R8.

# libmoq_ffi.so binds this JNI method by name.
-keep class dev.moq.ffi.MoqInitProvider {
    native <methods>;
}

# rustls-platform-verifier's Android component, reached only from native code.
-keep, includedescriptorclasses class org.rustls.platformverifier.** { *; }

# JNA, which binds the UniFFI bindings' native calls by reflection: R8 otherwise renames its
# fields ("Can't obtain peer field ID for class com.sun.jna.Pointer") and the bindings' structures.
-dontwarn java.awt.**
-keep class com.sun.jna.** { *; }
-keep class * extends com.sun.jna.Structure { *; }
-keep class * implements com.sun.jna.Library { *; }
-keep class * implements com.sun.jna.Callback { *; }
