//! Autotest audio sans interface : vérifie sur les vrais endpoints WASAPI
//! (de préférence des câbles virtuels) le multi-sorties, les réglages par
//! sortie, le loopback et le décodage de fichier.

use crate::audio::capture::CaptureTarget;
use crate::audio::devices::{enumerate_devices, DeviceInfo, Flow};
use crate::audio::output::{LatencyMode, StreamMode};
use crate::engine::{Engine, EngineEvent};
use crate::hub::{Hub, SourceMode, SAMPLE_RATE};
use std::f32::consts::PI;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;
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

/// Alimente le hub avec une sinusoïde stéréo au rythme réel.
fn feed_sine(hub: &Arc<Hub>, freq: f32, amplitude: f32, duration_ms: u64, target_lag: usize) {
    let total_frames = (SAMPLE_RATE as u64 * duration_ms / 1000) as usize;
    let chunk = 480usize;
    let mut phase = 0.0f32;
    let mut sent = 0usize;
    let mut buf = vec![[0.0f32; 2]; chunk];
    while sent < total_frames {
        let n = (total_frames - sent).min(chunk);
        for slot in buf.iter_mut().take(n) {
            let v = (phase * 2.0 * PI).sin() * amplitude;
            *slot = [v, v];
            phase += freq / SAMPLE_RATE as f32;
            if phase >= 1.0 {
                phase -= 1.0;
            }
        }
        // Sans sortie active, `lead_frames` vaut exactement `target_lag` : on
        // n'attend que si une sortie est réellement en retard.
        while hub.lead_frames(target_lag) > target_lag as u64 {
            thread::sleep(Duration::from_millis(1));
        }
        hub.write_frames(&buf[..n]);
        sent += n;
    }
}

fn drain_errors(engine: &Engine) -> Vec<String> {
    let mut errs = Vec::new();
    while let Ok(ev) = engine.events.try_recv() {
        match ev {
            EngineEvent::OutputStopped { id, error } => {
                if let Some(e) = error {
                    errs.push(format!("sortie {id} : {e}"));
                }
            }
            EngineEvent::FileError(e) => errs.push(format!("fichier : {e}")),
            EngineEvent::CaptureStopped { error: Some(e) } => {
                errs.push(format!("capture : {e}"))
            }
            _ => {}
        }
    }
    errs
}

fn write_test_wav(path: &PathBuf) -> Result<(), String> {
    let rate = 44_100u32;
    let secs = 2.0f32;
    let frames = (rate as f32 * secs) as usize;
    let mut samples = Vec::with_capacity(frames);
    for i in 0..frames {
        let v = (2.0 * PI * 440.0 * i as f32 / rate as f32).sin() * 0.45;
        samples.push((v * 32767.0) as i16);
    }
    let data_len = (samples.len() * 2) as u32;
    let mut f = File::create(path).map_err(|e| e.to_string())?;
    let mut w = |b: &[u8]| f.write_all(b).map_err(|e| e.to_string());
    w(b"RIFF")?;
    w(&(36 + data_len).to_le_bytes())?;
    w(b"WAVEfmt ")?;
    w(&16u32.to_le_bytes())?;
    w(&1u16.to_le_bytes())?; // PCM
    w(&1u16.to_le_bytes())?; // mono
    w(&rate.to_le_bytes())?;
    w(&(rate * 2).to_le_bytes())?;
    w(&2u16.to_le_bytes())?;
    w(&16u16.to_le_bytes())?;
    w(b"data")?;
    w(&data_len.to_le_bytes())?;
    for s in samples {
        w(&s.to_le_bytes())?;
    }
    Ok(())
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
    log(
        &mut lines,
        format!("Sorties actives détectées : {}", render.len()),
    );
    for d in &render {
        log(
            &mut lines,
            format!(
                "  {} {} [{}]{}",
                if d.is_default { "*" } else { "-" },
                d.name,
                d.format_label(),
                if d.is_virtual { " (virtuel)" } else { "" }
            ),
        );
    }

    let virt = pick_virtual_outputs(&render);
    if virt.len() < 3 {
        log(
            &mut lines,
            "SKIP il faut au moins 3 sorties (dont virtuelles de préférence) pour l'autotest complet.",
        );
        return finish(lines, 0);
    }
    let (o1, o2, o3) = (virt[0].clone(), virt[1].clone(), virt[2].clone());
    log(
        &mut lines,
        format!("Sorties de test : « {} », « {} », « {} »", o1.name, o2.name, o3.name),
    );

    // ---------------------------------------------------------------- 1. Multi-sorties + gain + HPF
    {
        let mut engine = Engine::new();
        let target = engine.latency.target_frames();
        let c1 = match engine.start_output(o1.id.clone()) {
            Ok(c) => c,
            Err(e) => {
                log(&mut lines, format!("FAIL démarrage sortie 1 : {e}"));
                failures += 1;
                return finish(lines, failures);
            }
        };
        let c2 = engine.start_output(o2.id.clone()).expect("sortie 2");
        let c3 = engine.start_output(o3.id.clone()).expect("sortie 3");
        c1.set_gain(1.0);
        c2.set_gain(0.5);
        c3.set_gain(1.0);
        c3.set_hpf_enabled(true);
        c3.set_hpf_hz(1500.0);
        c3.set_eq_enabled(false);
        // Laisse les flux démarrer.
        thread::sleep(Duration::from_millis(250));
        engine.hub.reset(SourceMode::File, 0);
        let hub = engine.hub.clone();
        let feeder = thread::spawn(move || feed_sine(&hub, 440.0, 0.4, 1500, target));
        thread::sleep(Duration::from_millis(950));
        let p1 = c1.peak();
        let p2 = c2.peak();
        let p3 = c3.peak();
        feeder.join().ok();
        let infos: Vec<_> = [&c1, &c2, &c3].iter().map(|c| c.info()).collect();
        log(
            &mut lines,
            format!(
                "Multi-sorties : crêtes = {:.3} (gain 1.0), {:.3} (gain 0.5), {:.3} (HPF 1,5 kHz) | {}",
                p1,
                p2,
                p3,
                infos
                    .iter()
                    .flatten()
                    .next()
                    .map(|i| format!("{} · {} · {}", i.mode_label, i.format_label, i.latency_label()))
                    .unwrap_or_else(|| "pas d'info".into())
            ),
        );
        let gain_ok = p1 > 0.15 && p2 > 0.07 && (p2 / p1 - 0.5).abs() < 0.08;
        let hpf_ok = p3 > 0.005 && p3 < p1 * 0.35;
        let info_ok = infos.iter().all(|i| i.is_some());
        if gain_ok {
            log(&mut lines, "PASS volumes indépendants (rapport ~0,5)");
        } else {
            log(&mut lines, "FAIL volumes indépendants");
            failures += 1;
        }
        if hpf_ok {
            log(&mut lines, "PASS passe-haut appliqué uniquement à la sortie 3");
        } else {
            log(&mut lines, "FAIL passe-haut par sortie");
            failures += 1;
        }
        if info_ok {
            log(&mut lines, "PASS information de latence/format par sortie");
        } else {
            log(&mut lines, "FAIL information de sortie absente");
            failures += 1;
        }
        for e in drain_errors(&engine) {
            log(&mut lines, format!("ERREUR moteur : {e}"));
            failures += 1;
        }

        // ------------------------------------------------------------ 2. Loopback (second moteur)
        let mut cap_engine = Engine::new();
        let cap_out = cap_engine.start_output(o3.id.clone()).expect("sortie capture");
        if let Err(e) = cap_engine.start_capture(crate::audio::capture::CaptureTarget::Loopback {
            device_id: o1.id.clone(),
        }) {
            log(&mut lines, format!("FAIL démarrage loopback : {e}"));
            failures += 1;
        } else {
            thread::sleep(Duration::from_millis(300));
            let hub_a = engine.hub.clone();
            let feeder = thread::spawn(move || feed_sine(&hub_a, 440.0, 0.4, 1800, target));
            thread::sleep(Duration::from_millis(1400));
            let cap_peak = cap_out.peak();
            let snap = cap_engine.hub.snapshot();
            feeder.join().ok();
            log(
                &mut lines,
                format!(
                    "Loopback : crête ressortie = {:.3}, frames captées = {}, mode = {:?}",
                    cap_peak, snap.write_frame, snap.mode
                ),
            );
            if cap_peak > 0.03 && snap.write_frame > 20_000 {
                log(&mut lines, "PASS capture loopback -> hub -> sortie");
            } else {
                log(&mut lines, "FAIL capture loopback (aucun signal détecté)");
                failures += 1;
            }
            for e in drain_errors(&cap_engine) {
                log(&mut lines, format!("ERREUR capture : {e}"));
                failures += 1;
            }
        }
        cap_engine.shutdown();
        engine.shutdown();
    }

    // ---------------------------------------------------------------- 2b. Capture « Tout le PC »
    // Un processus joue la sinusoïde sur la sortie par défaut de Windows
    // (comme le ferait Spotify ou un navigateur) ; un processus auxiliaire
    // capture « Tout le PC » et rediffuse sur o3. La capture par processus
    // excluant le processus de capture ET ses descendants, le son de test doit
    // être joué par le processus parent (l'autotest), pas par le même processus.
    {
        let default_out = render.iter().find(|d| d.is_default).cloned();
        let Some(def) = default_out else {
            log(&mut lines, "FAIL capture « Tout le PC » : aucune sortie par défaut");
            failures += 1;
            return finish(lines, failures);
        };
        let result = (|| -> Result<(f32, String, bool, Vec<String>, u64), String> {
            let mut src_engine = Engine::new();
            let out = src_engine.start_output(def.id.clone())?;
            out.set_gain(1.0);
            let target = src_engine.latency.target_frames();
            let hub = src_engine.hub.clone();
            // Comme le fait l'interface avant de lire un fichier : sans cela le
            // hub reste en mode repos et `feed_sine` attendrait indéfiniment.
            hub.reset(SourceMode::File, 0);
            let result_path = std::env::temp_dir().join("dfw_audio_selftest_capture.txt");
            let _ = std::fs::remove_file(&result_path);
            // Le son de test dure plus longtemps que la fenêtre de mesure du
            // processus auxiliaire, pour couvrir son temps de démarrage.
            let feeder = thread::spawn(move || feed_sine(&hub, 440.0, 0.4, 3600, target));
            thread::sleep(Duration::from_millis(200));
            let exe = std::env::current_exe()
                .map_err(|e| format!("exécutable courant introuvable : {e}"))?;
            let mut child = std::process::Command::new(exe)
                .arg("--self-test-capture")
                .arg(&o3.id)
                .arg(&result_path)
                .spawn()
                .map_err(|e| format!("lancement du processus de capture : {e}"))?;
            let status = child
                .wait()
                .map_err(|e| format!("attente du processus de capture : {e}"))?;
            feeder.join().ok();
            src_engine.shutdown();
            let text = std::fs::read_to_string(&result_path).unwrap_or_default();
            let _ = std::fs::remove_file(&result_path);
            if !status.success() {
                return Err(format!(
                    "processus de capture terminé avec {:?} : {}",
                    status.code(),
                    text.replace('\n', " ; ")
                ));
            }
            let mut peak = 0.0f32;
            let mut frames = 0u64;
            let mut info = String::from("aucune info de capture");
            let mut system = false;
            let mut errs = Vec::new();
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("peak=") {
                    peak = v.parse().unwrap_or(0.0);
                } else if let Some(v) = line.strip_prefix("frames=") {
                    frames = v.parse().unwrap_or(0);
                } else if let Some(v) = line.strip_prefix("err=") {
                    errs.push(v.to_string());
                } else if let Some(v) = line.strip_prefix("info=") {
                    info = v.to_string();
                } else if let Some(v) = line.strip_prefix("hassystem=") {
                    system = v == "true";
                } else if let Some(v) = line.strip_prefix("fatal=") {
                    return Err(v.to_string());
                }
            }
            Ok((peak, info, system, errs, frames))
        })();
        match result {
            Ok((peak, info, system, errs, frames)) => {
                log(
                    &mut lines,
                    format!(
                        "Tout le PC : sortie par défaut « {} » -> crête ressortie = {:.3} ({} frames captées) | {}",
                        def.name, peak, frames, info
                    ),
                );
                for e in &errs {
                    log(&mut lines, format!("ERREUR capture Tout le PC : {e}"));
                }
                if peak > 0.03 && system && errs.is_empty() {
                    log(&mut lines, "PASS capture « Tout le PC » -> hub -> sortie");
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

    // ---------------------------------------------------------------- 3. Décodeur de fichier
    {
        let path = std::env::temp_dir().join("dfw_audio_selftest.wav");
        let result = (|| -> Result<(f32, u64, bool), String> {
            write_test_wav(&path)?;
            let mut engine = Engine::new();
            let ctl = engine.start_output(o2.id.clone())?;
            ctl.set_gain(1.0);
            engine.play_file(&path)?;
            thread::sleep(Duration::from_millis(1300));
            let peak = ctl.peak();
            let snap = engine.hub.snapshot();
            let errs = drain_errors(&engine);
            engine.shutdown();
            if let Some(e) = errs.first() {
                return Err(e.clone());
            }
            Ok((peak, snap.playback_frame, snap.total_frames > 0))
        })();
        match result {
            Ok((peak, pos, has_total)) => {
                log(
                    &mut lines,
                    format!(
                        "Fichier WAV 44,1 kHz mono : crête = {:.3}, position = {:.2} s, durée connue = {}",
                        peak,
                        pos as f64 / SAMPLE_RATE as f64,
                        has_total
                    ),
                );
                if peak > 0.15 && pos > 30_000 && has_total {
                    log(&mut lines, "PASS décodage + rééchantillonnage 44,1 -> 48 kHz");
                } else {
                    log(&mut lines, "FAIL décodage de fichier");
                    failures += 1;
                }
            }
            Err(e) => {
                log(&mut lines, format!("FAIL décodage de fichier : {e}"));
                failures += 1;
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    // ---------------------------------------------------------------- 4. Mode exclusif (informatif)
    {
        let mut engine = Engine::new();
        match engine.set_stream_mode(StreamMode::Exclusive) {
            Ok(()) => {
                match engine.start_output(o1.id.clone()) {
                    Ok(ctl) => {
                        let target = engine.latency.target_frames();
                        thread::sleep(Duration::from_millis(250));
                        engine.hub.reset(SourceMode::File, 0);
                        let hub = engine.hub.clone();
                        let feeder = thread::spawn(move || feed_sine(&hub, 440.0, 0.35, 900, target));
                        thread::sleep(Duration::from_millis(650));
                        let peak = ctl.peak();
                        feeder.join().ok();
                        let info = ctl.info();
                        let errs = drain_errors(&engine);
                        if let Some(e) = errs.first() {
                            log(&mut lines, format!("INFO mode exclusif non disponible ici : {e}"));
                        } else {
                            log(
                                &mut lines,
                                format!(
                                    "INFO mode exclusif : crête = {:.3}, {}",
                                    peak,
                                    info.map(|i| format!("{} · {}", i.mode_label, i.latency_label()))
                                        .unwrap_or_default()
                                ),
                            );
                        }
                    }
                    Err(e) => log(&mut lines, format!("INFO mode exclusif indisponible : {e}")),
                }
            }
            Err(e) => log(&mut lines, format!("INFO mode exclusif indisponible : {e}")),
        }
        engine.shutdown();
    }

    let _ = LatencyMode::Balanced; // les modes sont couverts par les tests unitaires
    finish(lines, failures)
}

/// Processus auxiliaire de l'autotest « Tout le PC » : capture le son des
/// autres applications (dont le processus parent qui joue la sinusoïde),
/// rediffuse le résultat sur la sortie `out_id` et écrit la crête mesurée dans
/// `result_path`. Retourne 0 si la mesure a pu être écrite.
pub fn run_capture_helper(out_id: &str, result_path: &std::path::Path) -> i32 {
    let mut out: Vec<String> = Vec::new();
    let outcome = (|| -> Result<(), String> {
        let mut engine = Engine::new();
        let ctl = engine.start_output(out_id.to_string())?;
        ctl.set_gain(1.0);
        engine.start_capture(CaptureTarget::System)?;
        // Laisse la capture et la sortie démarrer, puis relève la crête la
        // plus haute observée : le VU-mètre redescend après chaque crête, une
        // lecture unique en fin de fenêtre ne verrait que la décroissance.
        let mut peak = 0.0f32;
        for _ in 0..22 {
            thread::sleep(Duration::from_millis(90));
            peak = peak.max(ctl.peak());
        }
        let frames = engine.hub.snapshot().write_frame;
        let info = engine.capture_info();
        let errs = drain_errors(&engine);
        engine.shutdown();
        out.push(format!("peak={peak:.4}"));
        out.push(format!("frames={frames}"));
        out.push(format!("errs={}", errs.len()));
        for e in errs {
            out.push(format!("err={e}"));
        }
        out.push(format!(
            "hassystem={}",
            info.as_ref().map(|i| i.is_system).unwrap_or(false)
        ));
        out.push(format!(
            "info={}",
            match &info {
                Some(i) => format!(
                    "{} · {} · tampon {} ms · {}",
                    i.device_name,
                    i.format_label,
                    i.buffer_ms,
                    if i.is_system { "mode système" } else { "mode inattendu" }
                ),
                None => "aucune info de capture".into(),
            }
        ));
        Ok(())
    })();
    let code = match outcome {
        Ok(()) => 0,
        Err(e) => {
            out.push(format!("fatal={e}"));
            1
        }
    };
    let _ = std::fs::write(result_path, out.join("\n"));
    code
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


