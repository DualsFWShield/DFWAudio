#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--self-test") {
        std::process::exit(dfw_audio::selftest::run_selftest());
    }
    // Processus auxiliaire interne de l'autotest « Tout le PC ».
    if let Some(pos) = args.iter().position(|a| a == "--self-test-capture") {
        let out_id = args.get(pos + 1).cloned().unwrap_or_default();
        let path = args
            .get(pos + 2)
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        std::process::exit(dfw_audio::selftest::run_capture_helper(&out_id, &path));
    }
    if let Err(e) = dfw_audio::ui::run() {
        eprintln!("Impossible de démarrer l'interface : {e}");
        std::process::exit(1);
    }
}
