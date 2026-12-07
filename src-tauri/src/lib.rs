mod castlog;
mod commands;
mod dlna;
pub mod imageutil;
pub mod infer;
mod media;
pub mod models;
pub mod ocr;
mod scan;
mod state;

use state::{AppPaths, AppState};
use tauri::Manager;

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_fs::init())
        .setup(|app| {
            let paths = AppPaths::resolve(&app.handle());
            app.manage(AppState::new(paths));
            tauri::async_runtime::spawn(async {
                if let Ok(port) = dlna::ensure_server().await {
                    dlna::start_renderer(port);
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_env_info,
            commands::estimate_expression,
            commands::preview_playlist,
            commands::start_scan,
            commands::stop_scan,
            commands::get_results,
            commands::export_playlist,
            commands::rename_item,
            commands::recognize_items,
            commands::dlna_discover,
            commands::dlna_push,
            commands::cast_server_info,
            commands::cast_log,
            commands::cast_clear,
            commands::cast_export,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
