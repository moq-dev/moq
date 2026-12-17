// Kotlin Multiplatform module for the raw moq-ffi UniFFI bindings.
//
// Publishes `dev.moq:moq-ffi` with both JVM and Android variants. This artifact
// carries the UniFFI-generated Kotlin (`uniffi.moq.*`) plus the native libs;
// it is published to maven.moq.dev on every `moq-ffi-v*` tag, so its version
// tracks the `moq-ffi` crate. The ergonomic `dev.moq:moq` wrapper depends on it.
//
// Source set hierarchy:
//   commonMain                       (empty today; reserved for future K/N targets)
//   └─ jvmAndAndroidMain             UniFFI-generated kotlin (uses JNA)
//      ├─ jvmMain                    JVM-specific: native libs as JAR resources
//      └─ androidMain                Android-specific: native libs in jniLibs, TLS init provider
//
// Native libraries + bindings are populated by `sh/kt/package.sh`:
//   src/jvmMain/resources/<os>-<arch>/<libname>          (JNA classpath layout)
//   src/androidMain/jniLibs/<abi>/libmoq_ffi.so          (Android packaging layout)
//   src/jvmAndAndroidMain/kotlin/uniffi/moq/moq.kt       (uniffi-bindgen output)
// All three are gitignored; see kt/.gitignore.
//
// Android target is opt-in via `-Pandroid.enabled=true`. CI always sets it.
// AGP is declared `apply false` here (rather than only added when enabled)
// so its types are on this script's compile classpath. Without that, the
// `extensions.configure<LibraryExtension>` call (the AGP 9 public DSL type)
// wouldn't compile even when guarded behind `if (androidEnabled)`. The
// plugin marker resolves against google() at sync regardless of the flag,
// so that repo needs to be reachable; the actual `apply` only runs when
// the flag is set.
//
// Publishing uses com.vanniktech.maven.publish for the POM, sources, and
// signatures. sh/kt/package.sh stages the publications with publishToMavenLocal,
// and infra/maven/upload.py uploads them. The signing key comes from env vars
// set by release-kt-ffi.yml (ORG_GRADLE_PROJECT_*). Signing is only wired up
// when a key is present (see mavenPublishing below), so keyless local builds
// and dry-runs work.

import com.android.build.api.dsl.LibraryExtension
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

// Plugin versions are pinned in the root build.gradle.kts (Kotlin, publish) and
// settings.gradle.kts (Android); request them by id alone here.
plugins {
    kotlin("multiplatform")
    id("com.android.library") apply false
    id("com.vanniktech.maven.publish")
}

version = providers.gradleProperty("moqffi.version").get()

val androidEnabled = providers.gradleProperty("android.enabled").orNull == "true"

if (androidEnabled) {
    apply(plugin = "com.android.library")
}

// rustls-platform-verifier's Android component: CertificateVerifier, which its Rust half loads
// over JNI during each handshake, and a network security config that lets revocation checks
// fetch CRLs over cleartext (without it, Android reports Let's Encrypt certificates revoked).
// Folded into this AAR rather than depended on, since it is published only to a GitHub-hosted
// repository consumers would otherwise have to add. Its version must match the Rust crate's,
// so it comes from the Cargo.lock that built libmoq_ffi.so.
val rustlsPlatformVerifierVersion =
    providers.fileContents(rootProject.layout.projectDirectory.file("../Cargo.lock")).asText.map {
        lock ->
        Regex("name = \"rustls-platform-verifier-android\"\nversion = \"([^\"]+)\"")
            .find(lock)
            ?.groupValues
            ?.get(1) ?: error("rustls-platform-verifier-android not found in Cargo.lock")
    }
val rustlsPlatformVerifier =
    configurations.create("rustlsPlatformVerifier") {
        isCanBeConsumed = false
        isTransitive = false
    }

dependencies {
    rustlsPlatformVerifier(
        rustlsPlatformVerifierVersion.map { "org.rustls:rustls-platform-verifier:$it@aar" }
    )
}

val rustlsPlatformVerifierDir = layout.buildDirectory.dir("rustls-platform-verifier")
val extractRustlsPlatformVerifier =
    tasks.register<Sync>("extractRustlsPlatformVerifier") {
        from(rustlsPlatformVerifier.elements.map { aar -> aar.map { zipTree(it) } }) {
            include("classes.jar", "res/**")
            rename("classes.jar", "rustls-platform-verifier.jar")
        }
        into(rustlsPlatformVerifierDir)
    }

kotlin {
    jvm()
    if (androidEnabled) {
        androidTarget {
            publishLibraryVariants("release")
            compilerOptions { jvmTarget.set(JvmTarget.JVM_17) }
        }
    }

    sourceSets {
        // Gradle 9.6 deprecates the `by getting` / `by creating` delegates,
        // and Kotlin DSL treats those as script compilation errors.
        val commonMain =
            getByName("commonMain") {
                dependencies {
                    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
                }
            }
        val commonTest =
            getByName("commonTest") {
                dependencies {
                    implementation(kotlin("test"))
                    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-test:1.11.0")
                }
            }

        val jvmAndAndroidMain =
            create("jvmAndAndroidMain") {
                dependsOn(commonMain)
                dependencies {
                    // compileOnly: each platform's runtime adds its own JNA artifact.
                    compileOnly("net.java.dev.jna:jna:5.19.1")
                }
            }
        val jvmAndAndroidTest =
            create("jvmAndAndroidTest") {
                dependsOn(commonTest)
            }

        getByName("jvmMain") {
            dependsOn(jvmAndAndroidMain)
            dependencies {
                implementation("net.java.dev.jna:jna:5.19.1")
            }
        }
        getByName("jvmTest") {
            dependsOn(jvmAndAndroidTest)
        }

        if (androidEnabled) {
            getByName("androidMain") {
                dependsOn(jvmAndAndroidMain)
                dependencies {
                    implementation("net.java.dev.jna:jna:5.19.1@aar")
                    // AGP packs a local jar into the AAR's libs/.
                    implementation(
                        files(
                                rustlsPlatformVerifierDir.map {
                                    it.file("rustls-platform-verifier.jar")
                                }
                            )
                            .builtBy(extractRustlsPlatformVerifier)
                    )
                }
            }
            getByName("androidUnitTest") {
                dependsOn(jvmAndAndroidTest)
            }
        }
    }
}

if (androidEnabled) {
    extensions.configure<LibraryExtension>("android") {
        // Distinct from the wrapper module's `dev.moq` so the two R classes
        // don't collide when both are on an Android consumer's classpath.
        namespace = "dev.moq.ffi"
        compileSdk = 35
        defaultConfig {
            // MediaCodec, the bindings' hardware video codec, needs API 26.
            minSdk = 26
            ndk {
                abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
            }
        }
        compileOptions {
            sourceCompatibility = JavaVersion.VERSION_17
            targetCompatibility = JavaVersion.VERSION_17
        }
        publishing {
            singleVariant("release") {
                withSourcesJar()
            }
        }
        // MoqInitProvider's JNI method and the verifier classes, which only native code calls.
        defaultConfig.consumerProguardFiles("consumer-rules.pro")
        sourceSets.getByName("main").jniLibs.directories.add("src/androidMain/jniLibs")
        // The verifier's network security config, which the manifest names.
        sourceSets
            .getByName("main")
            .res
            .directories
            .add(rustlsPlatformVerifierDir.get().dir("res").asFile.path)
        // sh/kt/package.sh stages the Opus (kodecs-opus) notice here for the AAR's classes.jar.
        sourceSets.getByName("main").resources.directories.add("src/androidMain/resources")
    }
    tasks.named("preBuild") { dependsOn(extractRustlsPlatformVerifier) }
}

mavenPublishing {
    // Only sign when a key is actually configured. signAllPublications() registers a
    // *required* sign task, so calling it unconditionally makes publishToMavenLocal
    // fail ("no configured signatory") on dry-runs, which run without secrets.
    if (!providers.gradleProperty("signingInMemoryKey").orNull.isNullOrBlank()) {
        signAllPublications()
    }
    coordinates("dev.moq", "moq-ffi", version.toString())

    pom {
        name.set("moq-ffi")
        description.set("UniFFI bindings for Media over QUIC (native)")
        url.set("https://github.com/moq-dev/moq")
        licenses {
            license {
                name.set("MIT OR Apache-2.0")
                url.set("https://github.com/moq-dev/moq/blob/main/LICENSE-APACHE")
            }
        }
        developers {
            developer {
                id.set("moq-dev")
                name.set("moq-dev")
                url.set("https://github.com/moq-dev")
            }
        }
        scm {
            url.set("https://github.com/moq-dev/moq")
            connection.set("scm:git:https://github.com/moq-dev/moq.git")
            developerConnection.set("scm:git:ssh://git@github.com/moq-dev/moq.git")
        }
    }
}

// A child JVM needs the raw test runtime, including the native JNA resources.
tasks.withType<Test>().configureEach {
    systemProperty("moq.test.classpath", classpath.asPath)
}
