//! Lecture / écriture des formats WAVEFORMATEX de WASAPI.

use std::ptr;
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};

pub const WAVE_FORMAT_PCM: u16 = 1;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleFormat {
    F32,
    I16,
    I24,
    I32,
}

impl SampleFormat {
    pub fn bytes(self) -> usize {
        match self {
            SampleFormat::F32 => 4,
            SampleFormat::I16 => 2,
            SampleFormat::I24 => 3,
            SampleFormat::I32 => 4,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            SampleFormat::F32 => "32 bits float",
            SampleFormat::I16 => "16 bits",
            SampleFormat::I24 => "24 bits",
            SampleFormat::I32 => "32 bits",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AudioFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub block_align: u16,
    pub format: SampleFormat,
    pub bits: u16,
}

impl AudioFormat {
    pub fn label(&self) -> String {
        format!(
            "{} kHz · {} · {} can.",
            format_khz(self.sample_rate),
            self.format.label(),
            self.channels
        )
    }
}

pub fn format_khz(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{}", rate / 1000)
    } else {
        format!("{:.1}", rate as f32 / 1000.0)
    }
}

/// Lit un WAVEFORMATEX (éventuellement extensible) sans le libérer.
pub fn parse_wave_format(ptr: *const WAVEFORMATEX) -> Result<AudioFormat, String> {
    if ptr.is_null() {
        return Err("format audio nul".into());
    }
    let wf = unsafe { ptr::read_unaligned(ptr) };
    if wf.nChannels == 0 || wf.nSamplesPerSec == 0 {
        return Err("format audio invalide (canaux ou fréquence nuls)".into());
    }
    let tag = wf.wFormatTag;
    let bits = wf.wBitsPerSample;
    let mut is_float = tag == WAVE_FORMAT_IEEE_FLOAT;
    let mut is_pcm = tag == WAVE_FORMAT_PCM;

    if tag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext = unsafe { ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
        let g = ext.SubFormat;
        // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT / _PCM : Data1 = 3 / 1.
        if g.data1 == 3 && g.data2 == 0 && g.data3 == 0x0010 {
            is_float = true;
            is_pcm = false;
        } else if g.data1 == 1 && g.data2 == 0 && g.data3 == 0x0010 {
            is_pcm = true;
            is_float = false;
        } else {
            return Err("sous-format audio extensible non pris en charge".into());
        }
    }

    let format = if is_float && bits == 32 {
        SampleFormat::F32
    } else if is_pcm && bits == 16 {
        SampleFormat::I16
    } else if is_pcm && bits == 24 {
        SampleFormat::I24
    } else if is_pcm && bits == 32 {
        SampleFormat::I32
    } else {
        return Err(format!(
            "format audio non pris en charge (tag 0x{tag:04X}, {bits} bits)"
        ));
    };

    let min_align = wf.nChannels as usize * format.bytes();
    let block_align = if wf.nBlockAlign as usize >= min_align {
        wf.nBlockAlign
    } else {
        min_align as u16
    };

    Ok(AudioFormat {
        sample_rate: wf.nSamplesPerSec,
        channels: wf.nChannels,
        block_align,
        format,
        bits,
    })
}

/// Construit un WAVEFORMATEX stéréo 48 kHz, float32 ou PCM 16 bits.
/// Utilisé pour le mode partagé (avec conversion automatique Windows) et
/// pour négocier le mode exclusif.
pub fn stereo_48k(format: SampleFormat) -> WAVEFORMATEX {
    let (tag, bits) = match format {
        SampleFormat::F32 => (WAVE_FORMAT_IEEE_FLOAT, 32u16),
        _ => (WAVE_FORMAT_PCM, 16u16),
    };
    let block_align = 2 * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: tag,
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Décode une frame interleaved (L = canal 0, R = canal 1 ou mono dupliqué).
///
/// # Safety
/// `base` doit pointer vers au moins `frame * block_align + block_align` octets.
#[inline]
pub unsafe fn decode_stereo_frame(
    base: *const u8,
    frame: usize,
    fmt: &AudioFormat,
) -> (f32, f32) {
    let channels = fmt.channels as usize;
    let stride = fmt.block_align as usize;
    let row = base.add(frame * stride);
    let sample_at = |ch: usize| -> f32 {
        let p = row.add(ch * fmt.format.bytes());
        match fmt.format {
            SampleFormat::F32 => ptr::read_unaligned(p as *const f32),
            SampleFormat::I16 => ptr::read_unaligned(p as *const i16) as f32 / 32768.0,
            SampleFormat::I24 => {
                let b0 = *p as i32;
                let b1 = *p.add(1) as i32;
                let b2 = *p.add(2) as i32;
                let v = b0 | (b1 << 8) | (b2 << 16);
                let v = (v << 8) >> 8; // extension de signe 24 -> 32 bits
                v as f32 / 8_388_608.0
            }
            SampleFormat::I32 => ptr::read_unaligned(p as *const i32) as f32 / 2_147_483_648.0,
        }
    };
    if channels == 1 {
        let m = sample_at(0);
        (m, m)
    } else {
        (sample_at(0), sample_at(1))
    }
}

/// Écrit des frames stéréo dans un buffer WASAPI (float32 ou PCM 16 bits).
///
/// # Safety
/// `dst` doit pouvoir recevoir `frames.len()` frames au format `fmt`.
#[inline]
pub unsafe fn write_stereo_frames(dst: *mut u8, frames: &[[f32; 2]], fmt: SampleFormat) {
    match fmt {
        SampleFormat::F32 => {
            let out = dst as *mut f32;
            for (i, f) in frames.iter().enumerate() {
                *out.add(i * 2) = f[0];
                *out.add(i * 2 + 1) = f[1];
            }
        }
        _ => {
            let out = dst as *mut i16;
            for (i, f) in frames.iter().enumerate() {
                let l = (f[0].clamp(-1.0, 1.0) * 32767.0).round() as i16;
                let r = (f[1].clamp(-1.0, 1.0) * 32767.0).round() as i16;
                *out.add(i * 2) = l;
                *out.add(i * 2 + 1) = r;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_float_stereo() {
        let wf = stereo_48k(SampleFormat::F32);
        let f = parse_wave_format(&wf as *const WAVEFORMATEX).unwrap();
        assert_eq!(f.format, SampleFormat::F32);
        assert_eq!(f.sample_rate, 48_000);
        assert_eq!(f.channels, 2);
        assert_eq!(f.block_align, 8);
    }

    #[test]
    fn parses_pcm16_stereo() {
        let wf = stereo_48k(SampleFormat::I16);
        let f = parse_wave_format(&wf as *const WAVEFORMATEX).unwrap();
        assert_eq!(f.format, SampleFormat::I16);
        assert_eq!(f.block_align, 4);
    }

    #[test]
    fn decodes_24_bit_signed() {
        let fmt = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 3,
            format: SampleFormat::I24,
            bits: 24,
        };
        let raw: [u8; 3] = [0x00, 0x00, 0x80]; // -8388608
        let (l, r) = unsafe { decode_stereo_frame(raw.as_ptr(), 0, &fmt) };
        assert!((l + 1.0).abs() < 1e-6);
        assert_eq!(l, r);
        let raw2: [u8; 3] = [0x00, 0x00, 0x40]; // +4194304 = 0.5
        let (l2, _) = unsafe { decode_stereo_frame(raw2.as_ptr(), 0, &fmt) };
        assert!((l2 - 0.5).abs() < 1e-6);
    }

    #[test]
    fn write_f32_roundtrip() {
        let frames = [[0.25f32, -0.5], [0.0, 1.0]];
        let mut raw = [0u8; 16];
        unsafe { write_stereo_frames(raw.as_mut_ptr(), &frames, SampleFormat::F32) };
        let fmt = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            block_align: 8,
            format: SampleFormat::F32,
            bits: 32,
        };
        let (l, r) = unsafe { decode_stereo_frame(raw.as_ptr(), 1, &fmt) };
        assert!((l - 0.0).abs() < 1e-6);
        assert!((r - 1.0).abs() < 1e-6);
    }
}
