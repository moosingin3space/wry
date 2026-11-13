// Copyright 2026 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

//! GIO binding for the platform-independent streaming transport.
//!
//! GPollableInputStream uses ring readiness notifications and GLib sources.
//! GIO async reads therefore wait in the main context instead of a worker thread.
//! The synchronous read implementation remains available for blocking callers.

use crate::streaming::{BodyReader, Cancellation};
use gtk::{
  gio::{self, prelude::*, subclass::prelude::*},
  glib::{self, translate::*},
};
use std::{
  io::Read,
  sync::{Arc, Mutex, OnceLock, Weak},
  task::{Wake, Waker},
};

mod imp {
  use super::*;

  #[derive(Default)]
  pub struct RingInputStream {
    pub(super) reader: Mutex<Option<BodyReader>>,
    #[cfg(test)]
    pub(super) blocking_reads: std::sync::atomic::AtomicUsize,
    pub(super) cancellation: OnceLock<Cancellation>,
  }

  #[glib::object_subclass]
  impl ObjectSubclass for RingInputStream {
    const NAME: &'static str = "WryRingInputStream";
    type Type = super::RingInputStream;
    type ParentType = gio::InputStream;
    type Interfaces = (super::Pollable,);
  }

  impl RingInputStream {
    fn cancel(&self) {
      if let Some(cancellation) = self.cancellation.get() {
        cancellation.cancel();
      }
    }
  }

  impl ObjectImpl for RingInputStream {
    fn dispose(&self) {
      self.cancel();
    }
  }

  impl InputStreamImpl for RingInputStream {
    fn read(
      &self,
      buffer: &mut [u8],
      cancellable: Option<&gio::Cancellable>,
    ) -> Result<usize, glib::Error> {
      #[cfg(test)]
      self
        .blocking_reads
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
      let cancellation = self.cancellation.get().unwrap().clone();
      // g_cancellable_connect handles cancellation racing with registration,
      // including an already-cancelled GCancellable.
      let handler = cancellable.and_then(|c| c.connect_cancelled(move |_| cancellation.cancel()));
      let result = self
        .reader
        .lock()
        .unwrap()
        .as_mut()
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
        .and_then(|reader| reader.read(buffer));
      if let (Some(cancellable), Some(handler)) = (cancellable, handler) {
        cancellable.disconnect_cancelled(handler);
      }
      result.map_err(|error| {
        let code = if error.kind() == std::io::ErrorKind::ConnectionAborted {
          gio::IOErrorEnum::Cancelled
        } else {
          gio::IOErrorEnum::Failed
        };
        glib::Error::new(code, &error.to_string())
      })
    }

    fn close(&self, _cancellable: Option<&gio::Cancellable>) -> Result<(), glib::Error> {
      // Cancel before taking the reader lock: an active read may hold it while
      // waiting for bytes. Cancellation wakes that read and the producer.
      self.cancel();
      self.reader.lock().unwrap().take();
      Ok(())
    }
  }
}

glib::wrapper! {
  pub struct RingInputStream(ObjectSubclass<imp::RingInputStream>) @extends gio::InputStream, @implements gio::PollableInputStream;
}

impl RingInputStream {
  pub(crate) fn new(reader: BodyReader) -> Self {
    let stream: Self = glib::Object::new();
    stream
      .imp()
      .cancellation
      .set(reader.cancellation())
      .unwrap();
    *stream.imp().reader.lock().unwrap() = Some(reader);
    stream
  }
}

// Local wrapper for the existing GIO interface. gio 0.18 exposes its consumer
// API but no IsImplementable implementation, which Rust's orphan rules prevent
// us from adding to gio::PollableInputStream itself.
glib::wrapper! {
  pub struct Pollable(Interface<gio::ffi::GPollableInputStream, gio::ffi::GPollableInputStreamInterface>)
    @requires gio::InputStream;
  match fn { type_ => || gio::ffi::g_pollable_input_stream_get_type(), }
}

// SAFETY: RingInputStream inherits GInputStream; these callbacks match the GIO
// interface ABI and only access our instance's synchronized Rust state.
unsafe impl IsImplementable<imp::RingInputStream> for Pollable {
  fn interface_init(iface: &mut glib::Interface<Self>) {
    let iface = iface.as_mut();
    iface.can_poll = Some(can_poll);
    iface.is_readable = Some(is_readable);
    iface.read_nonblocking = Some(read_nonblocking);
    iface.create_source = Some(create_source);
  }
}

unsafe fn implementation<'a>(
  stream: *mut gio::ffi::GPollableInputStream,
) -> &'a imp::RingInputStream {
  // SAFETY: the vtable is installed only on RingInputStream instances.
  unsafe { (&*(stream as *mut <imp::RingInputStream as ObjectSubclass>::Instance)).imp() }
}

unsafe extern "C" fn can_poll(_: *mut gio::ffi::GPollableInputStream) -> glib::ffi::gboolean {
  1
}

unsafe extern "C" fn is_readable(
  stream: *mut gio::ffi::GPollableInputStream,
) -> glib::ffi::gboolean {
  // Closed and cancelled streams are readable: the next read reports an error.
  unsafe {
    implementation(stream)
      .reader
      .lock()
      .unwrap()
      .as_ref()
      .is_none_or(|reader| reader.poll_ready(None))
      .into_glib()
  }
}

unsafe extern "C" fn read_nonblocking(
  stream: *mut gio::ffi::GPollableInputStream,
  buffer: *mut u8,
  count: usize,
  error: *mut *mut glib::ffi::GError,
) -> isize {
  // SAFETY: GIO provides a writable buffer of count bytes and an optional GError
  // out-pointer. Zero length must not require a non-null buffer.
  unsafe {
    if count == 0 {
      return 0;
    }
    let result = implementation(stream)
      .reader
      .lock()
      .unwrap()
      .as_mut()
      .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::ConnectionAborted))
      .and_then(|reader| reader.read_nonblocking(std::slice::from_raw_parts_mut(buffer, count)));
    match result {
      Ok(count) => count as isize,
      Err(io_error) => {
        let code = match io_error.kind() {
          std::io::ErrorKind::WouldBlock => gio::IOErrorEnum::WouldBlock,
          std::io::ErrorKind::ConnectionAborted => gio::IOErrorEnum::Cancelled,
          _ => gio::IOErrorEnum::Failed,
        };
        if !error.is_null() {
          *error = glib::Error::new(code, &io_error.to_string()).into_glib_ptr();
        }
        -1
      }
    }
  }
}

#[derive(Default)]
struct SourceContext(Mutex<Option<glib::MainContext>>);

struct SourceWake(Weak<SourceContext>);
impl Wake for SourceWake {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }
  fn wake_by_ref(self: &Arc<Self>) {
    if let Some(context) = self.0.upgrade() {
      if let Some(context) = context.0.lock().unwrap().as_ref() {
        context.wakeup();
      }
    }
  }
}

struct SourceData {
  stream: RingInputStream,
  context: Arc<SourceContext>,
  waker: Waker,
  disconnect: Option<Box<dyn FnOnce()>>,
}

#[repr(C)]
struct RingSource {
  parent: glib::ffi::GSource,
  data: *mut SourceData,
}

unsafe fn source_ready(source: *mut glib::ffi::GSource) -> glib::ffi::gboolean {
  // SAFETY: only our source functions receive this extended GSource, whose data
  // stays alive until finalize. The waker holds a Weak context, never a source
  // or stream reference, so the pending ring notification cannot form a cycle.
  unsafe {
    let data = &*(*(source as *mut RingSource)).data;
    let context = glib::ffi::g_source_get_context(source);
    if !context.is_null() {
      *data.context.0.lock().unwrap() = Some(from_glib_none(context));
    }
    data
      .stream
      .imp()
      .reader
      .lock()
      .unwrap()
      .as_ref()
      .is_none_or(|reader| reader.poll_ready(Some(&data.waker)))
      .into_glib()
  }
}

unsafe extern "C" fn source_prepare(
  source: *mut glib::ffi::GSource,
  timeout: *mut i32,
) -> glib::ffi::gboolean {
  unsafe {
    *timeout = -1;
    source_ready(source)
  }
}
unsafe extern "C" fn source_check(source: *mut glib::ffi::GSource) -> glib::ffi::gboolean {
  unsafe { source_ready(source) }
}
unsafe extern "C" fn source_dispatch(
  _: *mut glib::ffi::GSource,
  callback: glib::ffi::GSourceFunc,
  data: glib::ffi::gpointer,
) -> glib::ffi::gboolean {
  // The child has a regular GSourceFunc; the parent source handles the
  // GPollableSourceFunc callback ABI.
  unsafe { callback.map_or(0, |callback| callback(data)) }
}
unsafe extern "C" fn source_finalize(source: *mut glib::ffi::GSource) {
  // SAFETY: GIO calls finalize once, after it stops using the source.
  unsafe {
    let mut data = Box::from_raw((*(source as *mut RingSource)).data);
    if let Some(reader) = data.stream.imp().reader.lock().unwrap().as_ref() {
      reader.unregister_readiness(&data.waker);
    }
    if let Some(disconnect) = data.disconnect.take() {
      disconnect();
    }
  }
}

unsafe extern "C" fn source_continue(_: glib::ffi::gpointer) -> glib::ffi::gboolean {
  1
}

static SOURCE_FUNCS: glib::ffi::GSourceFuncs = glib::ffi::GSourceFuncs {
  prepare: Some(source_prepare),
  check: Some(source_check),
  dispatch: Some(source_dispatch),
  finalize: Some(source_finalize),
  closure_callback: None,
  closure_marshal: None,
};

unsafe extern "C" fn create_source(
  stream: *mut gio::ffi::GPollableInputStream,
  cancellable: *mut gio::ffi::GCancellable,
) -> *mut glib::ffi::GSource {
  // SAFETY: all pointers come from GIO. We return an owned parent GSource; it
  // retains the child and stream. The child owns exactly one boxed SourceData.
  unsafe {
    let object: gio::InputStream = from_glib_none(stream as *mut gio::ffi::GInputStream);
    let object = object.unsafe_cast::<RingInputStream>();
    let context = Arc::new(SourceContext::default());
    let waker = Waker::from(Arc::new(SourceWake(Arc::downgrade(&context))));
    let mut disconnect: Option<Box<dyn FnOnce()>> = None;
    if !cancellable.is_null() {
      let cancellable: gio::Cancellable = from_glib_none(cancellable);
      let cancel = object.imp().cancellation.get().unwrap().clone();
      if let Some(handler) = cancellable.connect_cancelled(move |_| cancel.cancel()) {
        disconnect = Some(Box::new(move || cancellable.disconnect_cancelled(handler)));
      }
    }
    let data = Box::new(SourceData {
      stream: object,
      context,
      waker,
      disconnect,
    });
    let child = glib::ffi::g_source_new(
      &SOURCE_FUNCS as *const _ as *mut _,
      std::mem::size_of::<RingSource>() as u32,
    );
    (*(child as *mut RingSource)).data = Box::into_raw(data);
    // Install a plain callback instead of g_source_set_dummy_callback: the
    // latter needs GClosure marshalling hooks that this child does not use.
    glib::ffi::g_source_set_callback(child, Some(source_continue), std::ptr::null_mut(), None);
    let source = gio::ffi::g_pollable_source_new(stream as *mut _);
    glib::ffi::g_source_add_child_source(source, child);
    glib::ffi::g_source_unref(child);
    source
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::streaming::StreamingBody;
  use std::{io::Write, sync::mpsc, thread, time::Duration};

  #[test]
  fn gio_cancellation_interrupts_idle_read() {
    let (body, mut writer) = StreamingBody::channel(4).unwrap();
    let reader = body.take_reader().unwrap();
    let cancellable = gio::Cancellable::new();
    let cancel = cancellable.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
      let stream = RingInputStream::new(reader);
      // Exercise the adapter even if cancellation wins the registration race,
      // rather than GIO's outer read() rejecting it before entering our code.
      tx.send(InputStreamImpl::read(
        stream.imp(),
        &mut [0; 4],
        Some(&cancellable),
      ))
      .unwrap();
    });
    cancel.cancel();
    let error = rx
      .recv_timeout(Duration::from_secs(2))
      .unwrap()
      .unwrap_err();
    assert!(error.matches(gio::IOErrorEnum::Cancelled));
    assert_eq!(
      writer.write_all(b"x").unwrap_err().kind(),
      std::io::ErrorKind::BrokenPipe
    );
  }

  #[test]
  fn gio_reports_producer_failure() {
    let (body, writer) = StreamingBody::channel(4).unwrap();
    let stream = RingInputStream::new(body.take_reader().unwrap());
    writer.fail(std::io::Error::other("producer failed"));
    let error = stream
      .read(&mut [0; 4], gio::Cancellable::NONE)
      .unwrap_err();
    assert!(error.matches(gio::IOErrorEnum::Failed));
    assert!(error.message().contains("producer failed"));
  }
  #[test]
  fn nonblocking_readiness_covers_data_eof_and_errors() {
    let (body, mut writer) = StreamingBody::channel(4).unwrap();
    let stream = RingInputStream::new(body.take_reader().unwrap());
    assert!(stream.can_poll());
    assert!(!stream.is_readable());
    let mut bytes = [0; 4];
    assert!(
      stream
        .read_nonblocking(&mut bytes, gio::Cancellable::NONE)
        .unwrap_err()
        .matches(gio::IOErrorEnum::WouldBlock)
    );
    writer.write_all(b"ab").unwrap();
    assert!(stream.is_readable());
    assert_eq!(
      stream
        .read_nonblocking(&mut bytes, gio::Cancellable::NONE)
        .unwrap(),
      2
    );
    assert_eq!(&bytes[..2], b"ab");
    assert!(!stream.is_readable());
    writer.fail(std::io::Error::other("failed"));
    assert!(stream.is_readable());
    assert!(
      stream
        .read_nonblocking(&mut bytes, gio::Cancellable::NONE)
        .unwrap_err()
        .matches(gio::IOErrorEnum::Failed)
    );

    let (body, writer) = StreamingBody::channel(1).unwrap();
    let stream = RingInputStream::new(body.take_reader().unwrap());
    drop(writer);
    assert!(stream.is_readable());
    assert_eq!(
      stream
        .read_nonblocking(&mut bytes, gio::Cancellable::NONE)
        .unwrap(),
      0
    );
  }

  // Exercise GIO's actual async API, not a Rust future wrapper over blocking
  // read. Test instrumentation rejects any use of the synchronous read vfunc.
  fn async_completion(
    action: impl FnOnce(crate::streaming::BodyWriter, gio::Cancellable),
  ) -> Result<glib::Bytes, glib::Error> {
    let context = glib::MainContext::new();
    context
      .with_thread_default(|| {
        let (body, writer) = StreamingBody::channel(4).unwrap();
        let stream = RingInputStream::new(body.take_reader().unwrap());
        let cancellable = gio::Cancellable::new();
        let main_loop = glib::MainLoop::new(Some(&context), false);
        let timeout_loop = main_loop.clone();
        let timeout = glib::timeout_source_new(
          Duration::from_secs(2),
          None,
          glib::Priority::DEFAULT,
          move || {
            timeout_loop.quit();
            glib::ControlFlow::Break
          },
        );
        timeout.attach(Some(&context));
        let (tx, rx) = mpsc::channel();
        let completion_loop = main_loop.clone();
        stream.read_bytes_async(
          4,
          glib::Priority::DEFAULT,
          Some(&cancellable),
          move |result| {
            tx.send(result).unwrap();
            completion_loop.quit();
          },
        );
        // A waiting stream must leave the context idle, not continually dispatch.
        for _ in 0..4 {
          if context.pending() {
            context.iteration(false);
          }
        }
        assert!(!context.pending());
        assert!(rx.try_recv().is_err());
        action(writer, cancellable);
        main_loop.run();
        timeout.destroy();
        assert_eq!(
          stream
            .imp()
            .blocking_reads
            .load(std::sync::atomic::Ordering::SeqCst),
          0
        );
        rx.try_recv().expect("GIO async read timed out")
      })
      .unwrap()
  }

  #[test]
  fn native_async_read_uses_pollable_source_without_blocking_read() {
    let result = async_completion(|mut writer, _| {
      writer.write_all(b"abc").unwrap();
    });
    assert_eq!(result.unwrap().as_ref(), b"abc");
  }

  #[test]
  fn native_async_read_wakes_on_eof_and_failure() {
    assert!(
      async_completion(|writer, _| drop(writer))
        .unwrap()
        .is_empty()
    );
    let result = async_completion(|writer, _| writer.fail(std::io::Error::other("failed")));
    assert!(result.unwrap_err().matches(gio::IOErrorEnum::Failed));
  }

  #[test]
  fn native_async_cancellation_releases_producer() {
    let result = async_completion(|mut writer, cancellable| {
      cancellable.cancel();
      assert_eq!(
        writer.write_all(b"x").unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
      );
    });
    assert!(result.unwrap_err().matches(gio::IOErrorEnum::Cancelled));
  }

  #[test]
  fn readiness_sources_are_independent_and_do_not_retain_stream_after_destruction() {
    let context = glib::MainContext::new();
    context
      .with_thread_default(|| {
        let (body, mut writer) = StreamingBody::channel(4).unwrap();
        let stream = RingInputStream::new(body.take_reader().unwrap());
        let weak = stream.downgrade();
        let calls = std::rc::Rc::new(std::cell::Cell::new(0));
        let sources: Vec<_> = (0..2)
          .map(|_| {
            let calls = calls.clone();
            let source = stream.create_source(
              gio::Cancellable::NONE,
              None,
              glib::Priority::DEFAULT,
              move |_| {
                calls.set(calls.get() + 1);
                glib::ControlFlow::Continue
              },
            );
            source.attach(Some(&context));
            source
          })
          .collect();
        context.iteration(false);
        assert_eq!(calls.get(), 0);
        writer.write_all(b"x").unwrap();
        context.iteration(false);
        assert_eq!(calls.get(), 2);
        // Level-triggered: readiness persists until the bytes are consumed.
        context.iteration(false);
        assert_eq!(calls.get(), 4);
        stream
          .read_nonblocking(&mut [0], gio::Cancellable::NONE)
          .unwrap();
        context.iteration(false);
        assert_eq!(calls.get(), 4);
        for source in sources {
          source.destroy();
        }
        drop(stream);
        assert!(weak.upgrade().is_none());
        assert_eq!(
          writer.write_all(b"x").unwrap_err().kind(),
          std::io::ErrorKind::BrokenPipe
        );
      })
      .unwrap();
  }
}
