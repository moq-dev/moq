package dev.moq.androidtest

/**
 * rs/moq-android-test's test registry, loaded from the app's own native libraries so the tests run
 * inside the app process.
 */
object RustTests {
    init {
        System.loadLibrary("moq_android_test")
    }

    /** Every registered test's `module::name`. */
    @JvmStatic external fun list(): Array<String>

    /**
     * Runs one test on the calling thread, throwing an [IllegalStateException] with its panic
     * message if it fails.
     */
    @JvmStatic external fun run(name: String)
}
