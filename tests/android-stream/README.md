# Android streaming tests

`run.sh` compiles the generated InputStream template against a JNI test double
and runs its wrapper contract tests. It needs a JDK and kotlinc; `JAVA`,
`JAVA_HOME`, and `KOTLINC` can override their locations. Rust transport and Android
state-machine tests run with `cargo test --lib` on Linux.

## WebView runtime checks

Use an Android app wrapping the `streaming_custom_protocol` example's handler
and HTML, with WRY's generated Kotlin classes and both Tao and WRY JNI bindings.
The example itself is a desktop executable; it does not build an APK. See
[MOBILE.md](../../MOBILE.md#streaming-custom-protocol-responses-on-android).

Include `runtime.rs` as a module in the app's Rust crate and add this arm to its
custom-protocol handler:

```rust
"/binary" => responder.respond(runtime::binary_response(request.uri().query())),
```

This test-only endpoint writes deterministic binary bytes with a 250 ms initial
delay and 250 ms gaps between writes, including zero-length writes for idle gaps.
The checks exercise empty bodies, single-byte writes, exact 2/4/8/16/64 KiB
boundaries, larger writes, concurrent streams, byte integrity, and live delivery.
The producer remains open after each write so EOF cannot stand in for flushing.
The runner also checks native EventSource timing, IDs, and data. The example page
separately runs its unpadded ten-event fetch/SSE timing assertion.

Enable WebView devtools in the app (enabled by default in WRY debug builds).
Find its process ID with `adb shell pidof <application-id>`, then forward that
WebView's debugging socket:

```sh
adb forward tcp:9223 localabstract:webview_devtools_remote_<process-id>
node tests/android-stream/run-webview.mjs
```

The runner uses Node 22+ with its built-in WebSocket implementation and exits
unsuccessfully on a browser exception, failed assertion, or timeout. An optional
first argument selects another DevTools HTTP endpoint. No HTTP server is started;
ADB forwards the WebView's existing debugging socket for this test.
