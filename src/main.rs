#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if let Some(code) = dfw_virtual_cables::embedded::try_handle_cli_helper(&args) {
        std::process::exit(code);
    }

    if args.iter().any(|a| a == "--self-test") {
        std::process::exit(dfw_audio::selftest::run_selftest());
    }
    if let Some(pos) = args.iter().position(|a| a == "--self-test-capture") {
        let out_id = args.get(pos + 1).cloned().unwrap_or_default();
        let path = args
            .get(pos + 2)
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        std::process::exit(dfw_audio::selftest::run_capture_helper(&out_id, &path));
    }
    if let Some(pos) = args.iter().position(|a| a == "--self-test-capture-app") {
        let pid: u32 = args
            .get(pos + 1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        let out_id = args.get(pos + 2).cloned().unwrap_or_default();
        let path = args
            .get(pos + 3)
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        std::process::exit(dfw_audio::selftest::run_app_capture_helper(
            pid, &out_id, &path,
        ));
    }

    // Verrou d'instance unique : si l'app tourne déjà, on la réveille et on quitte.
    let Some(_instance_guard) = dfw_audio::single_instance::SingleInstanceGuard::acquire() else {
        return;
    };

    let start_minimized = args
        .iter()
        .any(|a| a == "--minimized" || a == "--background");

    dfw_audio::logger::info(format!(
        "Démarrage de DFW Audio Router v{} (réduit={start_minimized})",
        env!("CARGO_PKG_VERSION")
    ));

    if let Err(e) = dfw_audio::ui::run(start_minimized) {
        dfw_audio::logger::error(format!("Impossible de démarrer l'interface : {e}"));
        eprintln!("Impossible de démarrer l'interface : {e}");
        std::process::exit(1);
    }
}
