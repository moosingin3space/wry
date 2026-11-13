//! Opaque handles for Java InputStreams; no native pointers escape into Kotlin.
use crate::streaming::{BodyReader, Cancellation};
use std::{
  collections::HashMap,
  io::{self, Read},
  sync::{
    Arc, LazyLock, Mutex,
    atomic::{AtomicI64, Ordering},
  },
};
struct Entry {
  view: String,
  stream: Mutex<Stream>,
  cancellation: Cancellation,
}

/// A flush is a one-shot Java EOF, not the end of the Rust body. Chromium's
/// InputStream::Read returns the bytes accumulated before it and reads again.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum ReadResult {
  Data(usize),
  Flush,
  Eof,
}

#[derive(Default)]
enum Phase {
  #[default]
  Read,
  Flush {
    remaining: usize,
  },
}

struct Stream {
  reader: BodyReader,
  phase: Phase,
}

impl Stream {
  fn read(&mut self, bytes: &mut [u8], requested: usize) -> io::Result<ReadResult> {
    if bytes.is_empty() {
      return Ok(ReadResult::Data(0));
    }
    // With available() == 0, Chromium requests at most 2 KiB, below its
    // intermediate Java buffer size. After a short read it asks for exactly
    // the remainder. Only that continuation may consume the flush marker.
    // A full read needs no marker: Chromium already flushes the full buffer.
    if let Phase::Flush { remaining } = std::mem::take(&mut self.phase) {
      if requested == remaining {
        return Ok(ReadResult::Flush);
      }
    }
    let count = self.reader.read(bytes)?;
    if count == 0 {
      return Ok(ReadResult::Eof);
    }
    if count < requested {
      self.phase = Phase::Flush {
        remaining: requested - count,
      };
    }
    Ok(ReadResult::Data(count))
  }
}
static NEXT: AtomicI64 = AtomicI64::new(1);
static STREAMS: LazyLock<Mutex<HashMap<i64, Arc<Entry>>>> =
  LazyLock::new(|| Mutex::new(HashMap::new()));
pub(super) fn insert(view: &str, reader: BodyReader) -> io::Result<i64> {
  let id = NEXT
    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
    .map_err(|_| io::Error::other("stream handle space exhausted"))?;
  let entry = Arc::new(Entry {
    view: view.to_string(),
    cancellation: reader.cancellation(),
    stream: Mutex::new(Stream {
      reader,
      phase: Phase::Read,
    }),
  });
  STREAMS.lock().unwrap().insert(id, entry);
  Ok(id)
}
pub(super) fn read(id: i64, bytes: &mut [u8], requested: usize) -> io::Result<ReadResult> {
  let entry = STREAMS
    .lock()
    .unwrap()
    .get(&id)
    .cloned()
    .ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionAborted, "stream is closed"))?;
  // Never hold the registry mutex while waiting for producer data. Close must
  // cancel without acquiring this reader's mutex.
  let result = entry.stream.lock().unwrap().read(bytes, requested);
  if matches!(result, Ok(ReadResult::Eof) | Err(_)) && !bytes.is_empty() {
    close(id);
  }
  result
}
pub(super) fn close(id: i64) {
  let entry = STREAMS.lock().unwrap().remove(&id);
  if let Some(entry) = entry {
    entry.cancellation.cancel();
  }
}
pub(super) fn close_view(view: &str) {
  let removed: Vec<_> = {
    let mut streams = STREAMS.lock().unwrap();
    let ids: Vec<_> = streams
      .iter()
      .filter(|(_, entry)| entry.view == view)
      .map(|(id, _)| *id)
      .collect();
    ids
      .into_iter()
      .filter_map(|id| streams.remove(&id))
      .collect()
  };
  for entry in removed {
    entry.cancellation.cancel();
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::streaming::StreamingBody;
  use std::{io::Write, sync::mpsc, thread, time::Duration};
  #[test]
  fn close_releases_waiting_reader() {
    let (body, mut writer) = StreamingBody::channel(1).unwrap();
    let id = insert("close-test", body.take_reader().unwrap()).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      tx.send(read(id, &mut [0], 1).unwrap_err().kind()).unwrap();
    });
    close(id);
    assert_eq!(
      rx.recv_timeout(Duration::from_secs(2)).unwrap(),
      io::ErrorKind::ConnectionAborted
    );
    assert_eq!(
      writer.write_all(b"x").unwrap_err().kind(),
      io::ErrorKind::BrokenPipe
    );
    close(id); // Idempotent; handles never alias a later stream.
  }
  #[test]
  fn destruction_is_scoped_to_one_view() {
    let (body, mut writer) = StreamingBody::channel(2).unwrap();
    let id = insert("destroyed-view", body.take_reader().unwrap()).unwrap();
    let (other, mut other_writer) = StreamingBody::channel(2).unwrap();
    let other_id = insert("other-view", other.take_reader().unwrap()).unwrap();
    close_view("destroyed-view");
    assert!(read(id, &mut [0], 1).is_err());
    assert!(writer.write_all(b"x").is_err());
    other_writer.write_all(b"y").unwrap();
    assert_eq!(read(other_id, &mut [0], 1).unwrap(), ReadResult::Data(1));
    drop(other_writer);
    assert_eq!(read(other_id, &mut [0], 1).unwrap(), ReadResult::Eof);
    assert!(read(other_id, &mut [0], 1).is_err());
  }

  // Model Chromium's native read loop. A transient EOF after accumulated data
  // returns a positive count to the loader, which schedules another native read.
  fn chromium_read(id: i64, requested: usize, java_buffer: usize, eof: &mut bool) -> Vec<u8> {
    let mut output = Vec::new();
    while output.len() < requested && !*eof {
      let length = (requested - output.len()).min(java_buffer);
      let mut bytes = vec![0; length];
      match read(id, &mut bytes, length).unwrap() {
        ReadResult::Data(count) => output.extend_from_slice(&bytes[..count]),
        ReadResult::Flush => break,
        ReadResult::Eof => {
          // Rust released the handle; Kotlin caches final EOF across native reads.
          *eof = true;
          break;
        }
      }
    }
    output
  }

  #[test]
  fn short_read_flushes_one_byte_while_producer_remains_open() {
    let (body, mut writer) = StreamingBody::channel(4096).unwrap();
    let id = insert("single-byte-flush", body.take_reader().unwrap()).unwrap();
    writer.write_all(&[0xff]).unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || tx.send(chromium_read(id, 2048, 4096, &mut false)).unwrap());
    assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), [0xff]);
    // The marker must not remove the handle or cancel the producer. A later
    // native read must resume normally, even after the ring was empty.
    writer.write_all(&[0, 1, 0x80]).unwrap();
    assert_eq!(chromium_read(id, 2048, 4096, &mut false), [0, 1, 0x80]);
    drop(writer);
    assert!(chromium_read(id, 2048, 4096, &mut false).is_empty());
    assert!(read(id, &mut [0], 1).is_err());
  }

  #[test]
  fn exact_buffer_boundary_does_not_arm_eof() {
    let (body, mut writer) = StreamingBody::channel(4096).unwrap();
    let id = insert("exact-boundary", body.take_reader().unwrap()).unwrap();
    writer.write_all(&[0xaa; 2048]).unwrap();
    writer.write_all(&[0xbb]).unwrap();
    assert_eq!(chromium_read(id, 2048, 4096, &mut false), [0xaa; 2048]);
    assert_eq!(chromium_read(id, 2048, 4096, &mut false), [0xbb]);
    close(id);
    assert!(writer.write_all(b"x").is_err());
  }

  #[test]
  fn changed_request_and_empty_read_cannot_consume_a_flush_incorrectly() {
    let (body, mut writer) = StreamingBody::channel(8).unwrap();
    let id = insert("changed-request", body.take_reader().unwrap()).unwrap();
    writer.write_all(b"a").unwrap();
    assert_eq!(read(id, &mut [0; 4], 4).unwrap(), ReadResult::Data(1));
    assert_eq!(read(id, &mut [], 0).unwrap(), ReadResult::Data(0));
    assert_eq!(read(id, &mut [0; 3], 3).unwrap(), ReadResult::Flush);
    writer.write_all(b"b").unwrap();
    assert_eq!(read(id, &mut [0; 4], 4).unwrap(), ReadResult::Data(1));
    writer.write_all(b"c").unwrap();
    // A different request length isn't the expected continuation of that read.
    assert_eq!(read(id, &mut [0], 1).unwrap(), ReadResult::Data(1));
    drop(writer);
    assert_eq!(read(id, &mut [0; 3], 3).unwrap(), ReadResult::Eof);
  }

  #[test]
  fn binary_data_survives_wraparound_and_different_native_buffer_sizes() {
    for (requested, java_buffer) in [(1, 1), (2048, 4096), (4096, 4096), (8192, 4096)] {
      let (body, mut writer) = StreamingBody::channel(4097).unwrap();
      let id = insert("binary-transfer", body.take_reader().unwrap()).unwrap();
      let expected: Vec<u8> = (0..65_537).map(|n| (n % 251) as u8).collect();
      let input = expected.clone();
      let producer = thread::spawn(move || {
        for chunk in input.chunks(2049) {
          writer.write_all(chunk).unwrap();
        }
      });
      let mut actual = Vec::new();
      let mut eof = false;
      loop {
        let bytes = chromium_read(id, requested, java_buffer, &mut eof);
        if bytes.is_empty() {
          break;
        }
        actual.extend(bytes);
      }
      producer.join().unwrap();
      assert_eq!(actual, expected);
    }
  }

  #[test]
  fn close_and_producer_error_are_not_transient_eof() {
    let (body, mut writer) = StreamingBody::channel(4).unwrap();
    let id = insert("pending-flush-close", body.take_reader().unwrap()).unwrap();
    writer.write_all(b"x").unwrap();
    assert_eq!(read(id, &mut [0; 4], 4).unwrap(), ReadResult::Data(1));
    close(id);
    assert!(read(id, &mut [0; 3], 3).is_err());
    assert!(writer.write_all(b"y").is_err());

    let (body, writer) = StreamingBody::channel(4).unwrap();
    let id = insert("producer-error", body.take_reader().unwrap()).unwrap();
    writer.fail(io::Error::other("producer failed"));
    assert!(read(id, &mut [0; 4], 4).is_err());
    assert!(read(id, &mut [0; 4], 4).is_err());
  }
}
