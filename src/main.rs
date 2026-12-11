mod app;
mod auth;
mod body;
mod cache;
mod config;
mod filter;
mod icons;
mod mail;
mod model;
mod oauth;
mod ollama;
mod rules;
mod theme;
mod ui;
mod worker;

fn main() -> eframe::Result {
    env_logger::init();
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Gatekeep")
            .with_app_id("gatekeep")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Gatekeep",
        options,
        Box::new(|cc| Ok(Box::new(app::GatekeepApp::new(cc)))),
    )
}
