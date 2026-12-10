use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Button, Color32, FontId, RichText, TextStyle};
use reqwest::Url;

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
use crate::updater;
use crate::{
    downloads::{self, Progress, Summary},
    mirrors::{self, Article},
    queue::{self, DEFAULT_HOST, Estimate, Item, State},
};

const BLUE: Color32 = Color32::from_rgb(29, 78, 216);
const ERROR: Color32 = Color32::from_rgb(153, 27, 27);

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([640.0, 680.0])
            .with_min_inner_size([390.0, 330.0]),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    eframe::run_native(
        "Getlink",
        options,
        Box::new(|context| {
            let ctx = &context.egui_ctx;
            ctx.set_visuals(egui::Visuals::light());
            ctx.global_style_mut(|style| {
                style.visuals.panel_fill = Color32::from_rgb(248, 250, 252);
                style.visuals.selection.bg_fill = BLUE;
                style.visuals.selection.stroke = egui::Stroke::new(1.0, Color32::WHITE);
                style.spacing.item_spacing = egui::vec2(8.0, 8.0);
                style.spacing.interact_size.y = 44.0;
                style
                    .text_styles
                    .insert(TextStyle::Body, FontId::proportional(15.0));
                style
                    .text_styles
                    .insert(TextStyle::Button, FontId::proportional(15.0));
            });
            let desktop = Desktop::with_saved_queue();
            #[cfg(all(target_os = "windows", target_arch = "x86_64", not(debug_assertions)))]
            let desktop = {
                let mut desktop = desktop;
                desktop.update = UpdateState::checking(ctx);
                desktop
            };
            Ok(Box::new(desktop))
        }),
    )
}

struct LookupJob {
    url: Url,
    result: Receiver<Result<Article, String>>,
}

enum DownloadEvent {
    Progress(Progress),
    Finished(Summary),
}

struct DownloadJob {
    url: Url,
    events: Receiver<DownloadEvent>,
    cancel: Arc<AtomicBool>,
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[derive(Default)]
enum UpdateState {
    #[default]
    Idle,
    Checking(Receiver<Result<Option<updater::Update>, String>>),
    Ready(updater::Update),
    Failed(String),
}

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
impl UpdateState {
    fn checking(ctx: &egui::Context) -> Self {
        let (send, receive) = mpsc::channel();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let _ = send.send(updater::check().map_err(|error| error.to_string()));
            ctx.request_repaint();
        });
        Self::Checking(receive)
    }

    fn refresh(&mut self) {
        if let Self::Checking(receive) = self {
            *self = match receive.try_recv() {
                Ok(Ok(Some(update))) => Self::Ready(update),
                Ok(Ok(None)) => Self::Idle,
                Ok(Err(error)) => Self::Failed(error),
                Err(TryRecvError::Disconnected) => {
                    Self::Failed("Kiểm tra bản cập nhật bị gián đoạn.".into())
                }
                Err(TryRecvError::Empty) => return,
            };
        }
    }
}

#[derive(Default)]
struct Desktop {
    input: String,
    lookup: Option<LookupJob>,
    items: Vec<Item>,
    running: bool,
    folder: Option<PathBuf>,
    download: Option<DownloadJob>,
    progress: Option<Progress>,
    estimate: Estimate,
    message: Option<(String, bool)>,
    store: Option<queue::Store>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    update: UpdateState,
}

impl Desktop {
    fn with_saved_queue() -> Self {
        let mut desktop = Self::default();
        let data_dir = if cfg!(target_os = "windows") {
            std::env::var_os("LOCALAPPDATA").map(|path| PathBuf::from(path).join("Getlink"))
        } else {
            std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|path| PathBuf::from(path).join(".local/state"))
                })
                .map(|path| path.join("getlink"))
        };
        let restored = data_dir
            .ok_or_else(|| std::io::Error::other("Thiếu thư mục dữ liệu ứng dụng."))
            .and_then(|directory| desktop.restore_queue(&directory));
        if let Err(error) = restored {
            desktop.message = Some((format!("Không mở được hàng đợi đã lưu. {error}"), true));
        }
        desktop
    }

    fn restore_queue(&mut self, directory: &std::path::Path) -> std::io::Result<()> {
        let store = queue::Store::open(directory)?;
        let (folder, items) = store.load()?;
        self.store = Some(store);
        self.folder = folder;
        self.items = items;
        Ok(())
    }

    fn save_queue(&mut self) {
        if let Some(store) = &self.store
            && let Err(error) = store.save(self.folder.clone(), &self.items)
        {
            self.message = Some((format!("Không lưu được hàng đợi. {error}"), true));
        }
    }

    fn refresh(&mut self, ctx: &egui::Context) {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        self.update.refresh();

        if let Some(job) = self.lookup.take() {
            let result = match job.result.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Disconnected) => Some(Err("Đọc URL bị gián đoạn.".into())),
                Err(TryRecvError::Empty) => None,
            };
            if let Some(result) = result {
                if let Some(item) = self
                    .items
                    .iter_mut()
                    .find(|item| item.url == job.url && matches!(item.state, State::Reading))
                {
                    match result {
                        Ok(article) => item.set_article(article),
                        Err(error) => item.state = State::ReadFailed(error),
                    }
                }
            } else {
                self.lookup = Some(job);
            }
        }
        self.start_lookup(ctx);

        if let Some(job) = self.download.take() {
            let summary = loop {
                match job.events.try_recv() {
                    Ok(DownloadEvent::Progress(progress)) => {
                        self.estimate.observe(&progress);
                        self.progress = Some(progress);
                    }
                    Ok(DownloadEvent::Finished(summary)) => break Some(summary),
                    Err(TryRecvError::Disconnected) => {
                        break Some(Summary {
                            first_error: Some("Tiến trình tải bị gián đoạn.".into()),
                            ..Default::default()
                        });
                    }
                    Err(TryRecvError::Empty) => break None,
                }
            };
            if let Some(summary) = summary {
                if summary.cancelled || summary.first_error.is_some() {
                    self.running = false;
                }
                if let Some(item) = self.items.iter_mut().find(|item| item.url == job.url) {
                    item.finish(summary);
                }
                if let Some(progress) = &mut self.progress {
                    progress.bytes_per_second = 0.0;
                }
                self.save_queue();
            } else {
                self.download = Some(job);
            }
        }
        self.start_next(ctx);
    }

    fn add_input(&mut self, ctx: &egui::Context) {
        if self.input.trim().is_empty() {
            return;
        }
        let added = queue::add_urls(&mut self.items, &self.input);
        self.input = added.invalid.join("\n");
        let mut messages = Vec::new();
        if added.count > 0 {
            messages.push(format!("Đã thêm {} bài.", added.count));
        }
        if added.duplicates > 0 {
            messages.push(format!("Đã bỏ qua {} URL trùng.", added.duplicates));
        }
        if !added.invalid.is_empty() {
            messages.push(format!(
                "Sửa {} URL chưa hợp lệ trong ô nhập.",
                added.invalid.len()
            ));
        }
        self.message = Some((messages.join(" "), !added.invalid.is_empty()));
        if added.count > 0 {
            self.save_queue();
        }
        self.start_lookup(ctx);
    }

    fn start_lookup(&mut self, ctx: &egui::Context) {
        if self.lookup.is_some() {
            return;
        }
        let Some(item) = self
            .items
            .iter_mut()
            .find(|item| matches!(item.state, State::Pending))
        else {
            return;
        };
        item.state = State::Reading;
        let url = item.url.clone();
        let (send, receive) = mpsc::channel();
        self.lookup = Some(LookupJob {
            url: url.clone(),
            result: receive,
        });
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = downloads::client()
                .map_err(|error| error.to_string())
                .and_then(|client| {
                    mirrors::load_article(&client, url).map_err(|error| error.to_string())
                });
            let _ = send.send(result);
            ctx.request_repaint();
        });
    }

    fn choose_folder(&mut self) {
        let mut dialog = rfd::FileDialog::new().set_title("Chọn thư mục tải xuống");
        if let Some(folder) = &self.folder {
            dialog = dialog.set_directory(folder);
        }
        if let Some(folder) = dialog.pick_folder() {
            if self.folder.as_ref() != Some(&folder) {
                for item in &mut self.items {
                    item.directory = None;
                }
            }
            self.folder = Some(folder);
            self.save_queue();
        }
    }

    fn start_download(&mut self, ctx: &egui::Context) {
        self.add_input(ctx);
        if !self.items.iter().any(Item::is_eligible) {
            return;
        }
        if self.folder.is_none() {
            self.choose_folder();
        }
        self.running = self.folder.is_some();
        self.start_next(ctx);
    }

    fn start_next(&mut self, ctx: &egui::Context) {
        if !self.running || self.download.is_some() {
            return;
        }
        let Some(root) = &self.folder else {
            self.running = false;
            return;
        };
        let use_subfolder = self.items.len() > 1;
        let Some(item) = self.items.iter_mut().find(|item| item.is_eligible()) else {
            self.running = false;
            return;
        };
        let Some(mirror) = item.mirror() else {
            return;
        };
        let parts = mirror.parts.clone();
        let host = mirror.host.clone();
        let folder = item.destination(root, use_subfolder);
        item.state = State::Downloading;
        let (send, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.download = Some(DownloadJob {
            url: item.url.clone(),
            events,
            cancel: Arc::clone(&cancel),
        });
        self.progress = None;
        self.estimate = Estimate::default();
        self.save_queue();
        let ctx = ctx.clone();
        thread::spawn(move || {
            let report = |progress: &Progress| {
                let _ = send.send(DownloadEvent::Progress(progress.clone()));
                ctx.request_repaint();
            };
            let summary = downloads::download_mirror(&host, &parts, &folder, &cancel, report);
            let _ = send.send(DownloadEvent::Finished(summary));
            ctx.request_repaint();
        });
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let downloading = self.download.is_some();
        ui.horizontal(|ui| {
            ui.heading(RichText::new("Tải các part").size(26.0).strong());
            ui.label(RichText::new(concat!("v", env!("CARGO_PKG_VERSION"))).weak());
        });
        ui.add_space(12.0);

        let url_label = ui.label(RichText::new("URL bài viết").strong());
        ui.add(
            egui::TextEdit::multiline(&mut self.input)
                .hint_text("Dán URL FitGirl, mỗi bài một dòng")
                .desired_rows(3)
                .desired_width(f32::INFINITY),
        )
        .labelled_by(url_label.id);
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !self.input.trim().is_empty(),
                    Button::new("Thêm vào hàng đợi"),
                )
                .clicked()
            {
                self.add_input(&ctx);
            }
            ui.label(RichText::new(format!("Nguồn mặc định {DEFAULT_HOST}")).weak());
        });
        if let Some((message, error)) = &self.message {
            if *error {
                ui.colored_label(ERROR, message);
            } else {
                ui.label(message);
            }
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.running && !downloading, Button::new("Chọn thư mục…"))
                .clicked()
            {
                self.choose_folder();
            }
            let folder = self
                .folder
                .as_deref()
                .map(|folder| folder.display().to_string());
            let folder = folder.as_deref().unwrap_or("Chưa chọn nơi lưu");
            ui.add(egui::Label::new(folder).truncate())
                .on_hover_text(folder);
        });

        ui.add_space(8.0);
        if self.running || downloading {
            let stopping = !self.running;
            if ui
                .add_enabled(
                    !stopping,
                    Button::new(if stopping {
                        "Đang dừng…"
                    } else {
                        "Tạm dừng hàng đợi"
                    }),
                )
                .clicked()
            {
                self.running = false;
                if let Some(job) = &self.download {
                    job.cancel.store(true, Ordering::Relaxed);
                }
            }
        } else {
            let resume = self.items.iter().any(|item| {
                item.is_eligible()
                    && (item.directory.is_some() || matches!(item.state, State::Stopped { .. }))
            });
            let label = if resume {
                "Tiếp tục tải"
            } else {
                "Tải hàng đợi"
            };
            let button = Button::new(RichText::new(label).strong().color(Color32::WHITE))
                .fill(BLUE)
                .min_size(egui::vec2(126.0, 44.0));
            let ready = !self.input.trim().is_empty() || self.items.iter().any(Item::is_eligible);
            if ui.add_enabled(ready, button).clicked() {
                self.start_download(&ctx);
            }
        }

        if !self.items.is_empty() {
            ui.add_space(12.0);
            ui.separator();
            let finished = self
                .items
                .iter()
                .filter(|item| matches!(item.state, State::Finished(_)))
                .count();
            ui.heading(format!(
                "Hàng đợi · {finished}/{} bài hoàn tất",
                self.items.len()
            ));
            if self.running && self.download.is_none() {
                ui.label("Đang đọc thông tin bài tiếp theo…");
            }
            self.draw_queue(ui);
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        self.draw_update(ui, self.running || downloading);
    }

    fn draw_queue(&mut self, ui: &mut egui::Ui) {
        let active = self.download.as_ref().map(|job| &job.url);
        let waiting = self.items.iter().any(Item::is_eligible);
        let waiting_bytes = queue::waiting_bytes(&self.items, self.estimate.typical_part());
        let mut remove = None;
        let mut source_changed = false;
        for (index, item) in self.items.iter_mut().enumerate() {
            let downloading = active == Some(&item.url);
            ui.push_id(item.url.clone(), |ui| {
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!downloading, Button::new("Xóa")).clicked() {
                            remove = Some(index);
                        }
                        ui.add(egui::Label::new(RichText::new(&item.title).strong()).truncate())
                            .on_hover_text(item.url.as_str());
                    });
                    match &item.state {
                        State::Pending => {
                            ui.label("Chờ đọc bài viết");
                        }
                        State::Reading => {
                            ui.label("Đang đọc bài viết…");
                        }
                        State::ReadFailed(error) => {
                            ui.colored_label(ERROR, error);
                            if ui.button("Thử đọc lại").clicked() {
                                item.state = State::Pending;
                            }
                        }
                        State::Finished(detail) => {
                            ui.label(detail);
                        }
                        State::Ready | State::Stopped { .. } => {
                            if let State::Stopped { detail, error } = &item.state {
                                ui.label(detail);
                                if let Some(error) = error {
                                    ui.colored_label(ERROR, error);
                                }
                            }
                            let label = item
                                .mirror()
                                .map(|mirror| {
                                    format!("{} · {} tệp", mirror.label, mirror.parts.len())
                                })
                                .unwrap_or_else(|| "Không có FuckingFast · Chọn nguồn".into());
                            let mut selected = item.selected;
                            let source_label = ui.label("Nguồn tải");
                            egui::ComboBox::from_id_salt("queued-source")
                                .width(ui.available_width().min(360.0))
                                .selected_text(label)
                                .show_ui(ui, |ui| {
                                    for (index, mirror) in item.mirrors.iter().enumerate() {
                                        ui.selectable_value(
                                            &mut selected,
                                            Some(index),
                                            format!(
                                                "{} · {} tệp",
                                                mirror.label,
                                                mirror.parts.len()
                                            ),
                                        );
                                    }
                                })
                                .response
                                .labelled_by(source_label.id);
                            if selected != item.selected {
                                item.select(selected);
                                source_changed = true;
                            }
                        }
                        State::Downloading => {
                            if let Some(mirror) = item.mirror() {
                                ui.label(format!("Đang tải · {}", mirror.label));
                            }
                            if let Some(progress) = &self.progress {
                                draw_progress(ui, progress, true, self.estimate.speed);
                                let remaining = self.estimate.remaining(progress, item.size_hint);
                                let eta = remaining
                                    .and_then(|bytes| format_eta(bytes, self.estimate.speed));
                                if progress.status.is_none() {
                                    ui.label(
                                        eta.map(|time| format!("Cả bài còn khoảng {time}"))
                                            .unwrap_or_else(|| {
                                                "Đang ước lượng thời gian cho cả bài…".into()
                                            }),
                                    );
                                    if waiting {
                                        let eta = remaining.zip(waiting_bytes).and_then(
                                            |(current, upcoming)| {
                                                format_eta(
                                                    current.saturating_add(upcoming),
                                                    self.estimate.speed,
                                                )
                                            },
                                        );
                                        ui.label(
                                            eta.map(|time| {
                                                format!("Cả hàng đợi còn khoảng {time}")
                                            })
                                            .unwrap_or_else(|| {
                                                "Đang ước lượng thời gian cho cả hàng đợi…".into()
                                            }),
                                        );
                                    }
                                }
                            }
                        }
                    }
                });
            });
        }
        if let Some(index) = remove {
            self.items.remove(index);
        }
        if remove.is_some() || source_changed {
            self.save_queue();
        }
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    fn draw_update(&mut self, ui: &mut egui::Ui, downloading: bool) {
        match &self.update {
            UpdateState::Ready(update) => {
                ui.add_space(8.0);
                ui.separator();
                ui.label(format!(
                    "Getlink {} đã tải xong và sẽ cài khi bạn đóng ứng dụng.",
                    update.version
                ));
                if ui
                    .add_enabled(!downloading, Button::new("Khởi động lại để cập nhật"))
                    .clicked()
                    && let UpdateState::Ready(update) = std::mem::take(&mut self.update)
                {
                    match update.install(true) {
                        Ok(()) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                        Err(error) => self.update = UpdateState::Failed(error.to_string()),
                    }
                }
            }
            UpdateState::Failed(error) => {
                ui.add_space(8.0);
                ui.label("Chưa thể cập nhật Getlink.").on_hover_text(error);
                if ui.button("Kiểm tra lại").clicked() {
                    self.update = UpdateState::checking(ui.ctx());
                }
            }
            UpdateState::Idle | UpdateState::Checking(_) => {}
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if let Some(download) = &self.download {
            download.cancel.store(true, Ordering::Relaxed);
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        if let UpdateState::Ready(update) = std::mem::take(&mut self.update) {
            let _ = update.install(false);
        }
    }
}

impl eframe::App for Desktop {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.refresh(&ui.ctx().clone());
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(ui.visuals().panel_fill)
                    .inner_margin(24.0),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| self.draw(ui));
            });
    }
}

fn remaining_time(progress: &Progress, speed: f64) -> Option<String> {
    let remaining = progress.total?.checked_sub(progress.bytes)?;
    format_eta(remaining, speed)
}

fn format_eta(remaining: u64, speed: f64) -> Option<String> {
    if remaining == 0 || !speed.is_finite() || speed <= 0.0 {
        return None;
    }
    let seconds = Duration::try_from_secs_f64((remaining as f64 / speed).ceil())
        .ok()?
        .as_secs();
    Some(match seconds {
        0..=59 => format!("{seconds} giây"),
        60..=3599 => format!("{} phút {:02} giây", seconds / 60, seconds % 60),
        _ => format!("{} giờ {:02} phút", seconds / 3600, (seconds % 3600) / 60),
    })
}

fn draw_progress(ui: &mut egui::Ui, progress: &Progress, active: bool, estimate_speed: f64) {
    const MIB: f64 = 1_048_576.0;
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("Tệp {}/{}", progress.current, progress.count)).strong());
        if active {
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(format!("{:.2} MiB/s", progress.bytes_per_second / MIB));
            });
        }
    });
    if !progress.name.is_empty() {
        ui.add(egui::Label::new(&progress.name).truncate())
            .on_hover_text(&progress.name);
    }
    if let Some(total) = progress.total.filter(|total| *total != 0) {
        ui.add(
            egui::ProgressBar::new(progress.bytes as f32 / total as f32)
                .fill(BLUE)
                .show_percentage(),
        );
        if active && progress.bytes < total {
            let eta = remaining_time(progress, estimate_speed)
                .map(|remaining| format!("Còn khoảng {remaining} cho part này"))
                .unwrap_or_else(|| "Đang ước lượng thời gian cho part này…".into());
            ui.label(eta);
        }
    } else if active {
        if let Some(status) = progress.status {
            ui.label(status);
        } else if progress.bytes == 0 {
            ui.label("Đang kết nối…");
        } else {
            ui.label(format!("Đã tải {:.1} MiB", progress.bytes as f64 / MIB));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_multiple_links_after_closing_mid_download_and_resumes_in_order() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", server.local_addr().unwrap());
        let (began_part, wait_for_part) = mpsc::channel();
        let (closed_app, wait_for_close) = mpsc::channel();
        let worker = thread::spawn(move || {
            for (expected, interrupted) in [
                ("/first", false),
                ("/second", false),
                ("/file-first/test.rar", false),
                ("/file-first/extra.rar", true),
                ("/first", false),
                ("/second", false),
                ("/file-first/extra.rar", false),
                ("/file-second/test.rar", false),
            ] {
                let (mut socket, _) = server.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&socket).read_line(&mut request).unwrap();
                assert_eq!(request.split_whitespace().nth(1), Some(expected));
                if interrupted {
                    socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 4096\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(&[1; 1024]).unwrap();
                    began_part.send(()).unwrap();
                    wait_for_close.recv_timeout(Duration::from_secs(5)).unwrap();
                    continue;
                }
                let (mime, body) = if let Some(slug) = expected
                    .strip_prefix('/')
                    .filter(|slug| !slug.contains('/'))
                {
                    let extra = if slug == "first" {
                        r#"<a href="/file-first/extra.rar">extra.rar</a>"#
                    } else {
                        ""
                    };
                    (
                        "text/html",
                        format!(
                            r#"<h1 class="entry-title">{slug}</h1>
                        <div class="entry-content"><p>Repack Size: <strong>20 MB</strong></p>
                        <h3>Download Mirrors (Direct Links)</h3>
                        <a href="/list">Filehoster: DataNodes</a><a href="/file-{slug}/test.rar">test.rar</a>{extra}
                        <a href="/list">Filehoster: FuckingFast</a><a href="/other-{slug}/test.rar">test.rar</a></div>"#
                        ),
                    )
                } else {
                    (
                        "application/octet-stream",
                        format!("test archive {expected}"),
                    )
                };
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        });

        let folder = tempfile::tempdir().unwrap();
        let state_dir = tempfile::tempdir().unwrap();
        let context = egui::Context::default();
        let mut desktop = Desktop::default();
        desktop.restore_queue(state_dir.path()).unwrap();
        desktop.input = format!("{base}/first\n{base}/second");
        desktop.folder = Some(folder.path().to_owned());
        desktop.add_input(&context);
        let refresh_until = |desktop: &mut Desktop, done: fn(&Desktop) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(desktop) {
                assert!(
                    Instant::now() < deadline,
                    "queue did not reach the expected state"
                );
                desktop.refresh(&context);
                thread::sleep(Duration::from_millis(5));
            }
        };
        refresh_until(&mut desktop, |desktop| {
            desktop
                .items
                .iter()
                .all(|item| matches!(item.state, State::Ready))
        });
        for item in &mut desktop.items {
            assert_eq!(item.mirror().unwrap().host, DEFAULT_HOST);
            item.select(Some(0)); // Exercise the same queue with local HTTP fixtures.
        }
        desktop.start_download(&context);
        wait_for_part.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(
            matches!(&desktop.items[0].state, State::Downloading) && desktop.download.is_some()
        );
        assert!(matches!(desktop.items[1].state, State::Ready));
        drop(desktop);
        closed_app.send(()).unwrap();

        let mut desktop = Desktop::default();
        desktop.restore_queue(state_dir.path()).unwrap();
        assert_eq!(desktop.folder.as_deref(), Some(folder.path()));
        refresh_until(&mut desktop, |desktop| {
            desktop
                .items
                .iter()
                .all(|item| matches!(item.state, State::Ready))
        });
        assert!(
            desktop
                .items
                .iter()
                .all(|item| item.mirror().unwrap().host == "DataNodes")
        );
        desktop.start_download(&context);
        refresh_until(&mut desktop, |desktop| {
            !desktop.running && desktop.download.is_none()
        });
        for item in &desktop.items {
            assert!(matches!(item.state, State::Finished(_)));
            let file = item.directory.as_ref().unwrap().join("test.rar");
            let expected = format!("test archive /file-{}/test.rar", item.title);
            assert_eq!(std::fs::read_to_string(file).unwrap(), expected);
        }
        assert_ne!(desktop.items[0].directory, desktop.items[1].directory);
        worker.join().unwrap();
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "opens the native desktop and uses a live FuckingFast mirror"]
    fn main_window_survives_start_and_stop_of_browser_download() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use std::time::Instant;
        use winit::platform::windows::EventLoopBuilderExtWindows;

        struct SmokeApp {
            desktop: Desktop,
            outcome: Rc<RefCell<Option<Result<(), String>>>>,
            started: Instant,
            requested_stop: bool,
        }

        impl eframe::App for SmokeApp {
            fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
                let ctx = ui.ctx().clone();
                self.desktop.ui(ui, frame);
                if self
                    .desktop
                    .progress
                    .as_ref()
                    .is_some_and(|progress| progress.bytes > 0)
                    && let Some(job) = &self.desktop.download
                {
                    job.cancel.store(true, Ordering::Relaxed);
                    self.requested_stop = true;
                }
                let outcome = if self.started.elapsed() > Duration::from_secs(90) {
                    Some(Err("Timed out waiting for a real browser download".into()))
                } else if self.desktop.download.is_none() {
                    let message = self
                        .desktop
                        .items
                        .first()
                        .and_then(|item| match &item.state {
                            State::Stopped { detail, error } => error.as_ref().or(Some(detail)),
                            State::Finished(detail) => Some(detail),
                            _ => None,
                        });
                    Some(
                        if self.requested_stop
                            && message.is_some_and(|text| text.starts_with("Đã dừng."))
                        {
                            Ok(())
                        } else {
                            Err(message.cloned().unwrap_or_else(|| {
                                "Browser job ended before receiving bytes".into()
                            }))
                        },
                    )
                } else {
                    None
                };
                if let Some(outcome) = outcome {
                    self.outcome.replace(Some(outcome));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                } else {
                    ctx.request_repaint_after(Duration::from_millis(150));
                }
            }
        }

        let input = std::env::var("GETLINK_LIVE_URL").unwrap();
        let client = downloads::client().unwrap();
        let mut article = mirrors::load_article(&client, Url::parse(&input).unwrap()).unwrap();
        let mut mirror = std::mem::take(&mut article.mirrors)
            .into_iter()
            .find(|group| group.host.eq_ignore_ascii_case("FuckingFast"))
            .unwrap();
        let sample = mirror.parts.pop().unwrap();
        mirror.parts = vec![sample];
        article.mirrors.push(mirror);
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().to_owned();
        let outcome = Rc::new(RefCell::new(None));
        let app_outcome = Rc::clone(&outcome);
        let options = eframe::NativeOptions {
            renderer: eframe::Renderer::Glow,
            event_loop_builder: Some(Box::new(|builder| {
                builder.with_any_thread(true);
            })),
            ..Default::default()
        };
        eframe::run_native(
            "Getlink regression test",
            options,
            Box::new(move |context| {
                let mut desktop = Desktop::default();
                queue::add_urls(&mut desktop.items, &input);
                desktop.items[0].set_article(article);
                desktop.folder = Some(path);
                desktop.start_download(&context.egui_ctx);
                Ok(Box::new(SmokeApp {
                    desktop,
                    outcome: app_outcome,
                    started: Instant::now(),
                    requested_stop: false,
                }))
            }),
        )
        .unwrap();
        outcome
            .borrow_mut()
            .take()
            .expect("Main window exited before the test finished")
            .unwrap();
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
    }

    #[test]
    fn progress_renders_part_number_percentage_and_network_speed() {
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw_progress(
                ui,
                &Progress {
                    current: 2,
                    count: 3,
                    name: "game.part02.rar".into(),
                    bytes: 2_097_152,
                    total: Some(4_194_304),
                    bytes_per_second: 1_572_864.0,
                    status: None,
                },
                true,
                1_572_864.0,
            );
        });
        let labels: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text()),
                _ => None,
            })
            .collect();
        assert!(labels.contains(&"Tệp 2/3"));
        assert!(labels.contains(&"1.50 MiB/s"));
        assert!(labels.contains(&"50%"));
        assert!(labels.contains(&"Còn khoảng 2 giây cho part này"));
        output.drop_without_applying_deltas();
    }
}
