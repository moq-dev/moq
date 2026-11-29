// dev.moq resolves only from maven.moq.dev, where it publishes. Everything else,
// plugins included, comes from Google's Maven Central mirror: Central answers a
// shared CI runner IP with 429 for 30 minutes or more, and retries extend the block.
pluginManagement {
    repositories { maven("https://maven-central.storage-download.googleapis.com/maven2/") }
}

dependencyResolutionManagement {
    repositoriesMode.set(RepositoriesMode.FAIL_ON_PROJECT_REPOS)
    repositories {
        exclusiveContent {
            forRepository { maven("https://maven.moq.dev") }
            filter { includeGroup("dev.moq") }
        }
        maven("https://maven-central.storage-download.googleapis.com/maven2/")
    }
}

rootProject.name = "smoke"
