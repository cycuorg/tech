mod player;
mod tts;
mod ui;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily};
use std::fs;
use std::path::Path;

fn setup_cjk_fonts(ctx: &egui::Context) {
    // Prefer Traditional Chinese fonts first (Taiwan / zh-TW), then Simplified, then others.
    let candidates = [
        // Microsoft JhengHei (正黑體) — common on Traditional Chinese Windows
        r"C:\Windows\Fonts\msjh.ttc",
        r"C:\Windows\Fonts\msjhbd.ttc",
        // Microsoft YaHei (微軟雅黑)
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyhbd.ttc",
        // MingLiU / PMingLiU
        r"C:\Windows\Fonts\mingliu.ttc",
        r"C:\Windows\Fonts\pmingliu.ttc",
        // Fallback: SimSun / Noto
        r"C:\Windows\Fonts\simsun.ttc",
        r"C:\Windows\Fonts\NotoSansCJK-Regular.ttc",
        r"C:\Windows\Fonts\NotoSansTC-Regular.otf",
        r"C:\Windows\Fonts\NotoSansSC-Regular.otf",
    ];

    let mut fonts = FontDefinitions::default();
    let mut loaded = false;

    for path in candidates {
        let p = Path::new(path);
        if !p.exists() {
            continue;
        }
        match fs::read(p) {
            Ok(data) => {
                let name = "cjk_font".to_owned();
                fonts.font_data.insert(name.clone(), FontData::from_owned(data));
                fonts
                    .families
                    .entry(FontFamily::Proportional)
                    .or_default()
                    .insert(0, name.clone());
                fonts
                    .families
                    .entry(FontFamily::Monospace)
                    .or_default()
                    .push(name);
                loaded = true;
                break;
            }
            Err(_) => continue,
        }
    }

    if loaded {
        ctx.set_fonts(fonts);
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([940.0, 760.0])
            .with_min_inner_size([760.0, 620.0])
            .with_title("Rust Text-to-Speech Studio"),
        ..Default::default()
    };

    eframe::run_native(
        "Rust Text-to-Speech Studio",
        options,
        Box::new(|cc| {
            setup_cjk_fonts(&cc.egui_ctx);
            cc.egui_ctx.set_visuals(eframe::egui::Visuals::dark());
            Ok(Box::new(ui::TtsApp::new()))
        }),
    )
}
