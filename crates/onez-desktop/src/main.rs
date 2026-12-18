#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use cpui::{Appearance, Bitmap, Options};
use onez_core::config::AppearancePref;
use onez_core::AppPaths;
use onez_desktop::app::OnezApp;
use onez_desktop::theme;

fn main() -> Result<(), cpui::Error> {
    let paths = AppPaths::discover();
    let config = onez_core::AppConfig::load_or_default(&paths);
    let appearance = match config.appearance {
        AppearancePref::System => Appearance::System,
        AppearancePref::Light => Appearance::Light,
        AppearancePref::Dark => Appearance::Dark,
    };
    // A wider default keeps the conversation fully visible beside the inspector; the saved
    // inner size from the last close takes precedence when it is still usable.
    let (width, height) = match (config.window_width, config.window_height) {
        (Some(width), Some(height)) if width >= 480 && height >= 360 => {
            (width as f32, height as f32)
        }
        _ => (1600.0, 820.0),
    };
    // Embed the window/taskbar icon so the built binary needs no loose asset file.
    let icon = Bitmap::from_png(include_bytes!("../assets/app_icon.png"))
        .expect("the embedded app icon is a valid PNG");
    let options = Options::new("1z · Agent Studio")
        .icon(icon)
        .size(width, height)
        .min_size(980, 640)
        .centered()
        .appearance(appearance)
        .fonts(theme::fonts(&config.ui_font, &config.chat_font))
        .themes(theme::light_theme(), theme::dark_theme());
    let app = OnezApp::connect(paths);
    cpui::run(options, app)
}
