// The instrumentation APK pair `just kt android-test` (sh/kt/android-test.sh)
// builds and runs on a device: an app APK carrying libmoq_ffi.so, through
// `:moq`, and rs/moq-android-test's libmoq_android_test.so, and an androidTest
// APK whose JUnit cases run inside the app's process, so they can reach a
// `Context` and the app's permissions. `RustTest` runs each registered Rust
// test as its own case; the rest exercise the Kotlin SDK on the device.
//
// Test-only and never published; settings.gradle.kts includes it only with
// `-Pandroid.test=true` (beside `-Pandroid.enabled=true`). The script stages
// both native libraries before Gradle runs: `:moq-ffi`'s into its usual
// jniLibs, the test library into this module's (both gitignored).

import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    kotlin("android")
}

android {
    namespace = "dev.moq.androidtest"
    compileSdk = 35
    defaultConfig {
        applicationId = "dev.moq.androidtest"
        // dev.moq:moq-ffi's floor: its MediaCodec video codec needs API 26.
        minSdk = 26
        targetSdk = 35
        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin { compilerOptions { jvmTarget.set(JvmTarget.JVM_17) } }

// `:moq` names its bindings by their published coordinates; use the sibling
// project, which carries the libmoq_ffi.so just built, as `:moq` itself does.
configurations.all {
    resolutionStrategy.dependencySubstitution {
        substitute(module("dev.moq:moq-ffi")).using(project(":moq-ffi"))
    }
}

dependencies {
    implementation(project(":moq"))
    androidTestImplementation("androidx.test:runner:1.7.0")
    androidTestImplementation("androidx.test.ext:junit:1.3.0")
    androidTestImplementation(kotlin("test"))
    androidTestImplementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")
}
