use anyhow::{anyhow, Context, Result};
use crossbeam_channel::Sender;
use msedge_tts::tts::client::connect as edge_connect;
use msedge_tts::tts::SpeechConfig;
use regex::Regex;
use std::{
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{atomic::{AtomicBool, Ordering}, Arc},
    time::Duration,
};

#[derive(Clone, Debug)]
pub struct TtsConfig {
    pub voice: String,
    pub target_minutes: u32,
    pub retries: u32,
    pub pause_ms: u64,
    pub rate: i32,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            voice: "zh-TW-HsiaoChenNeural".into(),
            target_minutes: 60,
            retries: 3,
            pause_ms: 300,
            rate: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub enum WorkerMessage {
    Log(String),
    Prepared { chars: usize, sentences: usize },
    Progress { current: usize, total: usize, part: usize },
    PartReady(PathBuf),
    Finished { parts: usize, failed: usize, cancelled: bool },
    Error(String),
}

pub fn extract_text(path: &Path) -> Result<String> {
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "pdf" => pdf_extract::extract_text(path)
            .with_context(|| format!("PDF 文字抽取失敗：{}", path.display())),
        "html" | "htm" => {
            let bytes = fs::read(path)?;
            let html = String::from_utf8_lossy(&bytes);
            let cleaned = Regex::new(r"(?is)<(script|style|noscript|meta)[^>]*>.*?</\1\s*>")
                .unwrap().replace_all(&html, " ");
            Ok(html2text::from_read(cleaned.as_bytes(), 100))
        }
        "txt" => {
            let bytes = fs::read(path)?;
            match String::from_utf8(bytes.clone()) {
                Ok(s) => Ok(s),
                Err(_) => {
                    let (decoded, _, _) = encoding_rs::BIG5.decode(&bytes);
                    Ok(decoded.into_owned())
                }
            }
        }
        _ => Err(anyhow!("不支援的檔案格式，請選擇 PDF、HTML、HTM 或 TXT。")),
    }
}

pub fn split_sentences(input: &str) -> Vec<String> {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let whitespace = Regex::new(r"[ \t]+").unwrap().replace_all(&normalized, " ");
    let compact = Regex::new(r"\n+").unwrap().replace_all(&whitespace, " ");
    let trimmed = compact.trim();
    if trimmed.is_empty() { return Vec::new(); }
    let mut result = Vec::new();
    let mut sentence = String::new();
    for ch in trimmed.chars() {
        sentence.push(ch);
        if matches!(ch, '。' | '！' | '？' | '!' | '?') {
            let item = sentence.trim();
            if !item.is_empty() { result.push(item.to_owned()); }
            sentence.clear();
        }
    }
    let tail = sentence.trim();
    if !tail.is_empty() { result.push(tail.to_owned()); }
    result
}

// Edge TTS has a per-request text-size limit. Split unusually long sentences
// without using regex look-behind (the Rust regex crate does not support it).
fn bound_sentence(s: &str, max_chars: usize) -> Vec<String> {
    if s.chars().count() <= max_chars { return vec![s.to_owned()]; }
    let mut out = Vec::new();
    let mut chunk = String::new();
    for ch in s.chars() {
        chunk.push(ch);
        let count = chunk.chars().count();
        if count >= max_chars && matches!(ch, '，' | '、' | '；' | ',' | ';' | ' ' | '。' | '！' | '？') {
            let item = chunk.trim();
            if !item.is_empty() { out.push(item.to_owned()); }
            chunk.clear();
        } else if count >= max_chars + 200 {
            let item = chunk.trim();
            if !item.is_empty() { out.push(item.to_owned()); }
            chunk.clear();
        }
    }
    let tail = chunk.trim();
    if !tail.is_empty() { out.push(tail.to_owned()); }
    out
}

fn synthesize_one(text: &str, cfg: &TtsConfig) -> Result<Vec<u8>> {
    // msedge-tts (git) 使用 Sec-MS-GEC v2，可避開 2026-10 起的 403。
    let speech = SpeechConfig {
        voice_name: cfg.voice.clone(),
        audio_format: "audio-24khz-48kbitrate-mono-mp3".into(),
        pitch: 0,
        rate: cfg.rate,
        volume: 0,
    };
    let mut client = edge_connect().map_err(|e| map_edge_err(e))?;
    let result = client
        .synthesize(text, &speech)
        .map_err(|e| map_edge_err(e))?;
    if result.audio_bytes.is_empty() {
        return Err(anyhow!("TTS 服務沒有回傳音訊資料"));
    }
    // 只保留 MPEG 音訊 frame，去掉 ID3 / 尾端 TAG，避免多段串接後無法播放。
    let frames = extract_mp3_frames(&result.audio_bytes);
    if frames.is_empty() {
        return Err(anyhow!("TTS 回傳資料中找不到有效的 MP3 frame"));
    }
    Ok(frames)
}

/// 從 Edge TTS 回傳的 MP3 blob 中抽出可串接的 MPEG 音訊 frame。
///
/// 每句合成結果通常是「完整小檔」（可能含 ID3v2、Xing/LAME、ID3v1）。
/// 直接 `write_all` 串在一起時，多數播放器（含 rodio）只認第一段或直接解碼失敗。
/// 這裡去掉中繼標籤，只留下從第一個 frame sync（0xFFE?）開始的音訊資料。
fn extract_mp3_frames(data: &[u8]) -> Vec<u8> {
    if data.is_empty() {
        return Vec::new();
    }

    let mut i = 0usize;

    // 跳過 ID3v2（10 byte header + size，synchsafe integer）
    if data.len() >= 10 && data.starts_with(b"ID3") {
        let size = ((data[6] as usize) << 21)
            | ((data[7] as usize) << 14)
            | ((data[8] as usize) << 7)
            | (data[9] as usize);
        i = 10 + size;
        if i > data.len() {
            i = 0;
        }
    }

    // 找到第一個 MPEG frame sync：11 個 1-bit → 0xFF，下一 byte 高 3 bit 為 1
    let mut frame_start = None;
    while i + 1 < data.len() {
        if data[i] == 0xFF && (data[i + 1] & 0xE0) == 0xE0 {
            frame_start = Some(i);
            break;
        }
        i += 1;
    }
    let Some(start) = frame_start else {
        return Vec::new();
    };

    // 去掉尾端 ID3v1（最後 128 bytes 以 "TAG" 開頭）
    let mut end = data.len();
    if end >= start + 128 && &data[end - 128..end - 125] == b"TAG" {
        end -= 128;
    }

    data[start..end].to_vec()
}

/// 若第一個 frame 是 Xing / Info 標頭 frame，則略過它，回傳後續 frame 位元組。
/// 無法判斷時回傳 None（呼叫端保留原資料）。
fn skip_xing_frame(frames: &[u8]) -> Option<Vec<u8>> {
    if frames.len() < 4 {
        return None;
    }
    if frames[0] != 0xFF || (frames[1] & 0xE0) != 0xE0 {
        return None;
    }
    let header = u32::from_be_bytes([frames[0], frames[1], frames[2], frames[3]]);
    let frame_len = mp3_frame_length(header)?;
    if frame_len < 4 || frame_len > frames.len() {
        return None;
    }
    // Xing/Info 標記出現在 frame 內側資訊區（mpeg1 mono 約 offset 21，stereo 36；
    // mpeg2 更短）。在整個第一 frame 內搜尋即可。
    let first = &frames[..frame_len];
    let is_xing = first.windows(4).any(|w| w == b"Xing" || w == b"Info");
    if is_xing && frame_len < frames.len() {
        Some(frames[frame_len..].to_vec())
    } else {
        None
    }
}

/// 依 MPEG header 計算 frame 位元組長度。僅處理 Layer III。
fn mp3_frame_length(header: u32) -> Option<usize> {
    let version_id = (header >> 19) & 0b11;
    let layer = (header >> 17) & 0b11;
    let bitrate_idx = (header >> 12) & 0b1111;
    let sample_idx = (header >> 10) & 0b11;
    let padding = (header >> 9) & 1;

    // layer must be III (01 in the 2-bit field is Layer III)
    if layer != 0b01 || bitrate_idx == 0 || bitrate_idx == 0b1111 || sample_idx == 0b11 {
        return None;
    }

    // bitrate tables (kbps) for Layer III
    let bitrate = match version_id {
        // MPEG1
        0b11 => {
            const T: [u32; 16] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 0];
            T[bitrate_idx as usize]
        }
        // MPEG2 / 2.5
        _ => {
            const T: [u32; 16] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160, 0];
            T[bitrate_idx as usize]
        }
    };
    if bitrate == 0 {
        return None;
    }

    let sample_rate = match (version_id, sample_idx) {
        (0b11, 0b00) => 44100u32,
        (0b11, 0b01) => 48000,
        (0b11, 0b10) => 32000,
        (0b10, 0b00) => 22050,
        (0b10, 0b01) => 24000,
        (0b10, 0b10) => 16000,
        (0b00, 0b00) => 11025,
        (0b00, 0b01) => 12000,
        (0b00, 0b10) => 8000,
        _ => return None,
    };

    // MPEG1 Layer III: 144 * bitrate * 1000 / sample_rate + padding
    // MPEG2/2.5 Layer III: 72 * bitrate * 1000 / sample_rate + padding
    let coeff = if version_id == 0b11 { 144u32 } else { 72u32 };
    let len = (coeff * bitrate * 1000 / sample_rate + padding) as usize;
    if len < 4 {
        None
    } else {
        Some(len)
    }
}

fn map_edge_err(e: impl std::fmt::Display) -> anyhow::Error {
    let msg = e.to_string();
    if msg.contains("403") || msg.to_ascii_lowercase().contains("forbidden") {
        anyhow!(
            "Edge TTS 連線被拒絕 (HTTP 403 Forbidden)。\
             可能原因：Sec-MS-GEC 驗證過期、地區限制或網路攔截。\
             請確認系統時間正確、可連外網，必要時使用可連到 speech.platform.bing.com 的網路環境後重試。\
             原始錯誤：{msg}"
        )
    } else {
        anyhow!("{msg}")
    }
}

fn part_path(dir: &Path, number: usize) -> PathBuf {
    dir.join(format!("part_{number:03}.mp3"))
}

pub fn run_conversion(
    input: PathBuf,
    output_dir: PathBuf,
    cfg: TtsConfig,
    tx: Sender<WorkerMessage>,
    cancel: Arc<AtomicBool>,
) {
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        convert_inner(input, output_dir, cfg, &tx, &cancel)
    }));
    match result {
        Ok(Ok((parts, failed, was_cancelled))) => {
            let _ = tx.send(WorkerMessage::Finished { parts, failed, cancelled: was_cancelled });
        }
        Ok(Err(e)) => { let _ = tx.send(WorkerMessage::Error(format!("{e:#}"))); }
        Err(_) => { let _ = tx.send(WorkerMessage::Error("背景轉換工作發生未預期錯誤".into())); }
    }
}

fn convert_inner(
    input: PathBuf, output_dir: PathBuf, cfg: TtsConfig,
    tx: &Sender<WorkerMessage>, cancel: &Arc<AtomicBool>,
) -> Result<(usize, usize, bool)> {
    fs::create_dir_all(&output_dir)?;
    let _ = tx.send(WorkerMessage::Log(format!("讀取文件：{}", input.display())));
    let raw = extract_text(&input)?;
    let mut sentences = split_sentences(&raw);
    sentences = sentences.into_iter().flat_map(|s| bound_sentence(&s, 2800)).collect();
    if sentences.is_empty() { return Err(anyhow!("文件中沒有抽取到可轉換的文字。")); }
    let total = sentences.len();
    let _ = tx.send(WorkerMessage::Prepared { chars: raw.chars().count(), sentences: total });
    let _ = tx.send(WorkerMessage::Log(format!("抽取 {} 個字，切分為 {} 句。", raw.chars().count(), total)));

    let target_seconds = (cfg.target_minutes.max(1) * 60) as f64;
    let mut part = 1usize;
    let mut current_seconds = 0.0f64;
    let mut current_count = 0usize;
    let mut current_file: Option<File> = None;
    let mut failed: Vec<(usize, String)> = Vec::new();

    for (idx, sentence) in sentences.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            let _ = tx.send(WorkerMessage::Log("收到停止要求，保留已完成的 MP3 分段。".into()));
            break;
        }

        let estimate = sentence.chars().count() as f64 / 4.5;
        if current_count > 0 && current_seconds + estimate >= target_seconds {
            current_file.take();
            let finished = part_path(&output_dir, part);
            let _ = tx.send(WorkerMessage::PartReady(finished));
            part += 1;
            current_seconds = 0.0;
            current_count = 0;
        }

        if current_file.is_none() {
            let path = part_path(&output_dir, part);
            current_file = Some(OpenOptions::new().create(true).append(true).open(&path)?);
            let _ = tx.send(WorkerMessage::Log(format!("建立／續寫 {}", path.display())));
        }

        let mut success = None;
        for attempt in 1..=cfg.retries.max(1) {
            match synthesize_one(sentence, &cfg) {
                Ok(bytes) => { success = Some(bytes); break; }
                Err(e) => {
                    let _ = tx.send(WorkerMessage::Log(format!(
                        "第 {} 句 TTS 失敗 ({}/{}): {}", idx + 1, attempt, cfg.retries.max(1), e
                    )));
                    if attempt < cfg.retries.max(1) {
                        // 403 時拉長等待，給 token 時間窗與網路狀態恢復空間
                        let is_forbidden = e.to_string().contains("403")
                            || e.to_string().to_ascii_lowercase().contains("forbidden");
                        let secs = if is_forbidden {
                            (attempt * 8).min(30)
                        } else {
                            (attempt * 3).min(15)
                        };
                        std::thread::sleep(Duration::from_secs(secs as u64));
                    }
                }
            }
        }

        if let Some(mut bytes) = success {
            // 第二句起略過可能的 Xing/Info 虛擬 frame，避免多個 VBR 標頭干擾播放器
            if current_count > 0 {
                if let Some(rest) = skip_xing_frame(&bytes) {
                    bytes = rest;
                }
            }
            if !bytes.is_empty() {
                let file = current_file.as_mut().unwrap();
                file.write_all(&bytes)?;
                file.flush()?;
                current_seconds += estimate;
                current_count += 1;
            } else {
                failed.push((idx + 1, sentence.clone()));
            }
        } else {
            failed.push((idx + 1, sentence.clone()));
        }

        let _ = tx.send(WorkerMessage::Progress { current: idx + 1, total, part });
        if cfg.pause_ms > 0 { std::thread::sleep(Duration::from_millis(cfg.pause_ms)); }
    }

    current_file.take();
    if part > 0 {
        let p = part_path(&output_dir, part);
        if p.exists() { let _ = tx.send(WorkerMessage::PartReady(p)); }
    }
    if !failed.is_empty() {
        let mut f = File::create(output_dir.join("tts_failed.txt"))?;
        for (n, sentence) in &failed {
            writeln!(f, "{n}\t{sentence}")?;
        }
    }
    let was_cancelled = cancel.load(Ordering::Relaxed);
    let completed_parts = (1..=part).filter(|n| part_path(&output_dir, *n).exists()).count();
    let _ = tx.send(WorkerMessage::Log(format!(
        "工作結束：{} 個 MP3 分段，{} 句失敗。", completed_parts, failed.len()
    )));
    Ok((completed_parts, failed.len(), was_cancelled))
}
