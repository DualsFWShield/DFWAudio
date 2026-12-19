//! Décodeur de fichiers audio (MP3, WAV, FLAC, OGG/Vorbis, AAC/M4A) vers le
//! format interne 48 kHz stéréo f32, avec lecture en flux et déplacement.

use crate::engine::EngineEvent;
use crate::hub::{Hub, SourceMode, SAMPLE_RATE};
use crate::resample::StereoResampler;
use std::fs::File;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;
use symphonia::core::units::Time;

pub const SEEK_NONE: u64 = u64::MAX;

pub fn file_extension(path: &Path) -> String {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_uppercase())
        .unwrap_or_else(|| "AUDIO".into())
}

/// Thread de décodage. `hub.reset(SourceMode::File, 0)` doit avoir été appelé
/// avant de lancer ce thread (la génération courante sert de point de départ).
pub fn run_file_decoder(
    path: PathBuf,
    loop_enabled: Arc<AtomicBool>,
    hub: Arc<Hub>,
    target_lag: usize,
    seek_request: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    events: crossbeam_channel::Sender<EngineEvent>,
) {
    match decode_loop(&path, &loop_enabled, &hub, target_lag, &seek_request, &stop) {
        Ok(ended_naturally) => {
            if ended_naturally && !stop.load(Ordering::Acquire) {
                let _ = events.send(EngineEvent::FileEnded);
            }
        }
        Err(e) => {
            if !stop.load(Ordering::Acquire) {
                hub.set_eof(true);
                let _ = events.send(EngineEvent::FileError(e));
            }
        }
    }
}

/// Retourne `Ok(true)` si le fichier s'est terminé naturellement, `Ok(false)` si arrêt demandé.
fn decode_loop(
    path: &Path,
    loop_enabled: &Arc<AtomicBool>,
    hub: &Arc<Hub>,
    target_lag: usize,
    seek_request: &Arc<AtomicU64>,
    stop: &Arc<AtomicBool>,
) -> Result<bool, String> {
    let file = File::open(path).map_err(|e| format!("ouverture de « {} » impossible : {e}", path.display()))?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let format_opts = FormatOptions {
        enable_gapless: true,
        ..Default::default()
    };
    let meta_opts = MetadataOptions::default();
    let probed = symphonia::default::get_probe()
        .format(&hint, mss, &format_opts, &meta_opts)
        .map_err(|e| format!("format audio non reconnu pour « {} » : {e}", path.display()))?;
    let mut format = probed.format;

    let track = format
        .default_track()
        .ok_or_else(|| "aucune piste audio dans ce fichier".to_string())?
        .clone();
    let track_id = track.id;
    let params = track.codec_params.clone();
    let in_rate = params.sample_rate.unwrap_or(SAMPLE_RATE).max(1);
    let time_base = params.time_base;

    let mut decoder = symphonia::default::get_codecs()
        .make(&params, &DecoderOptions::default())
        .map_err(|e| format!("décodeur audio indisponible : {e}"))?;

    let total_estimate: Option<u64> = params.n_frames.map(|n| {
        ((n as u128 * SAMPLE_RATE as u128) / in_rate as u128) as u64
    });
    if let Some(total) = total_estimate {
        hub.set_total_frames(total);
    }

    let mut resampler = StereoResampler::new(in_rate, SAMPLE_RATE);
    let mut stereo: Vec<[f32; 2]> = Vec::with_capacity(4096);
    let mut resampled: Vec<[f32; 2]> = Vec::with_capacity(8192);

    let target = target_lag.max(256) as u64;

    'outer: loop {
        if stop.load(Ordering::Acquire) {
            return Ok(false);
        }

        // Déplacement demandé par l'interface (position en frames 48 kHz).
        let req = seek_request.swap(SEEK_NONE, Ordering::AcqRel);
        if req != SEEK_NONE {
            let secs = req as f64 / SAMPLE_RATE as f64;
            let seek_to = SeekTo::Time {
                time: Time {
                    seconds: secs as u64,
                    frac: secs.fract(),
                },
                track_id: None,
            };
            match format.seek(SeekMode::Accurate, seek_to) {
                Ok(seeked) => {
                    decoder.reset();
                    resampler.reset();
                    let base = time_base
                        .map(|tb| tb.calc_time(seeked.actual_ts))
                        .map(|t| ((t.seconds as f64 + t.frac) * SAMPLE_RATE as f64).round() as u64)
                        .unwrap_or(req);
                    let was_paused = hub.paused();
                    hub.reset(SourceMode::File, base);
                    hub.set_paused(was_paused);
                    if let Some(total) = total_estimate {
                        hub.set_total_frames(total);
                    }
                }
                Err(e) => {
                    return Err(format!("déplacement impossible dans le fichier : {e}"));
                }
            }
        }

        if hub.paused() {
            thread::sleep(Duration::from_millis(2));
            continue;
        }

        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == ErrorKind::UnexpectedEof => {
                // Fin naturelle du flux.
                if hub.paused() || seek_request.load(Ordering::Acquire) != SEEK_NONE {
                    continue;
                }
                if loop_enabled.load(Ordering::Acquire) {
                    let rewind = SeekTo::Time {
                        time: Time {
                            seconds: 0,
                            frac: 0.0,
                        },
                        track_id: None,
                    };
                    if let Err(e) = format.seek(SeekMode::Accurate, rewind) {
                        return Err(format!("retour au début impossible : {e}"));
                    }
                    decoder.reset();
                    resampler.reset();
                    hub.reset(SourceMode::File, 0);
                    if let Some(total) = total_estimate {
                        hub.set_total_frames(total);
                    }
                    continue;
                }
                break 'outer;
            }
            Err(SymError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(format!("lecture du fichier impossible : {e}")),
        };

        if packet.track_id() != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue, // paquet corrompu : on saute
            Err(SymError::IoError(_)) => continue,
            Err(SymError::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => return Err(format!("décodage audio impossible : {e}")),
        };

        let spec = *decoded.spec();
        let channels = spec.channels.count().max(1);
        let capacity = decoded.capacity() as u64;
        let mut sample_buf = SampleBuffer::<f32>::new(capacity, spec);
        sample_buf.copy_interleaved_ref(decoded);
        let samples = sample_buf.samples();

        stereo.clear();
        stereo.reserve(samples.len() / channels);
        for frame in samples.chunks_exact(channels) {
            let l = frame[0];
            let r = if channels >= 2 { frame[1] } else { l };
            stereo.push([l, r]);
        }
        resampled.clear();
        resampler.process(&stereo, &mut resampled);

        // Écrit par petits blocs en respectant l'avance cible pour garder
        // une latence faible et une mémoire stable, même sur un long fichier.
        let mut offset = 0usize;
        while offset < resampled.len() {
            if stop.load(Ordering::Acquire) {
                return Ok(false);
            }
            if seek_request.load(Ordering::Acquire) != SEEK_NONE {
                continue 'outer; // on jette le reste du bloc, le seek va réinitialiser le hub
            }
            if hub.paused() {
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            if hub.lead_frames(target_lag) >= target {
                thread::sleep(Duration::from_millis(1));
                continue;
            }
            let n = (resampled.len() - offset).min(1024);
            hub.write_frames(&resampled[offset..offset + n]);
            offset += n;
        }
    }

    if total_estimate.is_none() {
        let snap = hub.snapshot();
        hub.set_total_frames(snap.playhead_frame);
    }
    hub.set_eof(true);
    Ok(true)
}
