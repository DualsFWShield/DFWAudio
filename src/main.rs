#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if std::env::args().any(|a| a == "--self-test") {
        std::process::exit(dfw_audio::selftest::run_selftest());
    }
    if let Err(e) = dfw_audio::ui::run() {
        eprintln!("Impossible de démarrer l'interface : {e}");
        std::process::exit(1);
    }
}
