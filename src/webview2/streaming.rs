//! Forward-only, agile COM stream over the shared bounded response body.
use crate::streaming::{BodyReader, Cancellation};
use std::{cell::RefCell, collections::HashMap};
thread_local! { static ACTIVE: RefCell<HashMap<String, Vec<Cancellation>>> = RefCell::new(HashMap::new()); }
pub(super) fn cancel_view(id: &str) {
  let streams = ACTIVE.with(|active| active.borrow_mut().remove(id));
  if let Some(streams) = streams {
    for stream in streams {
      stream.cancel();
    }
  }
}
use std::{ffi::c_void, io::Read, sync::Mutex};
use windows::{
  Win32::{
    Foundation::{E_FAIL, E_NOTIMPL, E_POINTER, S_FALSE, S_OK},
    System::Com::*,
  },
  core::{HRESULT, Ref, implement},
};

#[implement(IStream, IAgileObject)]
struct RingStream {
  reader: Mutex<BodyReader>,
}
impl IAgileObject_Impl for RingStream_Impl {}

impl ISequentialStream_Impl for RingStream_Impl {
  fn Read(&self, buffer: *mut c_void, count: u32, read: *mut u32) -> HRESULT {
    unsafe {
      if !read.is_null() {
        *read = 0;
      }
    }
    if count == 0 {
      return S_OK;
    }
    if buffer.is_null() {
      return E_POINTER;
    }
    // COM supplies a writable buffer of count bytes. Only Read advances the
    // consumer; concurrent calls serialize through the reader mutex.
    let bytes = unsafe { std::slice::from_raw_parts_mut(buffer.cast::<u8>(), count as usize) };
    match self.reader.lock().unwrap().read(bytes) {
      Ok(0) => S_FALSE,
      Ok(count) => {
        unsafe {
          if !read.is_null() {
            *read = count as u32;
          }
        }
        // WebView2 accepts short live reads with S_OK; only EOF returns S_FALSE.
        S_OK
      }
      Err(_) => E_FAIL,
    }
  }
  fn Write(&self, _: *const c_void, _: u32, written: *mut u32) -> HRESULT {
    unsafe {
      if !written.is_null() {
        *written = 0;
      }
    }
    E_NOTIMPL
  }
}
impl IStream_Impl for RingStream_Impl {
  fn Seek(&self, _: i64, _: STREAM_SEEK, _: *mut u64) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn SetSize(&self, _: u64) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn Commit(&self, _: &STGC) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn Revert(&self) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> windows::core::Result<()> {
    Err(E_NOTIMPL.into())
  }
  fn Stat(&self, _: *mut STATSTG, _: &STATFLAG) -> windows::core::Result<()> {
    // There is no known final size. Reporting zero would advertise an empty
    // body; consumers must read sequentially until Read returns S_FALSE.
    Err(E_NOTIMPL.into())
  }
  fn Clone(&self) -> windows::core::Result<IStream> {
    Err(E_NOTIMPL.into())
  }
}
pub(super) fn new(id: &str, reader: BodyReader) -> IStream {
  ACTIVE.with(|active| {
    let mut active = active.borrow_mut();
    let streams = active.entry(id.to_string()).or_default();
    streams.retain(|stream| !stream.is_finished());
    streams.push(reader.cancellation());
  });
  RingStream {
    reader: Mutex::new(reader),
  }
  .into()
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::streaming::StreamingBody;
  use std::io::Write;
  use windows::core::Interface;

  #[test]
  fn com_short_reads_and_eof_are_distinct() {
    let (body, mut writer) = StreamingBody::channel(4).unwrap();
    let stream = new("com-read-test", body.take_reader().unwrap());
    assert!(stream.cast::<IAgileObject>().is_ok());
    writer.write_all(b"ab").unwrap();
    let mut bytes = [0u8; 4];
    let mut count = 0;
    unsafe {
      assert_eq!(
        stream.Read(bytes.as_mut_ptr().cast(), 4, Some(&mut count)),
        S_OK
      );
      assert_eq!(count, 2);
      assert_eq!(&bytes[..2], b"ab");
      drop(writer);
      assert_eq!(
        stream.Read(bytes.as_mut_ptr().cast(), 4, Some(&mut count)),
        S_FALSE
      );
      assert_eq!(count, 0);
      assert_eq!(
        stream.Read(std::ptr::null_mut(), 1, Some(&mut count)),
        E_POINTER
      );
    }
    cancel_view("com-read-test");
  }

  #[test]
  fn navigation_cancels_stream_producer() {
    let (body, mut writer) = StreamingBody::channel(4).unwrap();
    let stream = new("com-cancel-test", body.take_reader().unwrap());
    cancel_view("com-cancel-test");
    assert_eq!(
      writer.write_all(b"x").unwrap_err().kind(),
      std::io::ErrorKind::BrokenPipe
    );
    let mut byte = [0u8];
    unsafe {
      assert_eq!(stream.Read(byte.as_mut_ptr().cast(), 1, None), E_FAIL);
    }
  }
}
