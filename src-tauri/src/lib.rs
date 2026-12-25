//! MagicKitchen — Tauri backend

mod cancel;
mod commands;
mod error;
pub mod formats;
pub mod fs;
mod payload;
mod plugins;
mod superimg;
mod utils;

use tauri::Manager;

pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_fs::init())
        .plugin(tauri_plugin_shell::init())
        .setup(|app| {
            // Папка с ресурсами нужна модулю apk: там лежит встроенный
            // APKEditor.jar.
            if let Ok(dir) = app.path().resource_dir() {
                crate::fs::apk::set_resource_dir(dir.clone());
                crate::plugins::set_resource_dir(dir);
            }

            #[cfg(debug_assertions)]
            {
                let _window = app.get_webview_window("main").unwrap();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::greet,
            commands::kitchen_folder,
            commands::list_projects,
            commands::create_project,
            commands::open_project,
            commands::delete_project,
            commands::cancel_task,
            commands::delete_section,
            commands::set_project_location,
            commands::list_project_images,
            commands::detect_image,
            commands::unpack_image,
            commands::pack_section,
            commands::list_project_sections,
            commands::list_section_dir,
            commands::list_picker_entries,
            commands::picker_places,
            commands::read_text_file,
            commands::write_text_file,
            commands::read_hex_file,
            commands::write_hex_file,
            commands::apk_read_hex,
            commands::apk_write_hex,
            commands::read_resource_table,
            commands::write_resource_table,
            commands::list_image_files,
            commands::extract_image_files,
            commands::open_image,
            commands::delete_image,
            commands::get_supported_formats,
            commands::import_images,
            commands::list_project_apks,
            commands::list_project_arsc,
            commands::apk_list,
            commands::apk_dex_list,
            commands::apk_dex_classes,
            commands::apk_dex_class_read,
            commands::apk_dex_class_write,
            commands::apk_dex_search,
            commands::apk_disassemble,
            commands::apk_resources_table,
            commands::apk_reset_resources_table,
            commands::apk_xml_open,
            commands::apk_xml_reset,
            commands::arsc_unpack,
            commands::arsc_reset_table,
            commands::arsc_pack,
            commands::apk_build,
            commands::apk_tool,
            commands::apk_set_tool,
            commands::list_payload_partitions,
            commands::extract_payload,
            commands::list_super_partitions,
            commands::extract_super_partitions,
            commands::dump_super_info,
            commands::load_super_metadata,
            commands::pack_super,
            commands::selinux_get_settings,
            commands::selinux_set_settings,
            commands::selinux_list_partitions,
            commands::selinux_check,
            commands::selinux_plan,
            commands::selinux_apply,
            commands::list_plugins,
            commands::import_plugin,
            commands::delete_plugin,
            commands::apply_plugin,
            commands::unapply_plugin,
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
