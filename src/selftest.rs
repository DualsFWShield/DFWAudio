//! Autotest audio live sans interface : vérifie sur les vrais endpoints WASAPI
//! le multi-sorties avec courbe perceptive, le passe-haut, le passe-bas 100 Hz
//! (caisson 24 dB/oct), le loopback, « Tout le PC » et la capture d'une
//! application individuelle par PID.

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{enumerate_devices, DeviceInfo, Flow};
use crate::audio::output::{LatencyMode, StreamMode, TestSignal};
use crate::audio::volume::output_slider_to_gain;
use crate::engine::{Engine, EngineEvent, RouteSpec};
use crate::filter::FilterSlope;
use std::fs::File;
use std::io::Write;
use std::thread;
use std::time::Duration;

fn log(lines: &mut Vec<String>, s: impl Into<String>) {
    let s = s.into();
    println!("{s}");
    lines.push(s);
}

fn pick_virtual_outputs(render: &[DeviceInfo]) -> Vec<DeviceInfo> {
    let mut cables: Vec<DeviceInfo> = render
        .iter()
        .filter(|d| d.is_virtual && d.name.to_lowercase().contains("cable"))
        .cloned()
        .collect();
    if cables.len() < 3 {
        let mut others: Vec<DeviceInfo> = render
            .iter()
            .filter(|d| d.is_virtual && !d.name.to_lowercase().contains("cable"))
            .cloned()
            .collect();
        cables.append(&mut others);
    }
    if cables.len() < 3 {
        let mut others: Vec<DeviceInfo> = render
            .iter()
            .filter(|d| !d.is_virtual && !d.is_default)
            .cloned()
            .collect();
        cables.append(&mut others);
    }
    cables
}

fn drain_errors(engine: &Engine) -> Vec<String> {
    let mut errs = Vec::new();
    while let Ok(ev) = engine.events.try_recv() {
        match ev {
            EngineEvent::OutputStopped { id, error: Some(e) } => {
                errs.push(format!("sortie {id} : {e}"));
            }
            EngineEvent::RouteError { route_id, error } => {
                errs.push(format!("route {route_id} : {error}"));
            }
            _ => {}
        }
    }
    errs
}

fn read_result_file(path: &std::path::Path) -> Result<(f32, String, Vec<String>), String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let _ = std::fs::remove_file(path);
    let mut peak = 0.0f32;
    let mut info = String::from("aucune info");
    let mut errs = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("peak=") {
            peak = v.parse().unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("err=") {
            errs.push(v.to_string());
        } else if let Some(v) = line.strip_prefix("info=") {
            info = v.to_string();
        } else if let Some(v) = line.strip_prefix("fatal=") {
            return Err(v.to_string());
        }
    }
    Ok((peak, info, errs))
}

pub fn run_selftest() -> i32 {
    let mut lines: Vec<String> = Vec::new();
    let mut failures = 0usize;

    let render = match enumerate_devices(Flow::Render) {
        Ok(d) => d,
        Err(e) => {
            log(&mut lines, format!("FAIL énumération : {e}"));
            return finish(lines, 1);
        }
    };
    log(&mut lines, format!("Sorties actives détectées : {}", render.len()));
    let virt = pick_virtual_outputs(&render);
    if virt.len() < 3 {
        log(&mut lines, "SKIP il faut au moins 3 sorties pour l'autotest complet.");
        return finish(lines, 0);
    }
    let (o1, o2, o3) = (virt[0].clone(), virt[1].clone(), virt[2].clone());
    log(
        &mut lines,
        format!("Sorties de test : « {} », « {} », « {} »", o1.name, o2.name, o3.name),
    );

    // 1. Multi-sorties + générateur de test + gain perceptif + HPF 1,5 kHz + LPF 100 Hz (24 dB/oct)
    {
        let mut engine = Engine::new();
        let c1 = match engine.start_output(o1.id.clone()) {
            Ok(c) => c,
            Err(e) => {
                log(&mut lines, format!("FAIL démarrage sortie 1 : {e}"));
                return finish(lines, 1);
            }
        };
        let c2 = engine.start_output(o2.id.clone()).expect("sortie 2");
        let c3 = engine.start_output(o3.id.clone()).expect("sortie 3");

        c1.set_eq_enabled(false);
        c1.set_gain(1.0);
        c1.set_test_signal(TestSignal::Sine440);

        c2.set_eq_enabled(false);
        c2.set_gain(0.5); // courbe perceptive (~0.189)
        c2.set_test_signal(TestSignal::Sine440);

        c3.set_eq_enabled(false);
        c3.set_gain(1.0);
        c3.set_lpf_enabled(true);
        c3.set_lpf_hz(100.0);
        c3.set_lpf_slope(FilterSlope::Db24);
        c3.set_test_signal(TestSignal::Sine440);

        thread::sleep(Duration::from_millis(650));
        let p1 = c1.peak();
        let p2 = c2.peak();
        let p3 = c3.peak();
        let expected_ratio = output_slider_to_gain(0.5);
        log(
            &mut lines,
            format!(
                "Multi-sorties : crêtes = {:.3} (100%), {:.3} (50% perceptif ≈ {:.3}), {:.4} (LPF 100 Hz LR4)",
                p1,
                p2,
                p1 * expected_ratio,
                p3
            ),
        );
        if p1 > 0.1 && (p2 / p1 - expected_ratio).abs() < 0.05 {
            log(&mut lines, "PASS gain perceptif par sortie");
        } else {
            log(&mut lines, "FAIL gain perceptif par sortie");
            failures += 1;
        }
        if p3 < p1 * 0.05 {
            log(&mut lines, "PASS passe-bas 100 Hz (caisson 24 dB/oct) atténue le 440 Hz");
        } else {
            log(&mut lines, "FAIL passe-bas 100 Hz");
            failures += 1;
        }

        // 2. Loopback : capte o1 (sinus 440 Hz) et rediffuse sur o3 (sans LPF)
        c3.set_lpf_enabled(false);
        c3.set_test_signal(TestSignal::Off);
        let mut cap_engine = Engine::new();
        let cap_out = cap_engine.start_output(o3.id.clone()).expect("sortie loopback");
        cap_out.set_eq_enabled(false);
        cap_engine.upsert_route(RouteSpec {
            id: "loopback-test".into(),
            target: CaptureTarget::Loopback {
                device_id: o1.id.clone(),
            },
            enabled: true,
            route_to_all: true,
            outputs: Vec::new(),
            exclude_outputs: Vec::new(),
            gain_db: 0.0,
            mute: false,
        });
        let mut lb_peak = 0.0f32;
        for _ in 0..14 {
            thread::sleep(Duration::from_millis(80));
            lb_peak = lb_peak.max(cap_out.peak());
        }
        log(&mut lines, format!("Loopback : crête = {:.3}", lb_peak));
        if lb_peak > 0.03 {
            log(&mut lines, "PASS capture loopback -> sortie");
        } else {
            log(&mut lines, "FAIL capture loopback");
            failures += 1;
        }
        for e in drain_errors(&cap_engine) {
            log(&mut lines, format!("ERREUR loopback : {e}"));
            failures += 1;
        }
        cap_engine.shutdown();
        engine.shutdown();
    }

    // 3. Capture « Tout le PC » et capture individuelle par PID (processus parent joue 440 Hz sur la sortie par défaut)
    if let Some(def) = render.iter().find(|d| d.is_default).cloned() {
        let mut src_engine = Engine::new();
        match src_engine.start_output(def.id.clone()) {
            Ok(src_ctl) => {
                src_ctl.set_eq_enabled(false);
                src_ctl.set_gain(1.0);
                src_ctl.set_test_signal(TestSignal::Sine440);
                thread::sleep(Duration::from_millis(250));

                let exe = std::env::current_exe().unwrap();

                // 3a. Tout le PC
                let sys_report = std::env::temp_dir().join("dfw_selftest_sys.txt");
                let _ = std::fs::remove_file(&sys_report);
                if let Ok(mut child) = std::process::Command::new(&exe)
                    .arg("--self-test-capture")
                    .arg(&o3.id)
                    .arg(&sys_report)
                    .spawn()
                {
                    let _ = child.wait();
                    match read_result_file(&sys_report) {
                        Ok((peak, info, errs)) => {
                            log(&mut lines, format!("Tout le PC : crête = {:.3} | {}", peak, info));
                            if peak > 0.03 && errs.is_empty() {
                                log(&mut lines, "PASS capture « Tout le PC » -> sortie");
                            } else {
                                log(&mut lines, "FAIL capture « Tout le PC »");
                                failures += 1;
                            }
                        }
                        Err(e) => {
                            log(&mut lines, format!("FAIL capture « Tout le PC » : {e}"));
                            failures += 1;
                        }
                    }
                }

                // 3b. Application individuelle (cible PID parent)
                let app_report = std::env::temp_dir().join("dfw_selftest_app.txt");
                let _ = std::fs::remove_file(&app_report);
                let parent_pid = std::process::id();
                if let Ok(mut child) = std::process::Command::new(&exe)
                    .arg("--self-test-capture-app")
                    .arg(parent_pid.to_string())
                    .arg(&o3.id)
                    .arg(&app_report)
                    .spawn()
                {
                    let _ = child.wait();
                    match read_result_file(&app_report) {
                        Ok((peak, info, errs)) => {
                            log(&mut lines, format!("Capture appli (PID {parent_pid}) : crête = {:.3} | {}", peak, info));
                            if peak > 0.03 && errs.is_empty() {
                                log(&mut lines, "PASS capture individuelle par application -> sortie");
                            } else {
                                log(&mut lines, "FAIL capture individuelle par application");
                                failures += 1;
                            }
                        }
                        Err(e) => {
                            log(&mut lines, format!("FAIL capture individuelle : {e}"));
                            failures += 1;
                        }
                    }
                }

                src_engine.shutdown();
            }
            Err(e) => {
                log(&mut lines, format!("FAIL sortie par défaut indisponible : {e}"));
                failures += 1;
            }
        }
    }

    // 4. Mode exclusif (informatif)
    {
        let mut engine = Engine::new();
        let _ = engine.set_stream_mode(StreamMode::Exclusive);
        let mut targets = vec![o1.clone()];
        if o3.id != o1.id {
            targets.push(o3.clone());
        }
        for dev in targets {
            match engine.start_output(dev.id.clone()) {
                Ok(ctl) => {
                    ctl.set_test_signal(TestSignal::Sine440);
                    thread::sleep(Duration::from_millis(400));
                    let peak = ctl.peak();
                    let info = ctl.info();
                    let (mode_label, latency_label) = info
                        .map(|i| (i.mode_label.clone(), i.latency_label()))
                        .unwrap_or_default();
                    log(
                        &mut lines,
                        format!(
                            "INFO mode exclusif « {} » ({}) : crête = {:.3} | {}",
                            dev.name, mode_label, peak, latency_label
                        ),
                    );
                    engine.stop_output(&dev.id);
                }
                Err(e) => log(
                    &mut lines,
                    format!("INFO mode exclusif indisponible « {} » : {e}", dev.name),
                ),
            }
        }
        engine.shutdown();
    }

    let _ = LatencyMode::Balanced;
    finish(lines, failures)
}

pub fn run_capture_helper(out_id: &str, result_path: &std::path::Path) -> i32 {
    let mut out = Vec::new();
    let res = (|| -> Result<(), String> {
        let mut engine = Engine::new();
        let ctl = engine.start_output(out_id.to_string())?;
        ctl.set_eq_enabled(false);
        engine.set_routes(vec![RouteSpec::system_default()]);
        let mut peak = 0.0f32;
        for _ in 0..18 {
            thread::sleep(Duration::from_millis(90));
            peak = peak.max(ctl.peak());
        }
        let st = engine.route_status("system");
        let errs = drain_errors(&engine);
        engine.shutdown();
        out.push(format!("peak={peak:.4}"));
        out.push(format!("info={}", st.detail));
        for e in errs {
            out.push(format!("err={e}"));
        }
        Ok(())
    })();
    if let Err(e) = res {
        out.push(format!("fatal={e}"));
        let _ = std::fs::write(result_path, out.join("\n"));
        return 1;
    }
    let _ = std::fs::write(result_path, out.join("\n"));
    0
}

pub fn run_app_capture_helper(target_pid: u32, out_id: &str, result_path: &std::path::Path) -> i32 {
    let mut out = Vec::new();
    let res = (|| -> Result<(), String> {
        let hub = std::sync::Arc::new(crate::hub::Hub::new());
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let info = std::sync::Arc::new(parking_lot::Mutex::new(None));
        let hub_t = hub.clone();
        let stop_t = stop.clone();
        let info_t = info.clone();
        let cap_thread = thread::spawn(move || {
            let _ = crate::audio::capture::run_app_capture(
                target_pid,
                format!("PID {target_pid}"),
                &hub_t,
                &stop_t,
                &info_t,
            );
        });
        let taps = std::sync::Arc::new(parking_lot::RwLock::new(vec![
            crate::audio::output::SourceTap {
                tap_id: "test-app".into(),
                hub: hub.clone(),
                gain_db: std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits())),
                mute: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        ]));
        let ctl = std::sync::Arc::new(crate::audio::output::OutputControl::new());
        ctl.set_eq_enabled(false);
        let master = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1.0f32.to_bits()));
        let (tx, _rx) = crossbeam_channel::unbounded();
        let ctl_t = ctl.clone();
        let stop_o = stop.clone();
        let out_id_s = out_id.to_string();
        let out_thread = thread::spawn(move || {
            crate::audio::output::output_thread_main(
                out_id_s,
                ctl_t,
                taps,
                StreamMode::Shared,
                LatencyMode::Low,
                stop_o,
                tx,
                master,
                None,
            );
        });

        let mut peak = 0.0f32;
        for _ in 0..18 {
            thread::sleep(Duration::from_millis(90));
            peak = peak.max(ctl.peak());
        }
        stop.store(true, std::sync::atomic::Ordering::Release);
        let _ = cap_thread.join();
        let _ = out_thread.join();
        let info_str = info
            .lock()
            .as_ref()
            .map(|i| format!("{} · {}", i.device_name, i.format_label))
            .unwrap_or_else(|| "aucune info".into());
        out.push(format!("peak={peak:.4}"));
        out.push(format!("info={info_str}"));
        Ok(())
    })();
    if let Err(e) = res {
        out.push(format!("fatal={e}"));
        let _ = std::fs::write(result_path, out.join("\n"));
        return 1;
    }
    let _ = std::fs::write(result_path, out.join("\n"));
    0
}

fn finish(mut lines: Vec<String>, failures: usize) -> i32 {
    let summary = if failures == 0 {
        "RÉSULTAT : tous les tests bloquants sont passés.".to_string()
    } else {
        format!("RÉSULTAT : {failures} échec(s).")
    };
    log(&mut lines, summary);
    if let Ok(mut f) = File::create("selftest-report.txt") {
        let _ = f.write_all(lines.join("\n").as_bytes());
    }
    if failures == 0 {
        0
    } else {
        1
    }
}
