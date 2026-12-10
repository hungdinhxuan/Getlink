use std::cell::RefCell;
use std::error::Error;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use reqwest::Url;
use tao::{
    dpi::LogicalSize,
    event::{Event, WindowEvent},
    event_loop::{ControlFlow, EventLoopBuilder},
    platform::{
        run_return::EventLoopExtRunReturn,
        windows::{EventLoopBuilderExtWindows, WindowBuilderExtWindows},
    },
    window::WindowBuilder,
};
use webview2_com::{
    CallDevToolsProtocolMethodCompletedHandler, CoTaskMemPWSTR, DownloadStartingEventHandler,
    Microsoft::Web::WebView2::Win32::{
        COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON, COREWEBVIEW2_DOWNLOAD_STATE,
        COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED, COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS,
        COREWEBVIEW2_PERMISSION_KIND, COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS,
        COREWEBVIEW2_PERMISSION_STATE_ALLOW, ICoreWebView2, ICoreWebView2_4,
        ICoreWebView2DownloadOperation, ICoreWebView2DownloadStartingEventArgs,
        ICoreWebView2PermissionRequestedEventArgs3,
    },
    PermissionRequestedEventHandler,
};
use windows_core::{HSTRING, Interface, PWSTR};
use wry::{
    NewWindowResponse, WebContext, WebView, WebViewBuilder, WebViewBuilderExtWindows,
    WebViewExtWindows,
};

use crate::{
    downloads::{Plan, Progress, Summary, read_prefix, safe_name},
    mirrors::Part,
    resume,
};

const HOST: &str = "fuckingfast.co";
const FILE_HOST: &str = "dl.fuckingfast.co";
const POLL: Duration = Duration::from_millis(450);
const CLICK_DELAY: Duration = Duration::from_secs(12);
const REOPEN_DELAY: Duration = Duration::from_secs(15);
const START_TIMEOUT: Duration = Duration::from_secs(60);
const VERIFICATION_DELAY: Duration = Duration::from_secs(4);
const VERIFICATION_TIMEOUT: Duration = Duration::from_secs(300);

struct FileTask {
    part: Part,
    id: String,
    name: String,
    target: PathBuf,
    staging: PathBuf,
}

impl FileTask {
    fn new(part: &Part, folder: &Path, temporary: &Path) -> Result<Self, Box<dyn Error>> {
        let id = part
            .url
            .path_segments()
            .and_then(Iterator::last)
            .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
            .filter(|_| part.url.scheme() == "https" && part.url.host_str() == Some(HOST))
            .ok_or("URL của part FuckingFast không hợp lệ.")?;
        let name = safe_name(
            part.name
                .as_deref()
                .ok_or("Link FuckingFast thiếu tên part.")?,
        )?;
        Ok(Self {
            part: part.clone(),
            id: id.into(),
            name: name.into(),
            target: folder.join(name),
            staging: temporary.join(name),
        })
    }

    fn finish(&self, expected: Option<u64>) -> Result<bool, Box<dyn Error>> {
        validate_file(&self.staging, expected, &self.name)?;
        let mut file = File::open(&self.staging)?;
        let total = file.metadata()?.len();
        let mut prefix = [0; resume::PREFIX_BYTES];
        let length = read_prefix(&mut file, &mut prefix)?;
        drop(file);
        let existing = resume::check_existing(&self.target, total, &prefix[..length])?;
        Ok(resume::install(
            tempfile::TempPath::try_from_path(&self.staging)?,
            &self.target,
            existing,
        )?)
    }
}

enum Starting {
    Transfer(ICoreWebView2DownloadOperation),
    Existing,
    Error(String),
}

#[derive(Default)]
struct DownloadSlot {
    task: Option<Rc<FileTask>>,
    started: bool,
    result: Option<Starting>,
}

fn install_download_permission_handler(
    core: &ICoreWebView2,
    slot: Rc<RefCell<DownloadSlot>>,
) -> windows_core::Result<()> {
    let handler = PermissionRequestedEventHandler::create(Box::new(move |_, args| {
        let pending = {
            let slot = slot.borrow();
            slot.task.is_some() && !slot.started
        };
        if let Some(args) = args
            && pending
        {
            let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
            unsafe { args.PermissionKind(&mut kind)? };
            if kind == COREWEBVIEW2_PERMISSION_KIND_MULTIPLE_AUTOMATIC_DOWNLOADS {
                let mut uri = PWSTR::null();
                unsafe { args.Uri(&mut uri)? };
                if Url::parse(&CoTaskMemPWSTR::from(uri).to_string())
                    .is_ok_and(is_download_permission_origin)
                {
                    if let Ok(request) = args.cast::<ICoreWebView2PermissionRequestedEventArgs3>() {
                        unsafe { request.SetSavesInProfile(false)? };
                    }
                    unsafe { args.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)? };
                }
            }
        }
        Ok(())
    }));
    unsafe { core.add_PermissionRequested(&handler, &mut Default::default()) }
}

fn install_download_handler(
    core: &ICoreWebView2,
    slot: Rc<RefCell<DownloadSlot>>,
) -> windows_core::Result<()> {
    let core: ICoreWebView2_4 = core.cast()?;
    let handler = DownloadStartingEventHandler::create(Box::new(move |_, args| {
        if let Some(args) = args {
            let mut slot = slot.borrow_mut();
            if let Some(task) = slot.task.as_ref().filter(|_| !slot.started).cloned() {
                match accept_download(&args, &task) {
                    Ok(Some(result)) => {
                        slot.started = true;
                        slot.result = Some(result);
                    }
                    Ok(None) => unsafe { args.SetCancel(true)? },
                    Err(error) => {
                        slot.started = true;
                        slot.result = Some(Starting::Error(error.to_string()));
                        unsafe { args.SetCancel(true)? };
                    }
                }
            } else {
                unsafe { args.SetCancel(true)? };
            }
        }
        Ok(())
    }));
    // WebView2 owns the event handler until its controller is closed.
    unsafe { core.add_DownloadStarting(&handler, &mut Default::default()) }
}

fn accept_download(
    args: &ICoreWebView2DownloadStartingEventArgs,
    task: &FileTask,
) -> Result<Option<Starting>, Box<dyn Error>> {
    let operation = unsafe { args.DownloadOperation()? };
    let mut uri = PWSTR::null();
    unsafe { operation.Uri(&mut uri)? };
    let url = Url::parse(&CoTaskMemPWSTR::from(uri).to_string())?;
    if !allowed_file_url(&url) {
        return Ok(None);
    }

    let mut file_path = PWSTR::null();
    unsafe { args.ResultFilePath(&mut file_path)? };
    let name = PathBuf::from(CoTaskMemPWSTR::from(file_path).to_string());
    if !name
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.eq_ignore_ascii_case(&task.name))
    {
        return Ok(None);
    }

    if task.target.try_exists()?
        && let Some(expected) = transfer_progress(&operation)?.1
    {
        let file = task.target.symlink_metadata()?;
        if !file.is_file() || file.len() > expected {
            return Err(resume::conflict(&task.target).into());
        }
        if file.len() == expected {
            validate_file(&task.target, Some(expected), &task.name)
                .map_err(|_| resume::conflict(&task.target))?;
            unsafe { args.SetCancel(true)? };
            return Ok(Some(Starting::Existing));
        }
    }

    unsafe {
        args.SetResultFilePath(&HSTRING::from(task.staging.as_os_str()))?;
        args.SetHandled(true)?;
    }
    Ok(Some(Starting::Transfer(operation)))
}

fn allowed_file_url(url: &Url) -> bool {
    url.scheme() == "https" && matches!(url.host_str(), Some(HOST | FILE_HOST))
}

fn is_download_permission_origin(url: Url) -> bool {
    url.port().is_none() && allowed_file_url(&url)
}

fn validate_file(path: &Path, expected: Option<u64>, name: &str) -> io::Result<()> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    if length == 0 || expected.is_some_and(|expected| expected != length) {
        return Err(io::Error::other(
            "Kích thước tệp chưa khớp với dữ liệu máy chủ báo.",
        ));
    }
    if name.to_ascii_lowercase().ends_with(".rar") {
        let mut header = [0; 7];
        file.read_exact(&mut header)?;
        if !header.starts_with(b"Rar!\x1a\x07") || !matches!(header[6], 0 | 1) {
            return Err(io::Error::other(
                "Dữ liệu trình duyệt nhận được không có chữ ký RAR.",
            ));
        }
    }
    Ok(())
}

fn transfer_progress(
    operation: &ICoreWebView2DownloadOperation,
) -> windows_core::Result<(u64, Option<u64>)> {
    let (mut received, mut total) = (0, 0);
    unsafe {
        operation.BytesReceived(&mut received)?;
        operation.TotalBytesToReceive(&mut total)?;
    }
    Ok((received.max(0) as u64, (total > 0).then_some(total as u64)))
}

// Probe only the requested file page. Cloudflare pages are left for the browser or user.
const PAGE_PROBE: &str = r#"(() => {
    if (location.hostname !== 'fuckingfast.co') return null;
    if (document.querySelector('#challenge-form') || /just a moment|verify.*human/i.test(document.title) ||
        [...document.querySelectorAll('iframe[src*="challenges.cloudflare.com"]')].some(frame =>
            frame.getBoundingClientRect().width > 40 && getComputedStyle(frame).visibility === 'visible')) return 'verify';
    if (location.pathname.split('/').filter(Boolean).at(-1) !== __PART_ID__) return null;
    const button = [...document.querySelectorAll('a, button')].find(el =>
        el.textContent.trim().toUpperCase() === 'DOWNLOAD' && !el.matches(':disabled,[aria-disabled="true"]') && el.getClientRects().length);
    if (!button) return /file (not found|unavailable)|file (was |has been )?(deleted|removed)/i.test(document.title + ' ' + (document.body?.innerText ?? '').slice(0, 1200)) ? 'missing' : 'opening';
    button.scrollIntoView({block: 'center'});
    const bounds = button.getBoundingClientRect();
    const x = bounds.x + bounds.width / 2, y = bounds.y + bounds.height / 2;
    return button.contains(document.elementFromPoint(x, y)) ? [x, y] : 'opening';
})()"#;

fn dispatch_mouse(
    core: &ICoreWebView2,
    x: f64,
    y: f64,
    phase: &str,
) -> windows_core::Result<Receiver<windows_core::Result<()>>> {
    let method = HSTRING::from("Input.dispatchMouseEvent");
    let payload = HSTRING::from(
        serde_json::json!({"type": phase, "x": x, "y": y, "button": "left", "clickCount": 1})
            .to_string(),
    );
    let (send, reply) = mpsc::channel();
    let callback =
        CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |status, _| {
            let _ = send.send(status);
            Ok(())
        }));
    unsafe { core.CallDevToolsProtocolMethod(&method, &payload, &callback)? };
    Ok(reply)
}

enum DownloadClick {
    Press(f64, f64, Receiver<windows_core::Result<()>>),
    Release(Receiver<windows_core::Result<()>>),
}

impl DownloadClick {
    fn poll(self, core: &ICoreWebView2) -> Result<Option<Self>, Box<dyn Error>> {
        let reply = match &self {
            Self::Press(_, _, reply) | Self::Release(reply) => reply,
        };
        match reply.try_recv() {
            Err(TryRecvError::Empty) => return Ok(Some(self)),
            Err(TryRecvError::Disconnected) => {
                return Err("WebView2 không xác nhận cú bấm tải.".into());
            }
            Ok(Err(error)) => {
                return Err(format!("WebView2 không thực hiện được cú bấm tải: {error}").into());
            }
            Ok(Ok(())) => {}
        }
        // WebView2 may process two asynchronous CDP input calls out of order.
        if let Self::Press(x, y, _) = self {
            return Ok(Some(Self::Release(dispatch_mouse(
                core,
                x,
                y,
                "mouseReleased",
            )?)));
        }
        Ok(None)
    }
}

enum Step {
    Waiting,
    Complete,
    Existing,
    Missing,
}

enum StartAction {
    Wait,
    Click(f64, f64),
    Reopen,
    TimedOut,
}

#[derive(Default)]
struct StartAttempts {
    clicks: u8,
    last_click: Option<Instant>,
    reopened: bool,
}

impl StartAttempts {
    fn action(&self, now: Instant, button: Option<(f64, f64)>) -> StartAction {
        let elapsed = self.last_click.map(|time| now.duration_since(time));
        if elapsed.is_some_and(|elapsed| elapsed >= REOPEN_DELAY) {
            return if self.reopened {
                StartAction::TimedOut
            } else {
                StartAction::Reopen
            };
        }
        if let Some((x, y)) = button
            && self.clicks < 2
            && elapsed.is_none_or(|elapsed| elapsed >= CLICK_DELAY)
        {
            return StartAction::Click(x, y);
        }
        StartAction::Wait
    }
}

#[derive(Clone, Copy)]
enum StartWait {
    Download(Instant),
    Verification(Instant),
}

impl StartWait {
    fn observe(&mut self, now: Instant, verification: bool) {
        match (*self, verification) {
            (Self::Download(_), true) => *self = Self::Verification(now),
            (Self::Verification(_), false) => *self = Self::Download(now),
            _ => {}
        }
    }

    fn timeout(self, now: Instant) -> Option<&'static str> {
        let (since, limit, message) = match self {
            Self::Download(since) => (
                since,
                START_TIMEOUT,
                "Trình duyệt chưa bắt đầu tải sau 60 giây.",
            ),
            Self::Verification(since) => (
                since,
                VERIFICATION_TIMEOUT,
                "Đã hết 5 phút chờ xác minh Cloudflare.",
            ),
        };
        (now.duration_since(since) >= limit).then_some(message)
    }
}

struct ActivePart {
    task: Rc<FileTask>,
    start_wait: StartWait,
    last_poll: Instant,
    start_attempts: StartAttempts,
    click: Option<DownloadClick>,
    probe: Option<Receiver<serde_json::Value>>,
    operation: Option<ICoreWebView2DownloadOperation>,
    progress: Progress,
}

impl ActivePart {
    fn new(
        task: Rc<FileTask>,
        current: usize,
        count: usize,
        slot: &RefCell<DownloadSlot>,
        view: &WebView,
    ) -> wry::Result<Self> {
        *slot.borrow_mut() = DownloadSlot {
            task: Some(task.clone()),
            ..Default::default()
        };
        view.load_url(task.part.url.as_str())?;
        let now = Instant::now();
        Ok(Self {
            start_wait: StartWait::Download(now),
            last_poll: now,
            start_attempts: StartAttempts::default(),
            click: None,
            probe: Default::default(),
            operation: None,
            progress: Progress {
                current,
                count,
                name: task.name.clone(),
                status: Some("Đang mở trang tải trong trình duyệt…"),
                ..Default::default()
            },
            task,
        })
    }

    fn update(
        &mut self,
        core: &ICoreWebView2,
        view: &WebView,
        slot: &RefCell<DownloadSlot>,
    ) -> Result<Step, Box<dyn Error>> {
        let elapsed = self.last_poll.elapsed().as_secs_f64().max(0.001);
        self.last_poll = Instant::now();
        if let Some(started) = slot.borrow_mut().result.take() {
            match started {
                Starting::Transfer(operation) => self.operation = Some(operation),
                Starting::Existing => return Ok(Step::Existing),
                Starting::Error(error) => return Err(error.into()),
            }
        }
        if let Some(operation) = &self.operation {
            let (bytes, total) = transfer_progress(operation)?;
            self.progress.total = total;
            self.progress.status = None;
            self.progress.bytes_per_second =
                bytes.saturating_sub(self.progress.bytes) as f64 / elapsed;
            self.progress.bytes = bytes;
            let mut state = COREWEBVIEW2_DOWNLOAD_STATE::default();
            unsafe { operation.State(&mut state)? };
            if state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                return Ok(Step::Waiting);
            }
            if state != COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                unsafe { operation.InterruptReason(&mut reason)? };
                return Err(format!("Trình duyệt dừng tải (mã WebView2 {}).", reason.0).into());
            }
            return Ok(if self.task.finish(total.or(Some(bytes)))? {
                Step::Complete
            } else {
                Step::Existing
            });
        }

        let now = self.last_poll;
        let probe = if let Some(receiver) = self.probe.take() {
            match receiver.try_recv() {
                Ok(value) => Some(value),
                Err(TryRecvError::Empty) => {
                    self.probe = Some(receiver);
                    None
                }
                Err(TryRecvError::Disconnected) => None,
            }
        } else {
            None
        };
        let mut button = None;
        if let Some(probe) = probe {
            if !probe.is_null() {
                self.start_wait.observe(now, probe == "verify");
            }
            if probe == "verify" {
                self.start_attempts.clicks = 0;
                self.start_attempts.last_click = None;
                self.click = None;
            }
            if probe == "missing" {
                return Ok(Step::Missing);
            }
            if self.show_verification() {
                self.progress.status =
                    Some("Đang chờ xác minh Cloudflare trong cửa sổ trình duyệt…");
            } else if probe.is_array() {
                self.progress.status = Some("Đang chờ trình duyệt bắt đầu tải…");
                button = probe[0].as_f64().zip(probe[1].as_f64());
            } else {
                self.progress.status = Some("Đang mở trang tải trong trình duyệt…");
            }
        }
        if let Some(error) = self.start_wait.timeout(now) {
            return Err(error.into());
        }
        if let StartWait::Download(_) = self.start_wait {
            if let Some(click) = self.click.take() {
                self.click = click.poll(core)?;
            }
            let button = button.filter(|_| self.click.is_none());
            match self.start_attempts.action(now, button) {
                StartAction::Wait => {}
                StartAction::Click(x, y) => {
                    self.click = Some(DownloadClick::Press(
                        x,
                        y,
                        dispatch_mouse(core, x, y, "mousePressed")?,
                    ));
                    self.start_attempts.clicks += 1;
                    self.start_attempts.last_click = Some(now);
                }
                StartAction::Reopen => {
                    self.reopen(core, view)?;
                    self.start_attempts = StartAttempts {
                        reopened: true,
                        ..Default::default()
                    };
                    self.probe = None;
                    self.click = None;
                    self.progress.status = Some("Đang mở lại trang tải trong trình duyệt…");
                    return Ok(Step::Waiting);
                }
                StartAction::TimedOut => {
                    return Err(
                        "Trình duyệt chưa bắt đầu tải sau khi Getlink đã mở lại trang.".into(),
                    );
                }
            }
        }
        if self.probe.is_some() {
            return Ok(Step::Waiting);
        }
        let (send, receive) = mpsc::channel();
        let script = PAGE_PROBE.replace("__PART_ID__", &serde_json::to_string(&self.task.id)?);
        view.evaluate_script_with_callback(&script, move |value| {
            let _ = send.send(serde_json::from_str(&value).unwrap_or(serde_json::Value::Null));
        })?;
        self.probe = Some(receive);
        Ok(Step::Waiting)
    }

    fn reopen(&self, core: &ICoreWebView2, view: &WebView) -> Result<(), Box<dyn Error>> {
        let mut source = PWSTR::null();
        unsafe { core.Source(&mut source)? };
        let current = Url::parse(&CoTaskMemPWSTR::from(source).to_string()).ok();
        unsafe { core.Stop()? };
        if current.is_some_and(|url| {
            url.origin() == self.task.part.url.origin() && url.path() == self.task.part.url.path()
        }) {
            unsafe { core.Reload()? };
        } else {
            view.load_url(self.task.part.url.as_str())?;
        }
        Ok(())
    }

    fn show_verification(&self) -> bool {
        self.operation.is_none()
            && matches!(self.start_wait, StartWait::Verification(since) if since.elapsed() >= VERIFICATION_DELAY)
    }

    fn cancel(&self) {
        if let Some(operation) = &self.operation {
            let _ = unsafe { operation.Cancel() };
        }
    }
}

pub fn download_all(
    plan: Plan<'_>,
    folder: &Path,
    cancel: &AtomicBool,
    summary: &mut Summary,
    mut report: impl FnMut(&Progress),
) -> Result<(), Box<dyn Error>> {
    let folder = std::path::absolute(folder)?;
    let temporary = tempfile::Builder::new()
        .prefix(".getlink-browser-")
        .tempdir_in(&folder)?;
    let mut pending = plan.pending.into_iter();
    let Some((first, first_part)) = pending.next() else {
        return Ok(());
    };
    report(&Progress {
        current: first,
        count: plan.count,
        name: first_part.name.clone().unwrap_or_default(),
        status: Some("Đang khởi động trình duyệt…"),
        ..Default::default()
    });

    let mut events = EventLoopBuilder::new().with_any_thread(true).build();
    let window = WindowBuilder::new()
        // Winit and Tao use the same default Win32 class with incompatible callbacks.
        .with_window_classname("Getlink Download Browser")
        .with_title("Getlink · Xác minh Cloudflare")
        .with_inner_size(LogicalSize::new(840.0, 640.0))
        .with_visible(false)
        .with_focused(false)
        .build(&events)?;
    let profile = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or("Thiếu thư mục dữ liệu ứng dụng Windows.")?
        .join("Getlink")
        .join("WebView2");
    let mut context = WebContext::new(Some(profile));
    let view = WebViewBuilder::new_with_web_context(&mut context)
        .with_additional_browser_args("")
        .with_navigation_handler(|url| {
            Url::parse(&url)
                .ok()
                .is_some_and(|url| allowed_file_url(&url))
        })
        .with_new_window_req_handler(|_, _| NewWindowResponse::Deny)
        .build(&window)
        .map_err(|error| format!("Không mở được trình duyệt WebView2: {error}"))?;
    let core = unsafe { view.controller().CoreWebView2()? };
    let slot = Rc::new(RefCell::new(DownloadSlot::default()));
    install_download_permission_handler(&core, slot.clone())?;
    install_download_handler(&core, slot.clone())?;

    let start = |number, part| -> Result<ActivePart, Box<dyn Error>> {
        let task = Rc::new(FileTask::new(part, &folder, temporary.path())?);
        Ok(ActivePart::new(task, number, plan.count, &slot, &view)?)
    };
    let mut verification_visible = false;
    let mut active = start(first, first_part)?;
    report(&active.progress);
    events.run_return(|event, _, flow| {
        *flow = ControlFlow::WaitUntil(active.last_poll + POLL);
        if cancel.load(Ordering::Relaxed)
            || matches!(
                event,
                Event::WindowEvent {
                    event: WindowEvent::CloseRequested,
                    ..
                }
            )
        {
            active.cancel();
            summary.cancelled = true;
            *flow = ControlFlow::Exit;
            return;
        }
        if !matches!(event, Event::MainEventsCleared) || active.last_poll.elapsed() < POLL {
            return;
        }
        let step = active.update(&core, &view, &slot);
        let show_verification = matches!(step, Ok(Step::Waiting)) && active.show_verification();
        if verification_visible != show_verification {
            window.set_visible(show_verification);
            verification_visible = show_verification;
        }
        report(&active.progress);
        match step {
            Ok(Step::Waiting) => {
                *flow = ControlFlow::WaitUntil(active.last_poll + POLL);
                return;
            }
            Ok(Step::Complete) => summary.completed += 1,
            Ok(Step::Existing) => summary.existing += 1,
            Ok(Step::Missing) => {
                summary.first_error = Some("Máy chủ báo không tìm thấy tệp.".into());
                *flow = ControlFlow::Exit;
                return;
            }
            Err(error) => {
                active.cancel();
                summary.first_error = Some(error.to_string());
                *flow = ControlFlow::Exit;
                return;
            }
        }
        let _ = resume::record(&folder, &active.task.part, &active.task.name);
        let Some((number, part)) = pending.next() else {
            summary.next = None;
            *flow = ControlFlow::Exit;
            return;
        };
        summary.next = Some(number);
        match start(number, part) {
            Ok(next) => {
                active = next;
                report(&active.progress);
                *flow = ControlFlow::WaitUntil(active.last_poll + POLL);
            }
            Err(error) => {
                summary.first_error = Some(error.to_string());
                *flow = ControlFlow::Exit;
            }
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_download_permission_is_limited_to_the_mirror_origins() {
        for (url, expected) in [
            ("https://fuckingfast.co/", true),
            ("https://dl.fuckingfast.co/", true),
            ("http://fuckingfast.co/", false),
            ("https://fuckingfast.co:444/", false),
            ("https://fuckingfast.co.example.com/", false),
            ("https://challenges.cloudflare.com/", false),
        ] {
            assert_eq!(
                is_download_permission_origin(Url::parse(url).unwrap()),
                expected,
                "{url}"
            );
        }
    }

    #[test]
    fn reopens_an_unresponsive_download_page_once() {
        let now = Instant::now();
        let button = Some((10.0, 20.0));
        let mut attempts = StartAttempts::default();
        assert!(matches!(
            attempts.action(now, button),
            StartAction::Click(..)
        ));
        attempts.clicks = 1;
        attempts.last_click = Some(now);
        assert!(matches!(attempts.action(now, button), StartAction::Wait));
        assert!(matches!(
            attempts.action(now + CLICK_DELAY, button),
            StartAction::Click(..)
        ));
        attempts.clicks = 2;
        attempts.last_click = Some(now + CLICK_DELAY);
        let deadline = now + CLICK_DELAY + REOPEN_DELAY;
        assert!(matches!(
            attempts.action(deadline, None),
            StartAction::Reopen
        ));
        let reopened = StartAttempts {
            reopened: true,
            ..Default::default()
        };
        assert!(matches!(
            reopened.action(deadline, button),
            StartAction::Click(..)
        ));
        let retried = StartAttempts {
            clicks: 1,
            last_click: Some(deadline),
            ..reopened
        };
        assert!(matches!(
            retried.action(deadline + REOPEN_DELAY, None),
            StartAction::TimedOut
        ));
    }

    #[test]
    fn gives_download_start_and_cloudflare_their_own_deadlines() {
        let now = Instant::now();
        let mut wait = StartWait::Download(now);
        let first_minute = now + Duration::from_secs(60);
        assert!(wait.timeout(first_minute - POLL).is_none());
        assert_eq!(
            wait.timeout(first_minute),
            Some("Trình duyệt chưa bắt đầu tải sau 60 giây.")
        );

        let verification = now + Duration::from_secs(55);
        wait.observe(verification, true);
        wait.observe(first_minute, true);
        let verification_deadline = verification + Duration::from_secs(300);
        assert!(wait.timeout(verification_deadline - POLL).is_none());
        assert_eq!(
            wait.timeout(verification_deadline),
            Some("Đã hết 5 phút chờ xác minh Cloudflare.")
        );

        let verified = verification + Duration::from_secs(180);
        wait.observe(verified, false);
        wait.observe(verified + Duration::from_secs(30), false);
        assert!(wait.timeout(verified + Duration::from_secs(59)).is_none());
        assert!(wait.timeout(verified + Duration::from_secs(60)).is_some());
    }

    #[test]
    fn commits_validated_parts_without_replacing_existing_destination() {
        let folder = tempfile::tempdir().unwrap();
        let temporary = tempfile::tempdir_in(folder.path()).unwrap();
        let part = Part {
            url: Url::parse("https://fuckingfast.co/test123#game.part01.rar").unwrap(),
            name: Some("game.part01.rar".into()),
        };
        let task = FileTask::new(&part, folder.path(), temporary.path()).unwrap();
        let payload = b"Rar!\x1a\x07\x00test";
        std::fs::write(&task.staging, payload).unwrap();
        assert!(task.finish(Some(999)).is_err());
        assert!(!task.target.exists());
        task.finish(Some(payload.len() as u64)).unwrap();
        assert!(!task.staging.exists());
        assert_eq!(std::fs::read(&task.target).unwrap(), payload);

        std::fs::write(&task.staging, b"Rar!\x1a\x07\x00different").unwrap();
        assert!(task.finish(None).is_err());
        assert_eq!(std::fs::read(&task.target).unwrap(), payload);
    }

    #[test]
    fn an_already_complete_browser_mirror_needs_no_webview() {
        let folder = tempfile::tempdir().unwrap();
        let part = Part {
            url: Url::parse("https://fuckingfast.co/test123#game.part01.rar").unwrap(),
            name: Some("game.part01.rar".into()),
        };
        let name = part.name.as_deref().unwrap();
        let path = folder.path().join(name);
        std::fs::write(&path, b"Rar!\x1a\x07\x00test").unwrap();
        resume::record(folder.path(), &part, name).unwrap();
        let summary = crate::downloads::download_mirror(
            "FuckingFast",
            std::slice::from_ref(&part),
            folder.path(),
            &AtomicBool::new(false),
            |_| panic!("a verified file should be skipped before opening WebView2"),
        );
        assert_eq!(summary.first_error, None);
        assert_eq!(summary.existing, 1);
        assert_eq!(summary.next, None);

        std::fs::write(path, b"Rar!\x1a\x07\x00").unwrap();
        assert!(!resume::is_complete(folder.path(), &part));
    }

    #[test]
    fn finalizes_a_browser_transfer_over_a_matching_partial_archive() {
        let folder = tempfile::tempdir().unwrap();
        let temporary = tempfile::tempdir_in(folder.path()).unwrap();
        let part = Part {
            url: Url::parse("https://fuckingfast.co/test123#game.part01.rar").unwrap(),
            name: Some("game.part01.rar".into()),
        };
        let task = FileTask::new(&part, folder.path(), temporary.path()).unwrap();
        let payload = b"Rar!\x1a\x07\x00complete archive";
        std::fs::write(&task.target, &payload[..8]).unwrap();
        std::fs::write(&task.staging, payload).unwrap();
        assert!(task.finish(Some(payload.len() as u64)).unwrap());
        assert!(!task.staging.exists());
        assert_eq!(std::fs::read(&task.target).unwrap(), payload);
    }
}
