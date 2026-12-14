plugins {
    kotlin("jvm")
    application
}

dependencies {
    implementation(project(":moq"))
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.11.0")
}

// The wrapper publishes a version range. Resolve it against this checkout too.
configurations.all {
    resolutionStrategy.dependencySubstitution {
        substitute(module("dev.moq:moq-ffi")).using(project(":moq-ffi"))
    }
}

application { mainClass.set("MainKt") }

tasks.installDist {
    destinationDir = file(providers.gradleProperty("interop").get())
}
