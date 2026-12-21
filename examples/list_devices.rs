use dfw_audio::audio::devices::{enumerate_devices, Flow};

fn main() {
    for flow in [Flow::Render, Flow::Capture] {
        println!("=== {:?} ===", flow);
        match enumerate_devices(flow) {
            Ok(devs) => {
                for d in devs {
                    println!(
                        "{}{} | full={} | {} | max={} | supported={:?}",
                        if d.is_default { "* " } else { "  " },
                        d.display_name,
                        d.name,
                        d.format
                            .map(|f| f.quality_label())
                            .unwrap_or_else(|| "inconnu".into()),
                        d.max_format
                            .map(|f| f.quality_label())
                            .unwrap_or_else(|| "inconnu".into()),
                        d.supported_summary().unwrap_or_else(|| "-".into()),
                    );
                }
            }
            Err(e) => println!("ERREUR: {e}"),
        }
    }
}
