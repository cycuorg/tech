#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use anyhow::{Context, Result};
use eframe::egui;
use image::GenericImageView;
use printpdf::{Image, ImageTransform, Mm, PdfDocument};
use reqwest::blocking::Client;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

enum WorkerMsg {
    Progress {
        current: u32,
        total: u32,
        status: String,
    },
    Log(String),
    Finished(Result<String, String>),
}

struct DownloadJob {
    base_url: String,
    start_page: u32,
    end_page: u32,
    output_path: PathBuf,
    img_dir: PathBuf,
    delay_ms: u64,
    dpi: f64,
    keep_images: bool,
}

struct GetPdfApp {
    base_url: String,
    start_page: String,
    end_page: String,
    output_path: String,
    img_dir: String,
    delay_ms: String,
    dpi: String,
    keep_images: bool,

    is_running: bool,
    progress: f32,
    status_text: String,
    logs: Vec<String>,
    rx: Option<Receiver<WorkerMsg>>,
    cancel_flag: Option<Arc<AtomicBool>>,
    font_status: String,
}

impl Default for GetPdfApp {
    fn default() -> Self {
        Self {
            base_url: "https://where.the/url/is/".to_owned(),
            start_page: "1".to_owned(),
            end_page: "100".to_owned(),
            output_path: "output.pdf".to_owned(),
            img_dir: "images".to_owned(),
            delay_ms: "120".to_owned(),
            dpi: "150.0".to_owned(),
            keep_images: true,

            is_running: false,
            progress: 0.0,
            status_text: "就緒 (Ready)".to_owned(),
            logs: Vec::new(),
            rx: None,
            cancel_flag: None,
            font_status: String::new(),
        }
    }
}

/// 從 Windows 系統字型目錄載入繁體/簡體中文字型 (微軟正黑體、細明體、微軟雅黑等)
fn load_windows_chinese_font(ctx: &egui::Context) -> String {
    let mut fonts = egui::FontDefinitions::default();

    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".to_string());
    let font_dir = PathBuf::from(windir).join("Fonts");

    // 依照優先順序尋找 Windows 內建中文字型
    let candidates = [
        ("msjh.ttc", "微軟正黑體 (msjh.ttc)"),
        ("msjh.ttf", "微軟正黑體 (msjh.ttf)"),
        ("msyh.ttc", "微軟雅黑 (msyh.ttc)"),
        ("msyh.ttf", "微軟雅黑 (msyh.ttf)"),
        ("mingliu.ttc", "細明體 (mingliu.ttc)"),
        ("simsun.ttc", "宋體 (simsun.ttc)"),
        ("kaiu.ttf", "標楷體 (kaiu.ttf)"),
    ];

    let mut loaded_label = "未找到 Windows 中文字型，使用預設字型".to_string();

    for (filename, label) in candidates {
        let path = font_dir.join(filename);
        if path.exists() {
            if let Ok(font_data) = fs::read(&path) {
                let font_key = "windows_cjk".to_owned();
                fonts
                    .font_data
                    .insert(font_key.clone(), egui::FontData::from_owned(font_data));

                if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                    vec.insert(0, font_key.clone());
                }
                if let Some(vec) = fonts.families.get_mut(&egui::FontFamily::Monospace) {
                    vec.push(font_key);
                }

                loaded_label = format!("已載入系統字型：{}", label);
                break;
            }
        }
    }

    ctx.set_fonts(fonts);
    loaded_label
}

fn download_image(client: &Client, url: &str, dest: &Path) -> Result<bool> {
    if dest.exists() {
        if let Ok(meta) = fs::metadata(dest) {
            if meta.len() > 0 && image::open(dest).is_ok() {
                return Ok(true);
            }
        }
    }

    let resp = client
        .get(url)
        .send()
        .with_context(|| format!("請求失敗: {}", url))?;

    if !resp.status().is_success() {
        return Ok(false);
    }

    let bytes = resp
        .bytes()
        .with_context(|| format!("讀取資料失敗: {}", url))?;

    if bytes.is_empty() {
        return Ok(false);
    }

    if image::load_from_memory(&bytes).is_err() {
        return Ok(false);
    }

    let mut file = File::create(dest)
        .with_context(|| format!("建立檔案失敗: {}", dest.display()))?;
    file.write_all(&bytes)
        .with_context(|| format!("寫入檔案失敗: {}", dest.display()))?;

    Ok(true)
}

fn create_merged_pdf(
    image_paths: &[PathBuf],
    output_path: &Path,
    dpi: f64,
    tx: &Sender<WorkerMsg>,
) -> Result<usize> {
    if image_paths.is_empty() {
        anyhow::bail!("沒有可用的有效圖片可合併為 PDF。");
    }

    let mm_per_inch = 25.4_f64;
    let mut valid_items: Vec<(image::DynamicImage, f32, f32)> = Vec::new();

    for path in image_paths {
        match image::open(path) {
            Ok(img) => {
                let (w_px, h_px) = img.dimensions();
                if w_px > 0 && h_px > 0 {
                    let w_mm = ((w_px as f64 / dpi) * mm_per_inch) as f32;
                    let h_mm = ((h_px as f64 / dpi) * mm_per_inch) as f32;
                    valid_items.push((img, w_mm, h_mm));
                }
            }
            Err(e) => {
                let _ = tx.send(WorkerMsg::Log(format!(
                    "[警告] 略過無法讀取的圖片 {}: {}",
                    path.display(),
                    e
                )));
            }
        }
    }

    if valid_items.is_empty() {
        anyhow::bail!("所有下載的檔案皆無效或無法解碼為圖片。");
    }

    let (first_img, first_w_mm, first_h_mm) = &valid_items[0];
    let (doc, page1, layer1) = PdfDocument::new(
        "Merged PDF",
        Mm(*first_w_mm),
        Mm(*first_h_mm),
        "Page 1",
    );

    let first_layer = doc.get_page(page1).get_layer(layer1);
    let first_pdf_image = Image::from_dynamic_image(first_img);
    let (first_w_px, first_h_px) = first_img.dimensions();
    let first_scale_x = (*first_w_mm as f64 / (first_w_px as f64 / dpi * mm_per_inch)) as f32;
    let first_scale_y = (*first_h_mm as f64 / (first_h_px as f64 / dpi * mm_per_inch)) as f32;

    first_pdf_image.add_to_layer(
        first_layer,
        ImageTransform {
            translate_x: Some(Mm(0.0)),
            translate_y: Some(Mm(0.0)),
            scale_x: Some(first_scale_x),
            scale_y: Some(first_scale_y),
            dpi: Some(dpi as f32),
            ..Default::default()
        },
    );

    for (idx, (dyn_img, w_mm, h_mm)) in valid_items.iter().enumerate().skip(1) {
        let (page_idx, layer_idx) =
            doc.add_page(Mm(*w_mm), Mm(*h_mm), &format!("Page {}", idx + 1));
        let layer = doc.get_page(page_idx).get_layer(layer_idx);
        let pdf_image = Image::from_dynamic_image(dyn_img);

        let (w_px, h_px) = dyn_img.dimensions();
        let scale_x = (*w_mm as f64 / (w_px as f64 / dpi * mm_per_inch)) as f32;
        let scale_y = (*h_mm as f64 / (h_px as f64 / dpi * mm_per_inch)) as f32;

        pdf_image.add_to_layer(
            layer,
            ImageTransform {
                translate_x: Some(Mm(0.0)),
                translate_y: Some(Mm(0.0)),
                scale_x: Some(scale_x),
                scale_y: Some(scale_y),
                dpi: Some(dpi as f32),
                ..Default::default()
            },
        );
    }

    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let out_file = File::create(output_path)
        .with_context(|| format!("建立 PDF 檔案失敗: {}", output_path.display()))?;
    let mut writer = BufWriter::new(out_file);
    doc.save(&mut writer)
        .context("寫入 PDF 輸出失敗")?;
    writer.flush()?;

    Ok(valid_items.len())
}

fn run_job(job: DownloadJob, tx: Sender<WorkerMsg>, cancel: Arc<AtomicBool>) -> Result<String> {
    fs::create_dir_all(&job.img_dir)
        .with_context(|| format!("無法建立圖片暫存目錄: {}", job.img_dir.display()))?;

    let client = Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .context("初始化 HTTP 客戶端失敗")?;

    let total = job.end_page - job.start_page + 1;
    let base = job.base_url.trim_end_matches('/');
    let mut downloaded_paths: Vec<PathBuf> = Vec::new();
    let mut missing_count = 0usize;

    for (idx, i) in (job.start_page..=job.end_page).enumerate() {
        if cancel.load(Ordering::Relaxed) {
            anyhow::bail!("使用者已取消作業。");
        }

        let current = (idx + 1) as u32;
        let url = format!("{}/{}.jpg", base, i);
        let dest = job.img_dir.join(format!("{}.jpg", i));

        let _ = tx.send(WorkerMsg::Progress {
            current,
            total,
            status: format!("正在下載第 {}/{} 張 ({}.jpg)...", current, total, i),
        });

        match download_image(&client, &url, &dest) {
            Ok(true) => {
                downloaded_paths.push(dest);
            }
            Ok(false) => {
                missing_count += 1;
                let _ = tx.send(WorkerMsg::Log(format!("[略過] 找不到或無效的圖片: {}", url)));
            }
            Err(e) => {
                missing_count += 1;
                let _ = tx.send(WorkerMsg::Log(format!("[錯誤] {} -> {}", url, e)));
            }
        }

        if i < job.end_page && job.delay_ms > 0 {
            thread::sleep(Duration::from_millis(job.delay_ms));
        }
    }

    if cancel.load(Ordering::Relaxed) {
        anyhow::bail!("使用者已取消作業。");
    }

    let _ = tx.send(WorkerMsg::Progress {
        current: total,
        total,
        status: format!(
            "下載完成（成功 {} 張，略過 {} 張），正在合併為 PDF...",
            downloaded_paths.len(),
            missing_count
        ),
    });
    let _ = tx.send(WorkerMsg::Log(format!(
        "已取得 {} 張有效圖片（略過 {} 張），開始產生 PDF...",
        downloaded_paths.len(),
        missing_count
    )));

    let merged_pages = create_merged_pdf(&downloaded_paths, &job.output_path, job.dpi, &tx)?;

    if !job.keep_images {
        for p in downloaded_paths {
            let _ = fs::remove_file(p);
        }
        let _ = tx.send(WorkerMsg::Log("已清理暫存圖片檔案。".to_owned()));
    }

    Ok(format!(
        "完成！已成功產生 PDF：{}（共 {} 頁）",
        job.output_path.display(),
        merged_pages
    ))
}

impl GetPdfApp {
    fn start_download(&mut self, ctx: &egui::Context) {
        let base_url = self.base_url.trim().to_string();
        if base_url.is_empty() {
            self.status_text = "錯誤：請輸入圖片基礎網址 (URL)".to_owned();
            return;
        }

        let start_page: u32 = match self.start_page.trim().parse() {
            Ok(v) if v >= 1 => v,
            _ => {
                self.status_text = "錯誤：起始頁碼 (Start Page) 必須為大於等於 1 的正整數".to_owned();
                return;
            }
        };

        let end_page: u32 = match self.end_page.trim().parse() {
            Ok(v) if v >= start_page => v,
            _ => {
                self.status_text = "錯誤：結束頁碼 (End Page) 必須大於或等於起始頁碼".to_owned();
                return;
            }
        };

        let output_str = self.output_path.trim();
        if output_str.is_empty() {
            self.status_text = "錯誤：請輸入輸出 PDF 檔案名稱".to_owned();
            return;
        }
        let mut output_path = PathBuf::from(output_str);
        if output_path.extension().is_none() {
            output_path.set_extension("pdf");
        }

        let img_dir = if self.img_dir.trim().is_empty() {
            PathBuf::from("images")
        } else {
            PathBuf::from(self.img_dir.trim())
        };

        let delay_ms: u64 = self.delay_ms.trim().parse().unwrap_or(120);
        let dpi: f64 = self
            .dpi
            .trim()
            .parse()
            .ok()
            .filter(|&d| d > 0.0)
            .unwrap_or(150.0);

        let job = DownloadJob {
            base_url,
            start_page,
            end_page,
            output_path,
            img_dir,
            delay_ms,
            dpi,
            keep_images: self.keep_images,
        };

        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_clone = Arc::clone(&cancel);
        let ctx_clone = ctx.clone();

        self.is_running = true;
        self.progress = 0.0;
        self.logs.clear();
        self.status_text = "準備開始下載...".to_owned();
        self.rx = Some(rx);
        self.cancel_flag = Some(cancel);

        thread::spawn(move || {
            let res = run_job(job, tx.clone(), cancel_clone)
                .map_err(|e| format!("{:#}", e));
            let _ = tx.send(WorkerMsg::Finished(res));
            ctx_clone.request_repaint();
        });
    }
}

impl eframe::App for GetPdfApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(rx) = &self.rx {
            let mut finished = false;
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    WorkerMsg::Progress {
                        current,
                        total,
                        status,
                    } => {
                        self.progress = if total > 0 {
                            current as f32 / total as f32
                        } else {
                            0.0
                        };
                        self.status_text = status;
                    }
                    WorkerMsg::Log(line) => {
                        self.logs.push(line);
                    }
                    WorkerMsg::Finished(res) => {
                        finished = true;
                        match res {
                            Ok(summary) => {
                                self.progress = 1.0;
                                self.status_text = summary.clone();
                                self.logs.push(summary);
                            }
                            Err(err) => {
                                self.status_text = format!("失敗：{}", err);
                                self.logs.push(format!("[失敗] {}", err));
                            }
                        }
                    }
                }
            }
            if finished {
                self.is_running = false;
                self.rx = None;
                self.cancel_flag = None;
            } else {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("圖檔批次下載與 PDF 合併工具");
            ui.label(
                egui::RichText::new(&self.font_status)
                    .size(12.0)
                    .color(egui::Color32::GRAY),
            );
            ui.add_space(8.0);
            ui.separator();
            ui.add_space(8.0);

            egui::Grid::new("params_grid")
                .num_columns(2)
                .spacing([12.0, 10.0])
                .show(ui, |ui| {
                    // 1. URL
                    ui.label("圖片網址 (Base URL)：");
                    ui.add_enabled(
                        !self.is_running,
                        egui::TextEdit::singleline(&mut self.base_url)
                            .desired_width(420.0)
                            .hint_text("例如：https://taolibrary.com/category/category73/c73002/large"),
                    );
                    ui.end_row();

                    // 2. Start & End page
                    ui.label("頁碼範圍 (Start ~ End)：");
                    ui.horizontal(|ui| {
                        ui.label("起始頁：");
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.start_page).desired_width(70.0),
                        );
                        ui.add_space(12.0);
                        ui.label("結束頁：");
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.end_page).desired_width(70.0),
                        );
                    });
                    ui.end_row();

                    // 3. Output PDF filename
                    ui.label("輸出 PDF 檔名 (Output)：");
                    ui.horizontal(|ui| {
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.output_path)
                                .desired_width(330.0)
                                .hint_text("output.pdf"),
                        );
                        if ui
                            .add_enabled(!self.is_running, egui::Button::new("瀏覽..."))
                            .clicked()
                        {
                            if let Some(path) = rfd::FileDialog::new()
                                .add_filter("PDF 文件", &["pdf"])
                                .set_file_name(&self.output_path)
                                .save_file()
                            {
                                self.output_path = path.display().to_string();
                            }
                        }
                    });
                    ui.end_row();

                    // 4. Advanced / Optional parameters
                    ui.label("進階選項：");
                    ui.horizontal(|ui| {
                        ui.label("暫存資料夾：");
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.img_dir).desired_width(90.0),
                        );
                        ui.add_space(6.0);
                        ui.label("間隔(ms)：");
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.delay_ms).desired_width(50.0),
                        );
                        ui.add_space(6.0);
                        ui.label("DPI：");
                        ui.add_enabled(
                            !self.is_running,
                            egui::TextEdit::singleline(&mut self.dpi).desired_width(50.0),
                        );
                    });
                    ui.end_row();

                    ui.label("");
                    ui.add_enabled(
                        !self.is_running,
                        egui::Checkbox::new(&mut self.keep_images, "合併完成後保留下載的 JPG 圖片檔"),
                    );
                    ui.end_row();
                });

            ui.add_space(12.0);

            // Action buttons
            ui.horizontal(|ui| {
                if !self.is_running {
                    let start_btn = egui::Button::new(
                        egui::RichText::new("▶ 開始下載並合併 PDF").size(15.0),
                    )
                    .min_size(egui::vec2(180.0, 34.0));

                    if ui.add(start_btn).clicked() {
                        self.start_download(ctx);
                    }
                } else {
                    let cancel_btn = egui::Button::new(
                        egui::RichText::new("⏹ 取消作業").size(15.0),
                    )
                    .min_size(egui::vec2(140.0, 34.0));

                    if ui.add(cancel_btn).clicked() {
                        if let Some(flag) = &self.cancel_flag {
                            flag.store(true, Ordering::Relaxed);
                            self.status_text = "正在取消中...".to_owned();
                        }
                    }
                }
            });

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(8.0);

            // Progress bar & status
            ui.label(egui::RichText::new(&self.status_text).strong());
            ui.add_space(4.0);
            ui.add(
                egui::ProgressBar::new(self.progress)
                    .show_percentage()
                    .animate(self.is_running),
            );

            ui.add_space(10.0);
            ui.label("執行紀錄：");
            egui::Frame::group(ui.style()).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(180.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if self.logs.is_empty() {
                            ui.label(
                                egui::RichText::new("尚無紀錄...")
                                    .color(egui::Color32::GRAY),
                            );
                        } else {
                            for log in &self.logs {
                                ui.label(log);
                            }
                        }
                    });
            });
        });
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([620.0, 520.0])
            .with_min_inner_size([560.0, 460.0])
            .with_title("PDF 圖片下載合併工具"),
        ..Default::default()
    };

    eframe::run_native(
        "PDF 圖片下載合併工具",
        options,
        Box::new(|cc| {
            let font_status = load_windows_chinese_font(&cc.egui_ctx);
            let mut app = GetPdfApp::default();
            app.font_status = font_status;
            Ok(Box::new(app))
        }),
    )
}
