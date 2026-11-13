//! Main-queue scheme-task pump. Only identifiers and byte buffers cross threads.
use super::{WEBVIEW_STATE, WryWebView};
use crate::streaming::BodyReader;
use dispatch2::DispatchQueue;
use http::{
  Response,
  header::{CONTENT_LENGTH, TRANSFER_ENCODING},
};
use objc2::{AllocAnyThread, rc::Retained, runtime::ProtocolObject};
use objc2_foundation::{
  NSData, NSError, NSHTTPURLResponse, NSMutableDictionary, NSString, NSURL, NSUUID,
};
use objc2_web_kit::WKURLSchemeTask;
use std::{
  borrow::Cow,
  cell::{Cell, RefCell},
  collections::HashMap,
  panic::AssertUnwindSafe,
  rc::Rc,
  sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
  },
  task::{Context, Poll, Wake, Waker},
};

#[derive(Clone, Copy)]
pub(super) struct Handle {
  key: usize,
  generation: u64,
}
struct Schedule {
  handle: Handle,
  queued: AtomicBool,
}
impl Schedule {
  fn queue(self: &Arc<Self>) {
    if !self.queued.swap(true, Ordering::AcqRel) {
      let schedule = self.clone();
      DispatchQueue::main().exec_async(move || {
        schedule.queued.store(false, Ordering::Release);
        pump(schedule.handle);
      });
    }
  }
}
impl Wake for Schedule {
  fn wake(self: Arc<Self>) {
    self.queue();
  }
}
struct Task {
  view_id: String,
  view: Retained<WryWebView>,
  task: Retained<ProtocolObject<dyn WKURLSchemeTask>>,
  uuid: Retained<NSUUID>,
  url: Retained<NSURL>,
  handle: Handle,
  stopped: Cell<bool>,
  reader: RefCell<Option<BodyReader>>,
  schedule: Arc<Schedule>,
}
thread_local! { static TASKS: RefCell<HashMap<usize, Rc<Task>>> = RefCell::new(HashMap::new()); }
static GENERATION: AtomicU64 = AtomicU64::new(1);

pub(super) fn register(
  view_id: String,
  view: Retained<WryWebView>,
  task: Retained<ProtocolObject<dyn WKURLSchemeTask>>,
  key: usize,
  uuid: Retained<NSUUID>,
  url: Retained<NSURL>,
) -> Handle {
  let handle = Handle {
    key,
    generation: GENERATION.fetch_add(1, Ordering::Relaxed),
  };
  let task = Rc::new(Task {
    view_id,
    view,
    task,
    uuid,
    url,
    handle,
    stopped: Cell::new(false),
    reader: RefCell::new(None),
    schedule: Arc::new(Schedule {
      handle,
      queued: AtomicBool::new(false),
    }),
  });
  let old = TASKS.with(|tasks| tasks.borrow_mut().insert(key, task));
  if let Some(old) = old {
    old.cancel();
  }
  handle
}
fn lookup(handle: Handle) -> Option<Rc<Task>> {
  TASKS.with(|tasks| {
    tasks
      .borrow()
      .get(&handle.key)
      .filter(|t| t.handle.generation == handle.generation)
      .cloned()
  })
}
impl Task {
  fn valid(&self) -> bool {
    !self.stopped.get()
      && WEBVIEW_STATE.read().unwrap().contains_key(&self.view_id)
      && self.view.get_custom_task_uuid(self.handle.key).as_ref() == Some(&self.uuid)
  }
  fn cancel(&self) {
    self.stopped.set(true);
    self.reader.borrow_mut().take();
  }
  fn call(&self, callback: impl FnOnce()) -> bool {
    self.valid() && objc2::exception::catch(AssertUnwindSafe(callback)).is_ok()
  }
}
fn remove(handle: Handle) {
  if let Some(task) = lookup(handle) {
    task.cancel();
    if task.view.get_custom_task_uuid(handle.key).as_ref() == Some(&task.uuid) {
      task.view.remove_custom_task_key(handle.key);
    }
    TASKS.with(|tasks| tasks.borrow_mut().remove(&handle.key));
  }
}
pub(super) fn stop(key: usize) {
  let task = TASKS.with(|tasks| tasks.borrow().get(&key).cloned());
  if let Some(task) = task {
    remove(task.handle);
  }
}
pub(super) fn close_view(id: &str) {
  let handles: Vec<_> = TASKS.with(|tasks| {
    tasks
      .borrow()
      .values()
      .filter(|t| t.view_id == id)
      .map(|t| t.handle)
      .collect()
  });
  for handle in handles {
    remove(handle);
  }
}
pub(super) fn respond(handle: Handle, response: Response<Cow<'static, [u8]>>) {
  DispatchQueue::main().exec_async(move || begin(handle, response));
}
fn begin(handle: Handle, mut response: Response<Cow<'static, [u8]>>) {
  let Some(task) = lookup(handle) else {
    return;
  };
  if !task.valid() {
    remove(handle);
    return;
  }
  let reader = response
    .extensions_mut()
    .remove::<crate::streaming::StreamingBody>()
    .and_then(|body| body.take_reader());
  let streaming = reader.is_some();
  if streaming {
    response.headers_mut().remove(CONTENT_LENGTH);
    response.headers_mut().remove(TRANSFER_ENCODING);
  } else {
    let length = response.body().len();
    response.headers_mut().insert(CONTENT_LENGTH, length.into());
  }
  let headers = NSMutableDictionary::new();
  for (key, value) in response.headers() {
    if let Ok(value) = value.to_str() {
      headers.insert(
        &*NSString::from_str(key.as_str()),
        &*NSString::from_str(value),
      );
    }
  }
  let native = NSHTTPURLResponse::initWithURL_statusCode_HTTPVersion_headerFields(
    NSHTTPURLResponse::alloc(),
    &task.url,
    response.status().as_u16() as isize,
    Some(&NSString::from_str("HTTP/1.1")),
    Some(&headers),
  );
  let Some(native) = native else {
    finish_error(&task);
    return;
  };
  // Publish the reader before calling WebKit: a reentrant stop must cancel it.
  *task.reader.borrow_mut() = reader;
  if !task.call(|| unsafe { task.task.didReceiveResponse(&native) }) {
    remove(handle);
    return;
  }
  if streaming {
    task.schedule.queue();
  } else {
    let data = NSData::with_bytes(response.body());
    if task.call(|| unsafe { task.task.didReceiveData(&data) }) {
      task.call(|| unsafe { task.task.didFinish() });
    }
    remove(handle);
  }
}
fn finish_error(task: &Task) {
  let error = unsafe {
    NSError::errorWithDomain_code_userInfo(&NSString::from_str("WryStreamingError"), 1, None)
  };
  task.call(|| unsafe { task.task.didFailWithError(&error) });
  remove(task.handle);
}
fn pump(handle: Handle) {
  let Some(task) = lookup(handle) else {
    return;
  };
  if !task.valid() {
    remove(handle);
    return;
  }
  let mut bytes = [0; 16 * 1024];
  let waker = Waker::from(task.schedule.clone());
  let result = {
    let mut reader = task.reader.borrow_mut();
    let Some(reader) = reader.as_mut() else {
      return;
    };
    reader.poll_read(&mut Context::from_waker(&waker), &mut bytes)
  };
  match result {
    Poll::Pending => (),
    Poll::Ready(Ok(0)) => {
      task.call(|| unsafe { task.task.didFinish() });
      remove(handle);
    }
    Poll::Ready(Ok(count)) => {
      let data = NSData::with_bytes(&bytes[..count]);
      if task.call(|| unsafe { task.task.didReceiveData(&data) }) && task.valid() {
        task.schedule.queue();
      } else {
        remove(handle);
      }
    }
    Poll::Ready(Err(_)) => finish_error(&task),
  }
}
