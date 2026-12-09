use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, TryRecvError},
};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui::{self, Button, Color32, FontId, RichText, TextStyle};
use reqwest::Url;

#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
use crate::updater;
use crate::{
    downloads::{self, Progress, Summary},
    mirrors::{self, Mirror},
};

const BLUE: Color32 = Color32::from_rgb(29, 78, 216);
const ERROR: Color32 = Color32::from_rgb(153, 27, 27);
const URL_DELAY: Duration = Duration::from_millis(450);

pub fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([640.0, 510.0])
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
            let desktop = Desktop::default();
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

type MirrorResult = Result<Vec<Mirror>, String>;

enum DownloadEvent {
    Progress(Progress),
    Finished(Summary),
    Error(String),
}

struct DownloadJob {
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
    edited: Option<Instant>,
    submitted: String,
    lookup: Option<Receiver<MirrorResult>>,
    mirrors: Vec<Mirror>,
    selected: usize,
    folder: Option<PathBuf>,
    download: Option<DownloadJob>,
    progress: Option<Progress>,
    estimate_speed: f64,
    message: Option<(String, bool)>,
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    update: UpdateState,
}

impl Desktop {
    fn refresh(&mut self, ctx: &egui::Context) {
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        self.update.refresh();

        if let Some(lookup) = &self.lookup {
            match lookup.try_recv() {
                Ok(result) => {
                    self.lookup = None;
                    if self.submitted == self.input.trim() {
                        match result {
                            Ok(mirrors) => {
                                self.selected = mirrors
                                    .iter()
                                    .position(|mirror| {
                                        mirror.host.eq_ignore_ascii_case("DataNodes")
                                    })
                                    .unwrap_or(0);
                                self.mirrors = mirrors;
                            }
                            Err(error) => self.message = Some((error, true)),
                        }
                    }
                }
                Err(TryRecvError::Disconnected) => {
                    self.lookup = None;
                    self.message = Some(("Đọc URL bị gián đoạn.".into(), true));
                }
                Err(TryRecvError::Empty) => {}
            }
        }

        if let Some(job) = &self.download {
            let mut finished = false;
            loop {
                match job.events.try_recv() {
                    Ok(DownloadEvent::Progress(progress)) => {
                        let speed = progress.bytes_per_second;
                        self.estimate_speed = if speed > 0.0
                            && self.estimate_speed > 0.0
                            && self
                                .progress
                                .as_ref()
                                .is_some_and(|previous| previous.current == progress.current)
                        {
                            self.estimate_speed * 0.75 + speed * 0.25
                        } else {
                            speed
                        };
                        self.progress = Some(progress);
                    }
                    Ok(DownloadEvent::Finished(summary)) => {
                        self.finish(summary);
                        finished = true;
                        break;
                    }
                    Ok(DownloadEvent::Error(error)) => {
                        self.message = Some((error, true));
                        finished = true;
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.message = Some(("Tiến trình tải bị gián đoạn.".into(), true));
                        finished = true;
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
            if finished {
                self.download = None;
                if let Some(progress) = &mut self.progress {
                    progress.bytes_per_second = 0.0;
                }
            }
        }

        if self.lookup.is_none()
            && self.download.is_none()
            && let Some(edited) = self.edited
        {
            let remaining = URL_DELAY.saturating_sub(edited.elapsed());
            if remaining.is_zero() {
                self.edited = None;
                self.start_lookup(ctx);
            } else {
                ctx.request_repaint_after(remaining);
            }
        }
    }

    fn start_lookup(&mut self, ctx: &egui::Context) {
        let input = self.input.trim();
        if input.is_empty() || self.submitted == input {
            return;
        }
        self.submitted = input.into();
        let Some(url) = Url::parse(input).ok().filter(mirrors::is_http) else {
            self.message = Some((
                "Nhập URL đầy đủ bắt đầu bằng https:// hoặc http://.".into(),
                true,
            ));
            return;
        };
        let (send, receive) = mpsc::channel();
        self.lookup = Some(receive);
        let ctx = ctx.clone();
        thread::spawn(move || {
            let result = downloads::client()
                .map_err(|error| error.to_string())
                .and_then(|client| {
                    mirrors::load_mirrors(&client, url).map_err(|error| error.to_string())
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
            self.folder = Some(folder);
        }
    }

    fn start_download(&mut self, ctx: &egui::Context) {
        if self.folder.is_none() {
            self.choose_folder();
        }
        let (Some(folder), Some(mirror)) = (self.folder.clone(), self.mirrors.get(self.selected))
        else {
            return;
        };
        let parts = mirror.parts.clone();
        let host = mirror.host.clone();
        let (send, events) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.download = Some(DownloadJob {
            events,
            cancel: Arc::clone(&cancel),
        });
        self.progress = None;
        self.estimate_speed = 0.0;
        self.message = None;
        let ctx = ctx.clone();
        thread::spawn(move || {
            let report = |progress: &Progress| {
                let _ = send.send(DownloadEvent::Progress(progress.clone()));
                ctx.request_repaint();
            };
            let finished = match downloads::download_mirror(&host, &parts, &folder, &cancel, report)
            {
                Ok(summary) => DownloadEvent::Finished(summary),
                Err(error) => DownloadEvent::Error(error.to_string()),
            };
            let _ = send.send(finished);
            ctx.request_repaint();
        });
    }

    fn finish(&mut self, summary: Summary) {
        let available = summary.completed + summary.existing;
        let mut detail = if summary.cancelled {
            format!("Đã dừng. Có {available} tệp trong thư mục.")
        } else if summary.first_error.is_some() || summary.unavailable > 0 {
            format!("Có {available} tệp trong thư mục.")
        } else {
            format!("Hoàn tất {available} tệp.")
        };
        if summary.unavailable > 0 {
            detail.push_str(&format!(
                " Máy chủ báo không tìm thấy {} tệp (HTTP 404/410).",
                summary.unavailable
            ));
        }
        if let Some(error) = &summary.first_error {
            detail.push('\n');
            detail.push_str(error);
        }
        self.message = Some((
            detail,
            summary.unavailable > 0 || summary.first_error.is_some(),
        ));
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
        let input = ui
            .add_enabled(
                !downloading,
                egui::TextEdit::singleline(&mut self.input)
                    .hint_text("Dán URL bài viết FitGirl")
                    .desired_width(f32::INFINITY)
                    .min_size(egui::vec2(0.0, 44.0)),
            )
            .labelled_by(url_label.id);
        if input.changed() {
            self.submitted.clear();
            self.edited = Some(Instant::now());
            self.mirrors.clear();
            self.progress = None;
            self.message = None;
            ctx.request_repaint_after(URL_DELAY);
        }
        if input.lost_focus()
            && ui.input(|input| input.key_pressed(egui::Key::Enter))
            && self.lookup.is_none()
        {
            self.submitted.clear();
            self.edited = None;
            self.start_lookup(&ctx);
        }
        ui.add_space(4.0);

        let mirror_label = ui.label(RichText::new("Máy chủ tải").strong());
        let selection = self.mirrors.get(self.selected);
        let label = selection
            .map(|mirror| format!("{} · {} tệp", mirror.label, mirror.parts.len()))
            .unwrap_or_else(|| {
                if self.lookup.is_some() {
                    "Đang đọc bài viết…".into()
                } else {
                    "Chọn máy chủ".into()
                }
            });
        let previous = self.selected;
        let response = ui.add_enabled_ui(!downloading && !self.mirrors.is_empty(), |ui| {
            egui::ComboBox::from_id_salt("mirror")
                .width(ui.available_width())
                .selected_text(label)
                .show_ui(ui, |ui| {
                    for (index, mirror) in self.mirrors.iter().enumerate() {
                        ui.selectable_value(
                            &mut self.selected,
                            index,
                            format!("{} · {} tệp", mirror.label, mirror.parts.len()),
                        );
                    }
                })
        });
        response.inner.response.labelled_by(mirror_label.id);
        if self.selected != previous {
            self.progress = None;
            self.message = None;
        }

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!downloading, Button::new("Chọn thư mục…"))
                .clicked()
            {
                self.choose_folder();
            }
            let folder = self
                .folder
                .as_ref()
                .map(|folder| folder.display().to_string());
            let folder = folder.as_deref().unwrap_or("Chưa chọn nơi lưu");
            ui.add(egui::Label::new(folder).truncate())
                .on_hover_text(folder);
        });

        ui.add_space(4.0);
        if let Some(job) = &self.download {
            let stopping = job.cancel.load(Ordering::Relaxed);
            if ui
                .add_enabled(
                    !stopping,
                    Button::new(if stopping {
                        "Đang dừng…"
                    } else {
                        "Dừng tải"
                    }),
                )
                .clicked()
            {
                job.cancel.store(true, Ordering::Relaxed);
            }
        } else {
            let button = Button::new(RichText::new("Tải xuống").strong().color(Color32::WHITE))
                .fill(BLUE)
                .min_size(egui::vec2(126.0, 44.0));
            if ui.add_enabled(!self.mirrors.is_empty(), button).clicked() {
                self.start_download(&ctx);
            }
        }

        if let Some(progress) = &self.progress {
            ui.add_space(8.0);
            draw_progress(ui, progress, downloading, self.estimate_speed);
        }
        if let Some((message, error)) = &self.message {
            ui.add_space(4.0);
            if *error {
                ui.colored_label(ERROR, message);
            } else {
                ui.label(message);
            }
        }
        #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
        self.draw_update(ui, downloading);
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

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "opens the native desktop and uses a live FuckingFast mirror"]
    fn main_window_survives_start_and_stop_of_browser_download() {
        use std::cell::RefCell;
        use std::rc::Rc;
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
                    let message = self.desktop.message.as_ref().map(|(text, _)| text);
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
        let groups = mirrors::load_mirrors(&client, Url::parse(&input).unwrap()).unwrap();
        let mut mirror = groups
            .into_iter()
            .find(|group| group.host.eq_ignore_ascii_case("FuckingFast"))
            .unwrap();
        let sample = mirror.parts.pop().unwrap();
        mirror.parts = vec![sample];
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
                desktop.input = input;
                desktop.mirrors.push(mirror);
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
