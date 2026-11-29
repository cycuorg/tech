use anyhow::{anyhow, Result};
use rodio::{Decoder, OutputStream, OutputStreamHandle, Sink};
use std::{fs::File, io::BufReader, path::Path};

pub struct AudioPlayer {
    // Keep the stream alive for as long as playback is active.
    _stream: OutputStream,
    handle: OutputStreamHandle,
    sink: Option<Sink>,
    current: Option<String>,
}

impl AudioPlayer {
    pub fn new() -> Result<Self> {
        let (stream, handle) = OutputStream::try_default()
            .map_err(|e| anyhow!("無法初始化音效輸出裝置：{e}"))?;
        Ok(Self { _stream: stream, handle, sink: None, current: None })
    }

    pub fn play(&mut self, path: &Path) -> Result<()> {
        self.stop();
        let file = File::open(path)
            .map_err(|e| anyhow!("無法開啟音訊檔：{} ({e})", path.display()))?;
        let meta = file.metadata().ok();
        if meta.map(|m| m.len() == 0).unwrap_or(false) {
            return Err(anyhow!("音訊檔是空的：{}", path.display()));
        }
        let source = Decoder::new(BufReader::new(file)).map_err(|e| {
            anyhow!(
                "MP3 解碼失敗：{e}（若此檔是舊版串接產生，請刪除後重新轉換）"
            )
        })?;
        let sink = Sink::try_new(&self.handle)?;
        sink.append(source);
        self.current = Some(path.display().to_string());
        self.sink = Some(sink);
        Ok(())
    }

    pub fn pause_toggle(&self) {
        if let Some(sink) = &self.sink {
            if sink.is_paused() { sink.play(); } else { sink.pause(); }
        }
    }

    pub fn stop(&mut self) {
        if let Some(sink) = self.sink.take() { sink.stop(); }
        self.current = None;
    }

    #[allow(dead_code)]
    pub fn is_playing(&self) -> bool {
        self.sink.as_ref().map(|s| !s.is_paused() && !s.empty()).unwrap_or(false)
    }

    pub fn current(&self) -> Option<&str> { self.current.as_deref() }
}
