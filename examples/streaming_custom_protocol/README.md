# Streaming custom protocol

Run from the repository root:

```sh
cargo run --example streaming_custom_protocol
```

This desktop example uses WRY and Tao directly. No Tauri project, async runtime,
or HTTP listener is required. The page and its requests use the same custom
protocol. It demonstrates the experimental `StreamingBody` response extension.

The producer sends ten SSE events one second apart through a 4 KiB byte ring.
JavaScript reads one open fetch response and reports timestamps in the window and
to stderr. The page passes if all ten events arrive, the first within two seconds,
and EOF after nine seconds, at least seven seconds after the first event. Abort
cancels the active fetch; Start stream opens another response.

The producer runs on a dedicated thread. `pollster` drives the shared async writer
when the ring is full; a real application can use its own executor. Dropping the
writer signals EOF. Buffer capacity does not bound additional native engine
buffers, and reads do not acknowledge JavaScript consumption.

## Cross-compilation

Install the relevant Rust targets first. Windows x64, with cargo-xwin:

```sh
cargo xwin build --locked --example streaming_custom_protocol \
  --target x86_64-pc-windows-msvc
```

macOS ARM64, with cargo-zigbuild and a macOS SDK:

```sh
SDKROOT=/path/to/MacOSX.sdk MACOSX_DEPLOYMENT_TARGET=11.0 \
  cargo zigbuild --locked --example streaming_custom_protocol \
  --target aarch64-apple-darwin
```

Executables are produced under `target/<target-triple>/debug/examples/`.
Windows requires WebView2 at runtime. The macOS executable is not signed or
packaged as an application bundle. This executable does not provide the activity
or mobile application scaffolding required for Android or iOS.

## Native implementation and validation limits

- Linux/BSD uses a pollable GIO stream and GLib readiness sources. A Linux test
  with WebKitGTK 2.52.5 passes unpadded fetch/SSE (first event 11 ms, EOF 10,002 ms)
  and native EventSource (first event 14 ms). The same seven binary scenarios used
  on Android verify all 264,205 bytes; first bytes arrive 1–6 ms after the fixture's
  intentional 250 ms delay, including single-byte writes and idle gaps.
- Windows uses an agile, forward-only COM IStream. Reads can block waiting for
  data. Navigation/window teardown cancels streams; native fetch-abort/release
  behavior still needs runtime validation. WebView2 must accept unknown-size,
  non-seekable streams and deliver live short reads incrementally.
- macOS/iOS uses a main-queue pump, delivering at most 16 KiB per turn and queuing
  at most one pump per task. Native objects stay on the main thread. Task
  generations and UUID checks reject stale responses. Native stop and view
  destruction release the producer. Runtime lifecycle validation is still needed.
- Android has a generated JNI InputStream adapter with a Rust state machine that
  uses a transient EOF after short reads to flush Chromium's native buffer.
  Android 15/WebView 124 and Android 16/WebView 133 pass unpadded SSE and binary
  streaming checks. This
  depends on Chromium's intercepted-response reader behavior; see
  [MOBILE.md](../../MOBILE.md) for coverage and compatibility limits.

The example exercises SSE framing over fetch, not native EventSource. Device
runtime behavior, slow-consumer memory use, and long-lived streams require
additional testing on the target platforms. The shared transport, Linux GIO
adapter, and Android handle registry have unit tests; the Android Kotlin wrapper
also has JVM contract tests using a native-method test double.
