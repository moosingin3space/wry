package dev.wry

import java.io.IOException
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicInteger
import java.util.concurrent.atomic.AtomicReference

fun main() {
    var reads = 0
    var closes = 0
    Rust.reader = { _, bytes, offset, _ ->
        reads++
        if (reads == 1) {
            bytes[offset] = 0xff.toByte()
            1
        } else -2
    }
    Rust.closer = { closes++ }
    val stream = RustInputStream(1)
    check(stream.read() == 255)
    check(stream.read() == -1)
    check(stream.read() == -1)
    check(reads == 2) // EOF must not re-enter the now-released native handle.
    check(stream.read(ByteArray(1), 0, 0) == 0)
    try {
        stream.read(ByteArray(1), 1, 1)
        error("bounds check missing")
    } catch (_: IndexOutOfBoundsException) {}
    stream.close()
    stream.close()
    check(closes == 1)
    try {
        stream.read()
        error("closed read succeeded")
    } catch (_: IOException) {}

    var calls = 0
    Rust.reader = { _, bytes, offset, _ ->
        when (++calls) {
            1 -> {
                bytes[offset] = 0x42
                1
            }
            2 -> -1 // Synthetic EOF must not be cached or close the handle.
            3 -> {
                bytes[offset] = 0x43
                1
            }
            else -> -2
        }
    }
    val flushing = RustInputStream(3)
    val bytes = ByteArray(4)
    check(flushing.read(bytes, 2, 2) == 1 && bytes[2] == 0x42.toByte())
    check(flushing.read(bytes, 3, 1) == -1)
    check(flushing.read(bytes, 1, 2) == 1 && bytes[1] == 0x43.toByte())
    check(flushing.read(bytes, 0, 4) == -1)
    check(flushing.read(bytes, 0, 4) == -1)
    check(calls == 4)
    check(closes == 1)
    flushing.close()
    check(closes == 2)

    val started = CountDownLatch(1)
    val released = CountDownLatch(1)
    val closeCount = AtomicInteger()
    val failure = AtomicReference<Throwable?>()
    Rust.reader = { _, _, _, _ ->
        started.countDown()
        check(released.await(2, TimeUnit.SECONDS))
        throw IOException("cancelled")
    }
    Rust.closer = {
        closeCount.incrementAndGet()
        released.countDown()
    }
    val waiting = RustInputStream(2)
    val readThread = Thread {
        try {
            waiting.read()
            failure.set(AssertionError("cancelled read succeeded"))
        } catch (_: IOException) {} catch (error: Throwable) {
            failure.set(error)
        }
    }
    readThread.start()
    check(started.await(2, TimeUnit.SECONDS))
    waiting.close() // Must not wait on the synchronized read monitor.
    readThread.join(3000)
    check(!readThread.isAlive)
    check(failure.get() == null) { failure.get().toString() }
    check(closeCount.get() == 1)
    println(
        "PASS: unsigned byte, final/transient EOF, offsets, bounds, idempotent close, concurrent cancellation"
    )
}
