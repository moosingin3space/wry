// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

package {{package}}

import java.io.IOException
import java.io.InputStream
import java.util.concurrent.atomic.AtomicLong

/**
 * Adapter for Chromium's intercepted-response reader, not a general-purpose InputStream. Blocking
 * reads run on its worker, never on the UI thread. Rust may return a transient EOF after a short
 * read to flush Chromium's native buffer without closing the response.
 */
class RustInputStream(handle: Long) : InputStream() {
    private val handle = AtomicLong(handle)
    private var eof = false

    override fun read(): Int {
        val byte = ByteArray(1)
        return if (read(byte, 0, 1) == -1) -1 else byte[0].toInt() and 0xff
    }

    @Synchronized
    override fun read(bytes: ByteArray, offset: Int, length: Int): Int {
        if (offset < 0 || length < 0 || offset > bytes.size - length) {
            throw IndexOutOfBoundsException()
        }
        val id = handle.get()
        if (id == 0L) throw IOException("stream is closed")
        if (length == 0) return 0
        if (eof) return -1
        return try {
            when (val count = Rust.readStream(id, bytes, offset, length)) {
                -2 -> {
                    eof = true
                    -1
                }
                else -> count
            }
        } catch (error: IOException) {
            close()
            throw error
        }
    }

    // Zero means no immediately available bytes, not EOF or a known total size.
    override fun available(): Int = 0

    // Do not synchronize close on the read monitor: a read may be waiting for
    // data. Native cancellation wakes it and releases the producer.
    override fun close() {
        val id = handle.getAndSet(0)
        if (id != 0L) Rust.closeStream(id)
    }
}
