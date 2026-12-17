package dev.moq.ffi

import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.util.Log

private const val TAG = "moq-ffi"

/**
 * Hands the application [Context] to `libmoq_ffi.so` at app startup, so TLS verifies against
 * Android's trust store. The manifest registers it; it serves no content.
 */
internal class MoqInitProvider : ContentProvider() {
    override fun onCreate(): Boolean {
        val app = context?.applicationContext ?: return false
        // Best-effort: until init succeeds, TLS verifies against the bundled Mozilla roots,
        // and a host without the native library (such as Robolectric) must still start.
        try {
            // UniFFI loads the library through JNA's dlopen, which binds no JNI methods.
            System.loadLibrary("moq_ffi")
            initAndroidTls(app)
        } catch (e: LinkageError) {
            // No native library, or a class the init needs is missing.
            Log.w(TAG, "moq_ffi unavailable; TLS uses bundled roots", e)
        } catch (e: Exception) {
            Log.w(TAG, "platform TLS verifier init failed; TLS uses bundled roots", e)
        }
        return true
    }

    private external fun initAndroidTls(context: Context)

    override fun query(
        uri: Uri,
        projection: Array<out String>?,
        selection: String?,
        selectionArgs: Array<out String>?,
        sortOrder: String?,
    ): Cursor? = null

    override fun getType(uri: Uri): String? = null

    override fun insert(uri: Uri, values: ContentValues?): Uri? = null

    override fun delete(uri: Uri, selection: String?, selectionArgs: Array<out String>?): Int = 0

    override fun update(
        uri: Uri,
        values: ContentValues?,
        selection: String?,
        selectionArgs: Array<out String>?,
    ): Int = 0
}
