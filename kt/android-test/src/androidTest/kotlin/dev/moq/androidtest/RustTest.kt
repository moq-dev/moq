package dev.moq.androidtest

import org.junit.Test
import org.junit.runner.RunWith
import org.junit.runners.Parameterized

/** Each of rs/moq-android-test's tests as its own JUnit case, named after it. */
@RunWith(Parameterized::class)
class RustTest(private val name: String) {
    @Test fun run() = RustTests.run(name)

    companion object {
        @JvmStatic
        @Parameterized.Parameters(name = "{0}")
        fun names(): List<String> = RustTests.list().toList()
    }
}
