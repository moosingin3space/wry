// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Send timed SSE events over a custom protocol, without a local HTTP server.
//! Run with `cargo run --example streaming_custom_protocol`.

use std::time::{Duration, Instant};
use tao::{
  event::{Event, WindowEvent},
  event_loop::{ControlFlow, EventLoop},
  window::WindowBuilder,
};
use wry::{WebViewBuilder, http::Response, streaming::StreamingBody};

fn main() -> wry::Result<()> {
  let event_loop = EventLoop::new();
  let window = WindowBuilder::new()
    .with_title("WRY streaming custom protocol")
    .with_inner_size(tao::dpi::LogicalSize::new(1000.0, 740.0))
    .build(&event_loop)
    .unwrap();

  let builder = WebViewBuilder::new()
    .with_asynchronous_custom_protocol("streamtest".into(), |_id, request, responder| {
      match request.uri().path() {
        "/" => responder.respond(
          Response::builder()
            .header("Content-Type", "text/html; charset=utf-8")
            .body(include_bytes!("streaming_custom_protocol/index.html").as_slice())
            .unwrap(),
        ),
        "/events" => {
          let (body, mut writer) = StreamingBody::channel(4096).unwrap();
          let mut response = Response::builder()
            .header("Content-Type", "text/event-stream")
            .header("Cache-Control", "no-cache")
            .body(Vec::<u8>::new())
            .unwrap();
          // The extension carries the live body; the buffered body is unused.
          response.extensions_mut().insert(body);
          responder.respond(response);
          // A dedicated thread keeps timers and producer work off the UI thread.
          // pollster drives the runtime-independent async writer when the ring
          // fills; an application can instead use its existing async executor.
          std::thread::spawn(move || {
            pollster::block_on(async move {
              let start = Instant::now();
              for sequence in 1..=10 {
                let event = format!("id: {sequence}\ndata: {sequence}\n\n");
                if let Err(error) = writer.write_all_async(event.as_bytes()).await {
                  eprintln!("producer cancelled at event {sequence}: {error}");
                  return;
                }
                eprintln!("sent event {sequence} at {:?}", start.elapsed());
                std::thread::sleep(Duration::from_secs(1));
              }
              eprintln!("producer EOF at {:?}", start.elapsed());
            });
          });
        }
        "/report" => {
          let message = request
            .uri()
            .query()
            .unwrap_or_default()
            .strip_prefix("message=")
            .unwrap_or_default();
          eprintln!(
            "BROWSER {}",
            percent_encoding::percent_decode_str(message).decode_utf8_lossy()
          );
          responder.respond(Response::new(Vec::<u8>::new()));
        }
        _ => responder.respond(
          Response::builder()
            .status(404)
            .body(Vec::<u8>::new())
            .unwrap(),
        ),
      }
    })
    .with_url("streamtest://localhost/");

  #[cfg(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  ))]
  let _webview = builder.build(&window)?;
  #[cfg(not(any(
    target_os = "windows",
    target_os = "macos",
    target_os = "ios",
    target_os = "android"
  )))]
  let _webview = {
    use tao::platform::unix::WindowExtUnix;
    use wry::WebViewBuilderExtUnix;
    builder.build_gtk(window.default_vbox().unwrap())?
  };

  event_loop.run(move |event, _, control_flow| {
    *control_flow = ControlFlow::Wait;
    if let Event::WindowEvent {
      event: WindowEvent::CloseRequested,
      ..
    } = event
    {
      *control_flow = ControlFlow::Exit;
    }
  });
}
