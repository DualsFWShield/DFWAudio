use dfw_audio::audio::devices::{enumerate_devices, enumerate_devices_fast, Flow};
use std::time::Instant;

fn main() {
    let t_fast = Instant::now();
    let fast_render = enumerate_devices_fast(Flow::Render);
    let fast_render_ms = t_fast.elapsed().as_secs_f64() * 1000.0;
    println!(
        "enumerate_devices_fast(Render): {:.2} ms ({} appareil(s))",
        fast_render_ms,
        fast_render.as_ref().map(|v| v.len()).unwrap_or(0)
    );

    let t_full = Instant::now();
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
    let full_ms = t_full.elapsed().as_secs_f64() * 1000.0;
    println!("enumerate_devices(Render + Capture): {:.2} ms", full_ms);
}
