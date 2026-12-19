use dfw_audio::audio::devices::{enumerate_devices, Flow};

fn main() {
    for flow in [Flow::Render, Flow::Capture] {
        println!("=== {:?} ===", flow);
        match enumerate_devices(flow) {
            Ok(devs) => {
                for d in devs {
                    println!(
                        "{}{} | virtual={} | {} | id={}",
                        if d.is_default { "* " } else { "  " },
                        d.name,
                        d.is_virtual,
                        d.format_label(),
                        d.id
                    );
                }
            }
            Err(e) => println!("ERREUR: {e}"),
        }
    }
}
