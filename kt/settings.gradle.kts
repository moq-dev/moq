// Two published KMP modules, plus a test-only Android app:
//   :moq-ffi  publishes `dev.moq:moq-ffi`: the UniFFI bindings + native libs,
//             published to maven.moq.dev on every `moq-ffi-v*` tag (version
//             tracks the crate; kt/README.md).
//   :moq      publishes `dev.moq:moq`: the ergonomic wrapper layered on top,
//             versioned independently and published when `moq.version` changes.
//   :android-test  the instrumentation APK pair `just kt android-test` runs on a
//             device (kt/android-test). Never published; included only with
//             `-Pandroid.test=true` (beside `-Pandroid.enabled=true`), so
//             neither the JVM build nor packaging configures it.

pluginManagement {
    repositories {
        google {
            content {
                includeGroupByRegex("com\\.android.*")
                includeGroupByRegex("com\\.google.*")
                includeGroupByRegex("androidx.*")
            }
        }
        gradlePluginPortal()
        mavenCentral()
    }

    // Pin the Android plugin version so `build.gradle.kts` can request it
    // by id alone. The module declares it `apply false` so AGP types are on
    // the script classpath; the actual `apply` only happens when
    // `-Pandroid.enabled=true`.
    plugins {
        id("com.android.library") version "9.5.3"
        id("com.android.application") version "9.5.3"
    }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        google()
        mavenCentral()
    }
}

rootProject.name = "moq"

include(":moq-ffi", ":moq")

if (providers.gradleProperty("android.test").orNull == "true") include(":android-test")

// Only the interop harness stages the JVM executable alongside these modules.
if (file("interop").isDirectory) include(":interop")
