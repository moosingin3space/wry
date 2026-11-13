// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! Optional binary endpoint for an Android test app using the streaming example.
//! See README.md in this directory for wiring and browser checks.

use std::{io::Write, thread, time::Duration};
use wry::{http::Response, streaming::StreamingBody};

pub fn binary_response(query: Option<&str>) -> Response<Vec<u8>> {
  let sizes: Vec<usize> = query
    .unwrap_or_default()
    .split(',')
    .filter(|size| !size.is_empty())
    .map(|size| size.parse().unwrap())
    .collect();
  assert!(sizes.iter().all(|size| *size <= 1024 * 1024));
  let (body, mut writer) = StreamingBody::channel(8192).unwrap();
  let mut response = Response::builder()
    .header("Content-Type", "application/octet-stream")
    .body(Vec::new())
    .unwrap();
  response.extensions_mut().insert(body);
  thread::spawn(move || {
    let mut offset = 0usize;
    thread::sleep(Duration::from_millis(250));
    for size in sizes {
      let bytes: Vec<u8> = (offset..offset + size)
        .map(|n| (n as u8).wrapping_mul(73).wrapping_add(19))
        .collect();
      if writer.write_all(&bytes).is_err() {
        return;
      }
      offset += size;
      thread::sleep(Duration::from_millis(250));
    }
  });
  response
}
