#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod model;
mod scanner;
mod treemap;

fn load_app_icon() -> egui::IconData {
    const RGBA: &[u8] = include_bytes!("../assets/icon_64.rgba");
    egui::IconData {
        rgba: RGBA.to_vec(),
        width: 64,
        height: 64,
    }
}

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("FastTree - 极速磁盘空间分析器")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([860.0, 560.0])
            .with_icon(load_app_icon()),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "FastTree",
        options,
        Box::new(|cc| Ok(Box::new(app::FastTreeApp::new(cc)))),
    )
}
