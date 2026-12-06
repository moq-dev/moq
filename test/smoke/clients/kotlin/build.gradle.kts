plugins {
    kotlin("jvm") version "2.4.10"
    application
}

// smoke.sh passes the exact release the newest moq-ffi-v* tag published. The
// bindings are pinned too, since the wrapper's POM range would otherwise take
// the newest moq-ffi listed rather than that tag's.
val moq = providers.gradleProperty("smoke.moq").get()
val moqFfi = providers.gradleProperty("smoke.moqffi").get()

dependencies {
    implementation("dev.moq:moq:$moq")
    implementation("dev.moq:moq-ffi") { version { strictly(moqFfi) } }
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
}

application { mainClass.set("MainKt") }
