// Two KMP modules:
//   :moq-ffi  publishes `dev.moq:moq-ffi`: the UniFFI bindings + native libs,
//             published to maven.moq.dev on every `moq-ffi-v*` tag (version
//             tracks the crate; kt/README.md).
//   :moq      publishes `dev.moq:moq`: the ergonomic wrapper layered on top,
//             versioned independently and published when `moq.version` changes.

pluginManagement {
    repositories {
        gradlePluginPortal()
        google()
        mavenCentral()
    }

    // Pin the Android plugin version so `build.gradle.kts` can request it
    // by id alone. The module declares it `apply false` so AGP types are on
    // the script classpath; the actual `apply` only happens when
    // `-Pandroid.enabled=true`.
    plugins {
        id("com.android.library") version "9.5.3"
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
        // rustls-platform-verifier's Android component, which it publishes only here.
        exclusiveContent {
            forRepository {
                maven(
                    "https://github.com/rustls/rustls-platform-verifier/raw/maven-archive/android-release-support/maven/"
                )
            }
            filter { includeModule("org.rustls", "rustls-platform-verifier") }
        }
    }
}

rootProject.name = "moq"

include(":moq-ffi", ":moq")

// Only the interop harness stages the JVM executable alongside these modules.
if (file("interop").isDirectory) include(":interop")
