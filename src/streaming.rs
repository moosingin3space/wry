//! Experimental bounded streaming transport shared by native response adapters.
//!
//! `rtrb` owns the byte storage. A mutex coordinates queue operations, terminal
//! state and waiter registration, so wakeups cannot be lost. This wrapper is
//! deliberately not lock-free or realtime-safe. No async runtime is required.
//! Native adapters recognize the response extension on each supported backend.

use std::{
  future::poll_fn,
  io::{self, Read, Write},
  sync::{Arc, Condvar, Mutex},
  task::{Context, Poll, Waker},
};

#[derive(Debug, Default)]
struct State {
  cancelled: bool,
  terminal: Option<Result<(), (io::ErrorKind, String)>>,
  reader_waker: Option<Waker>,
  readiness_wakers: Vec<Waker>,
  writer_waker: Option<Waker>,
}

#[derive(Debug, Default)]
struct Shared {
  state: Mutex<State>,
  changed: Condvar,
}

impl Shared {
  fn notify(&self) {
    let (reader, writer, readiness) = {
      let mut state = self.state.lock().unwrap();
      (
        state.reader_waker.take(),
        state.writer_waker.take(),
        std::mem::take(&mut state.readiness_wakers),
      )
    };
    self.changed.notify_all();
    for waker in readiness {
      waker.wake();
    }
    // A waker may immediately poll again. Never invoke it under the state lock.
    if let Some(waker) = reader {
      waker.wake();
    }
    if let Some(waker) = writer {
      waker.wake();
    }
  }
}

/// Single-use response extension carrying a bounded byte stream.
///
/// Insert into HTTP response extensions to replace the buffered response body.
/// Clones share the same reader; they cannot serve independent responses.
///
/// Android uses a Chromium-specific transient EOF after Java short reads to
/// flush native buffers without changing body bytes. This depends on WebView's
/// intercepted-response reader behavior; see MOBILE.md for validation coverage.
#[derive(Clone, Debug)]
pub struct StreamingBody(Arc<Mutex<Option<BodyReader>>>);

impl StreamingBody {
  /// Creates a stream with exactly `capacity` bytes of ring storage.
  ///
  /// Returns an error for zero capacity. Native engine buffers are additional
  /// and are not bounded by this capacity.
  pub fn channel(capacity: usize) -> io::Result<(Self, BodyWriter)> {
    if capacity == 0 {
      return Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        "capacity must be positive",
      ));
    }
    let (producer, consumer) = rtrb::RingBuffer::new(capacity);
    let shared = Arc::new(Shared::default());
    let reader = BodyReader {
      consumer,
      shared: shared.clone(),
    };
    Ok((
      Self(Arc::new(Mutex::new(Some(reader)))),
      BodyWriter { producer, shared },
    ))
  }

  pub(crate) fn take_reader(self) -> Option<BodyReader> {
    self.0.lock().unwrap().take()
  }
}

/// Producer endpoint. Dropping it sends EOF after buffered data is drained.
///
/// Blocking `Write` must run off the UI thread. `write_all_async` instead waits
/// through task wakeups when the ring is full. Neither operation acknowledges
/// JavaScript consumption: native engines may read ahead.
#[derive(Debug)]
pub struct BodyWriter {
  producer: rtrb::Producer<u8>,
  shared: Arc<Shared>,
}

impl BodyWriter {
  fn try_write(&mut self, state: &State, bytes: &[u8]) -> Option<io::Result<usize>> {
    if state.cancelled {
      return Some(Err(io::ErrorKind::BrokenPipe.into()));
    }
    if bytes.is_empty() {
      return Some(Ok(0));
    }
    let (written, _) = self.producer.push_partial_slice(bytes);
    (!written.is_empty()).then_some(Ok(written.len()))
  }

  /// Writes as much as fits, registering a wakeup if the ring is full.
  pub fn poll_write(&mut self, cx: &mut Context<'_>, bytes: &[u8]) -> Poll<io::Result<usize>> {
    let shared = self.shared.clone();
    let mut state = shared.state.lock().unwrap();
    if let Some(result) = self.try_write(&state, bytes) {
      drop(state);
      shared.notify();
      Poll::Ready(result)
    } else {
      state.writer_waker = Some(cx.waker().clone());
      Poll::Pending
    }
  }

  /// Writes all bytes without blocking the executor while waiting for space.
  pub async fn write_all_async(&mut self, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
      let count = poll_fn(|cx| self.poll_write(cx, bytes)).await?;
      bytes = &bytes[count..];
    }
    Ok(())
  }

  /// Ends the stream with an error after already buffered bytes are drained.
  pub fn fail(self, error: io::Error) {
    self.shared.state.lock().unwrap().terminal = Some(Err((error.kind(), error.to_string())));
    self.shared.notify();
  }
}

impl Write for BodyWriter {
  fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
    let shared = self.shared.clone();
    let mut state = shared.state.lock().unwrap();
    loop {
      if let Some(result) = self.try_write(&state, bytes) {
        drop(state);
        shared.notify();
        return result;
      }
      state = shared.changed.wait(state).unwrap();
    }
  }

  // Bytes are published immediately; flush does not wait for browser delivery.
  fn flush(&mut self) -> io::Result<()> {
    Ok(())
  }
}

impl Drop for BodyWriter {
  fn drop(&mut self) {
    self
      .shared
      .state
      .lock()
      .unwrap()
      .terminal
      .get_or_insert(Ok(()));
    self.shared.notify();
  }
}

/// Native adapters hold this separately so cancellation never needs a read lock.
#[derive(Clone, Debug)]
pub(crate) struct Cancellation(Arc<Shared>);

impl Cancellation {
  #[cfg(target_os = "windows")]
  pub(crate) fn is_finished(&self) -> bool {
    let state = self.0.state.lock().unwrap();
    state.cancelled || state.terminal.is_some()
  }
  pub(crate) fn cancel(&self) {
    self.0.state.lock().unwrap().cancelled = true;
    self.0.notify();
  }
}

#[derive(Debug)]
pub(crate) struct BodyReader {
  consumer: rtrb::Consumer<u8>,
  shared: Arc<Shared>,
}

impl BodyReader {
  pub(crate) fn cancellation(&self) -> Cancellation {
    Cancellation(self.shared.clone())
  }

  fn try_read(&mut self, state: &State, bytes: &mut [u8]) -> Option<io::Result<usize>> {
    if state.cancelled {
      return Some(Err(io::ErrorKind::ConnectionAborted.into()));
    }
    if bytes.is_empty() {
      return Some(Ok(0));
    }
    let (read, _) = self.consumer.pop_partial_slice(bytes);
    if !read.is_empty() {
      return Some(Ok(read.len()));
    }
    state.terminal.as_ref().map(|terminal| match terminal {
      Ok(()) => Ok(0),
      Err((kind, message)) => Err(io::Error::new(*kind, message.clone())),
    })
  }

  /// Observe readiness without consuming bytes; each native source has its own
  /// waker, separate from a pending Rust read. Registration and checking share
  /// the state lock with writers, preventing a notification race.
  #[cfg(gtk)]
  pub(crate) fn poll_ready(&self, waker: Option<&Waker>) -> bool {
    let mut state = self.shared.state.lock().unwrap();
    if state.cancelled || state.terminal.is_some() || !self.consumer.is_empty() {
      return true;
    }
    if let Some(waker) = waker {
      if !state.readiness_wakers.iter().any(|w| w.will_wake(waker)) {
        state.readiness_wakers.push(waker.clone());
      }
    }
    false
  }

  #[cfg(gtk)]
  pub(crate) fn unregister_readiness(&self, waker: &Waker) {
    self
      .shared
      .state
      .lock()
      .unwrap()
      .readiness_wakers
      .retain(|w| !w.will_wake(waker));
  }

  #[cfg(gtk)]
  pub(crate) fn read_nonblocking(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
    let shared = self.shared.clone();
    let state = shared.state.lock().unwrap();
    let result = self
      .try_read(&state, bytes)
      .unwrap_or_else(|| Err(io::ErrorKind::WouldBlock.into()));
    drop(state);
    // Only consuming bytes can release a blocked writer. A WouldBlock probe
    // must not spuriously wake readiness sources into a busy loop.
    if matches!(result, Ok(count) if count > 0) {
      shared.notify();
    }
    result
  }

  #[allow(dead_code)]
  pub(crate) fn poll_read(
    &mut self,
    cx: &mut Context<'_>,
    bytes: &mut [u8],
  ) -> Poll<io::Result<usize>> {
    let shared = self.shared.clone();
    let mut state = shared.state.lock().unwrap();
    if let Some(result) = self.try_read(&state, bytes) {
      drop(state);
      shared.notify();
      Poll::Ready(result)
    } else {
      state.reader_waker = Some(cx.waker().clone());
      Poll::Pending
    }
  }
}

impl Read for BodyReader {
  fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
    let shared = self.shared.clone();
    let mut state = shared.state.lock().unwrap();
    loop {
      if let Some(result) = self.try_read(&state, bytes) {
        drop(state);
        shared.notify();
        return result;
      }
      state = shared.changed.wait(state).unwrap();
    }
  }
}

impl Drop for BodyReader {
  fn drop(&mut self) {
    self.cancellation().cancel();
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::{
    sync::{
      atomic::{AtomicUsize, Ordering},
      mpsc,
    },
    task::Wake,
    thread,
    time::Duration,
  };

  #[derive(Default)]
  struct Counter(AtomicUsize);
  impl Wake for Counter {
    fn wake(self: Arc<Self>) {
      self.0.fetch_add(1, Ordering::SeqCst);
    }
  }

  #[test]
  fn async_transfer_wraps_and_drains_before_eof() {
    let (body, mut writer) = StreamingBody::channel(7).unwrap();
    let mut reader = body.take_reader().unwrap();
    let expected: Vec<_> = (0..100_000).map(|n| (n % 251) as u8).collect();
    let input = expected.clone();
    let producer =
      thread::spawn(move || pollster::block_on(writer.write_all_async(&input)).unwrap());
    let mut received = Vec::new();
    reader.read_to_end(&mut received).unwrap();
    producer.join().unwrap();
    assert_eq!(received, expected);
  }

  #[test]
  fn async_backpressure_wakes_on_read_and_cancel() {
    let (body, mut writer) = StreamingBody::channel(2).unwrap();
    let mut reader = body.take_reader().unwrap();
    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    assert!(matches!(
      writer.poll_write(&mut cx, b"abc"),
      Poll::Ready(Ok(2))
    ));
    assert!(writer.poll_write(&mut cx, b"c").is_pending());
    let mut byte = [0];
    assert_eq!(reader.read(&mut byte).unwrap(), 1);
    assert_eq!(byte, [b'a']);
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    assert!(matches!(
      writer.poll_write(&mut cx, b"c"),
      Poll::Ready(Ok(1))
    ));
    assert!(writer.poll_write(&mut cx, b"d").is_pending());
    drop(reader);
    assert_eq!(counter.0.load(Ordering::SeqCst), 2);
    match writer.poll_write(&mut cx, b"d") {
      Poll::Ready(Err(error)) => assert_eq!(error.kind(), io::ErrorKind::BrokenPipe),
      other => panic!("expected cancellation, got {other:?}"),
    }
  }

  #[test]
  fn pending_read_wakes_on_data_and_eof() {
    let (body, mut writer) = StreamingBody::channel(1).unwrap();
    let mut reader = body.take_reader().unwrap();
    let counter = Arc::new(Counter::default());
    let waker = Waker::from(counter.clone());
    let mut cx = Context::from_waker(&waker);
    let mut byte = [0];
    assert!(reader.poll_read(&mut cx, &mut byte).is_pending());
    writer.write_all(b"x").unwrap();
    assert_eq!(counter.0.load(Ordering::SeqCst), 1);
    assert!(matches!(
      reader.poll_read(&mut cx, &mut byte),
      Poll::Ready(Ok(1))
    ));
    assert!(reader.poll_read(&mut cx, &mut byte).is_pending());
    drop(writer);
    assert_eq!(counter.0.load(Ordering::SeqCst), 2);
    assert!(matches!(
      reader.poll_read(&mut cx, &mut byte),
      Poll::Ready(Ok(0))
    ));
  }

  #[test]
  fn failure_is_distinct_from_eof_after_draining() {
    let (body, mut writer) = StreamingBody::channel(3).unwrap();
    let mut reader = body.take_reader().unwrap();
    writer.write_all(b"abc").unwrap();
    writer.fail(io::Error::new(
      io::ErrorKind::InvalidData,
      "producer failed",
    ));
    let mut bytes = [0; 3];
    assert_eq!(reader.read(&mut bytes).unwrap(), 3);
    assert_eq!(&bytes, b"abc");
    assert_eq!(
      reader.read(&mut bytes).unwrap_err().kind(),
      io::ErrorKind::InvalidData
    );
  }

  #[test]
  fn cancellation_releases_blocking_reader_and_writer() {
    let (body, writer) = StreamingBody::channel(1).unwrap();
    let mut reader = body.take_reader().unwrap();
    let cancellation = reader.cancellation();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      tx.send(reader.read(&mut [0]).unwrap_err().kind()).unwrap();
    });
    cancellation.cancel();
    assert_eq!(
      rx.recv_timeout(Duration::from_secs(2)).unwrap(),
      io::ErrorKind::ConnectionAborted
    );
    drop(writer);

    let (body, mut writer) = StreamingBody::channel(1).unwrap();
    let reader = body.take_reader().unwrap();
    writer.write_all(b"a").unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      tx.send(writer.write_all(b"b").unwrap_err().kind()).unwrap();
    });
    drop(reader);
    assert_eq!(
      rx.recv_timeout(Duration::from_secs(2)).unwrap(),
      io::ErrorKind::BrokenPipe
    );
  }

  #[test]
  fn body_is_single_use_and_capacity_must_be_positive() {
    assert!(StreamingBody::channel(0).is_err());
    let (body, _writer) = StreamingBody::channel(1).unwrap();
    let clone = body.clone();
    let _reader = body.take_reader().unwrap();
    assert!(clone.take_reader().is_none());
  }
}
