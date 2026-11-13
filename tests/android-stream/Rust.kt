// Test double for the JNI methods; this does not exercise a real Android WebView.
package dev.wry

object Rust {
    var reader: (Long, ByteArray, Int, Int) -> Int = { _, _, _, _ -> -2 }
    var closer: (Long) -> Unit = {}

    fun readStream(id: Long, bytes: ByteArray, offset: Int, length: Int): Int =
        reader(id, bytes, offset, length)

    fun closeStream(id: Long) = closer(id)
}
