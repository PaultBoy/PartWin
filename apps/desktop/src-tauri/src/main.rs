// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let raw_args: Vec<String> = std::env::args().collect();
    if raw_args.get(1).map(String::as_str) == Some("--partwin-enum-handles") {
        let volume = raw_args.get(2).map(String::as_str).unwrap_or_default();
        std::process::exit(
            if partwin_core::fs::handles::run_handle_enumeration_helper(volume).is_ok() {
                0
            } else {
                1
            },
        );
    }
    partwin_desktop_lib::run()
}
