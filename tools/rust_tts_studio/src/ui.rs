use crate::{player::AudioPlayer, tts::{self, TtsConfig, WorkerMessage}};
use crossbeam_channel::{unbounded, Receiver};
use eframe::egui;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    thread,
    time::Duration,
};

pub struct TtsApp {
    input: Option<PathBuf>,
    output_dir: Option<PathBuf>,
    voice: String,
    target_minutes: u32,
    retries: u32,
    pause_ms: u64,
    rate: i32,
    running: bool,
    progress: f32,
    current: usize,
    total: usize,
    current_part: usize,
    chars: usize,
    logs: Vec<String>,
    parts: Vec<PathBuf>,
    rx: Option<Receiver<WorkerMessage>>,
    cancel: Option<Arc<AtomicBool>>,
    player: Option<AudioPlayer>,
    player_error: Option<String>,
    selected_part: Option<usize>,
    status: String,
}

impl TtsApp {
    pub fn new() -> Self {
        let player = AudioPlayer::new();
        let (player, player_error) = match player {
            Ok(p) => (Some(p), None),
            Err(e) => (None, Some(e.to_string())),
        };
        Self {
            input: None, output_dir: None,
            voice: "zh-TW-HsiaoChenNeural".into(),
            target_minutes: 60, retries: 3, pause_ms: 300, rate: 0,
            running: false, progress: 0.0, current: 0, total: 0, current_part: 0,
            chars: 0, logs: Vec::new(), parts: Vec::new(), rx: None, cancel: None,
            player, player_error, selected_part: None, status: "請先選擇要轉換的文件。".into(),
        }
    }

    fn log(&mut self, line: impl Into<String>) {
        self.logs.push(line.into());
        if self.logs.len() > 500 { self.logs.drain(0..100); }
    }

    fn scan_parts(&mut self) {
        self.parts.clear();
        if let Some(dir) = &self.output_dir {
            if let Ok(entries) = fs::read_dir(dir) {
                self.parts = entries.flatten().map(|e| e.path())
                    .filter(|p| p.extension().and_then(|x| x.to_str()).map(|x| x.eq_ignore_ascii_case("mp3")).unwrap_or(false))
                    .collect();
                self.parts.sort();
            }
        }
    }

    fn start(&mut self) {
        let Some(input) = self.input.clone() else { self.status = "請先選擇文件。".into(); return; };
        let output = self.output_dir.clone().unwrap_or_else(|| {
            let mut p = input.clone(); p.set_extension("");
            let mut name = p.file_name().unwrap_or_default().to_os_string();
            name.push("_audio");
            p.with_file_name(name)
        });
        self.output_dir = Some(output.clone());
        let cfg = TtsConfig {
            voice: self.voice.clone(), target_minutes: self.target_minutes,
            retries: self.retries, pause_ms: self.pause_ms, rate: self.rate,
        };
        let (tx, rx) = unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        thread::spawn(move || tts::run_conversion(input, output, cfg, tx, worker_cancel));
        self.rx = Some(rx);
        self.cancel = Some(cancel);
        self.running = true;
        self.progress = 0.0;
        self.current = 0;
        self.total = 0;
        self.logs.clear();
        self.status = "正在轉換，請保持程式開啟。".into();
    }

    fn poll_worker(&mut self) {
        let mut messages = Vec::new();
        if let Some(rx) = &self.rx {
            while let Ok(msg) = rx.try_recv() { messages.push(msg); }
        }
        for msg in messages {
            match msg {
                WorkerMessage::Log(s) => self.log(s),
                WorkerMessage::Prepared { chars, sentences } => {
                    self.chars = chars; self.total = sentences;
                    self.log(format!("文件統計：{chars} 字、{sentences} 句"));
                }
                WorkerMessage::Progress { current, total, part } => {
                    self.current = current; self.total = total; self.current_part = part;
                    self.progress = current as f32 / total.max(1) as f32;
                }
                WorkerMessage::PartReady(path) => {
                    self.log(format!("MP3 已完成：{}", path.display()));
                    self.scan_parts();
                }
                WorkerMessage::Finished { parts, failed, cancelled } => {
                    self.running = false;
                    self.status = if cancelled { "已停止，已完成的分段已保留。".into() }
                        else { format!("轉換完成：{parts} 個 MP3，{failed} 句失敗。") };
                    self.scan_parts();
                    self.log(self.status.clone());
                }
                WorkerMessage::Error(e) => {
                    self.running = false;
                    self.status = format!("轉換錯誤：{e}");
                    self.log(self.status.clone());
                }
            }
        }
    }

    fn play_part(&mut self, path: &Path) {
        if let Some(player) = &mut self.player {
            if let Err(e) = player.play(path) { self.status = format!("播放失敗：{e}"); }
            else { self.status = format!("正在播放：{}", path.display()); }
        } else {
            self.status = self.player_error.clone().unwrap_or_else(|| "音訊播放裝置不可用".into());
        }
    }

    fn open_output(&mut self) {
        if let Some(dir) = &self.output_dir {
            if dir.exists() {
                #[cfg(target_os = "windows")]
                { let _ = std::process::Command::new("explorer").arg(dir).spawn(); }
                #[cfg(not(target_os = "windows"))]
                { let _ = std::process::Command::new("xdg-open").arg(dir).spawn(); }
            }
        }
    }
}

impl eframe::App for TtsApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Ctrl / Cmd + 滾輪：縮放整個介面文字與元件
        let zoom_delta = ctx.input(|i| {
            if i.modifiers.command || i.modifiers.ctrl {
                // 優先使用系統回報的 zoom；否則用滾輪 y 推估
                let zd = i.zoom_delta();
                if (zd - 1.0).abs() > f32::EPSILON {
                    zd
                } else {
                    let scroll = i.smooth_scroll_delta.y;
                    if scroll.abs() > 0.0 {
                        (1.0 + scroll * 0.0015).clamp(0.9, 1.1)
                    } else {
                        1.0
                    }
                }
            } else {
                1.0
            }
        });
        if (zoom_delta - 1.0).abs() > f32::EPSILON {
            let next = (ctx.zoom_factor() * zoom_delta).clamp(0.7, 2.5);
            ctx.set_zoom_factor(next);
        }

        self.poll_worker();
        ctx.request_repaint_after(Duration::from_millis(150));

        egui::TopBottomPanel::top("header").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Rust Text-to-Speech Studio");
                ui.separator();
                ui.label(egui::RichText::new("PDF / HTML / TXT → MP3").color(egui::Color32::LIGHT_BLUE));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label("Microsoft Edge Neural Voice");
                    ui.separator();
                    let z = (ctx.zoom_factor() * 100.0).round() as i32;
                    ui.label(format!("縮放 {z}%（Ctrl+滾輪）"));
                });
            });
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_space(6.0);
            ui.group(|ui| {
                ui.heading("1. 文件來源");
                ui.horizontal(|ui| {
                    if ui.button("選擇文件…").clicked() && !self.running {
                        if let Some(path) = rfd::FileDialog::new()
                            .add_filter("支援的文件", &["pdf", "html", "htm", "txt"])
                            .pick_file() {
                            self.input = Some(path.clone());
                            let mut dir = path.clone(); dir.set_extension("");
                            let mut name = dir.file_name().unwrap_or_default().to_os_string();
                            name.push("_audio");
                            self.output_dir = Some(dir.with_file_name(name));
                            self.scan_parts();
                            self.status = "文件已選取，可以開始轉換。".into();
                        }
                    }
                    if let Some(path) = &self.input {
                        ui.label(path.file_name().unwrap_or_default().to_string_lossy());
                    } else { ui.label("尚未選擇文件"); }
                });
                ui.horizontal(|ui| {
                    ui.label("輸出資料夾：");
                    if let Some(dir) = &self.output_dir { ui.monospace(dir.display().to_string()); }
                    if ui.button("變更…").clicked() && !self.running {
                        if let Some(path) = rfd::FileDialog::new().pick_folder() { self.output_dir = Some(path); self.scan_parts(); }
                    }
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("2. 語音與分段設定");
                egui::Grid::new("settings").num_columns(4).spacing([12.0, 8.0]).show(ui, |ui| {
                    ui.label("語音 Voice");
                    egui::ComboBox::from_id_salt("voice").selected_text(&self.voice).show_ui(ui, |ui| {
                        ui.selectable_value(&mut self.voice, "zh-TW-HsiaoChenNeural".into(), "繁體中文－曉臻（女）");
                        ui.selectable_value(&mut self.voice, "zh-TW-YunJheNeural".into(), "繁體中文－雲哲（男）");
                        ui.selectable_value(&mut self.voice, "zh-CN-XiaoxiaoNeural".into(), "簡體中文－曉曉（女）");
                        ui.selectable_value(&mut self.voice, "en-US-AriaNeural".into(), "English－Aria");
                    });
                    ui.label("語速");
                    ui.add(egui::Slider::new(&mut self.rate, -50..=50).suffix("%"));
                    ui.end_row();

                    ui.label("每段目標");
                    ui.add(egui::DragValue::new(&mut self.target_minutes).range(1..=240).suffix(" 分鐘"));
                    ui.label("失敗重試");
                    ui.add(egui::DragValue::new(&mut self.retries).range(1..=8).suffix(" 次"));
                    ui.end_row();

                    ui.label("句間等待");
                    ui.add(egui::DragValue::new(&mut self.pause_ms).range(0..=5000).suffix(" ms"));
                    ui.label("切檔方式");
                    ui.label("完整句子後切檔（字數估算）");
                    ui.end_row();
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("3. 轉換控制與進度");
                ui.horizontal(|ui| {
                    if ui.add_enabled(!self.running && self.input.is_some(), egui::Button::new("▶ 開始轉換")).clicked() {
                        self.start();
                    }
                    if ui.add_enabled(self.running, egui::Button::new("■ 停止並保留已完成檔案")).clicked() {
                        if let Some(cancel) = &self.cancel { cancel.store(true, Ordering::Relaxed); }
                        self.status = "正在停止；目前進行中的句子完成後會停止。".into();
                    }
                    if ui.button("重新掃描 MP3").clicked() { self.scan_parts(); }
                    if ui.button("開啟輸出資料夾").clicked() { self.open_output(); }
                });
                ui.add(egui::ProgressBar::new(self.progress).show_percentage().animate(self.running));
                ui.horizontal(|ui| {
                    ui.label(format!("進度：{} / {} 句", self.current, self.total));
                    ui.separator();
                    ui.label(format!("目前分段：part_{:03}.mp3", self.current_part.max(1)));
                    ui.separator();
                    ui.label(format!("原始文字：{} 字", self.chars));
                });
                ui.label(&self.status);
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.heading("4. MP3 播放與下載");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.button("停止播放").clicked() {
                            if let Some(p) = &mut self.player { p.stop(); }
                        }
                        if ui.button("播放 / 暫停").clicked() {
                            if let Some(p) = &self.player { p.pause_toggle(); }
                        }
                    });
                });
                if let Some(current) = self.player.as_ref().and_then(|p| p.current()).map(str::to_owned) {
                    ui.label(format!("播放器：{current}"));
                }
                egui::ScrollArea::vertical().max_height(170.0).show(ui, |ui| {
                    if self.parts.is_empty() { ui.label("尚無 MP3 分段。完成轉換後會列在這裡。"); }
                    let mut play = None;
                    let mut copy = None;
                    for (i, path) in self.parts.iter().enumerate() {
                        ui.horizontal(|ui| {
                            let name = path.file_name().unwrap_or_default().to_string_lossy();
                            ui.label(format!("🎵 {name}"));
                            if ui.small_button("▶ 播放").clicked() { play = Some(path.clone()); }
                            if ui.small_button("另存副本…").clicked() { copy = Some(path.clone()); }
                            if let Ok(meta) = fs::metadata(path) {
                                ui.label(format!("{:.1} MB", meta.len() as f64 / 1_048_576.0));
                            }
                            if self.selected_part == Some(i) { ui.label("已選取"); }
                        });
                    }
                    if let Some(path) = play { self.play_part(&path); }
                    if let Some(path) = copy {
                        if let Some(dest) = rfd::FileDialog::new()
                            .set_file_name(
                                path.file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("output.mp3"),
                            )
                            .save_file()
                        {
                            match fs::copy(&path, &dest) {
                                Ok(_) => self.status = format!("已另存：{}", dest.display()),
                                Err(e) => self.status = format!("另存失敗：{e}"),
                            }
                        }
                    }
                });
            });

            ui.add_space(8.0);
            ui.group(|ui| {
                ui.heading("5. 處理記錄");
                egui::ScrollArea::vertical().max_height(125.0).stick_to_bottom(true).show(ui, |ui| {
                    for line in &self.logs { ui.label(egui::RichText::new(line).monospace().size(12.0)); }
                });
            });
        });

        egui::TopBottomPanel::bottom("footer").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("提示：Edge TTS 需要網際網路連線；已產生的 MP3 會保留在輸出資料夾。");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { ui.label("Rust / eframe"); });
            });
        });
    }
}
