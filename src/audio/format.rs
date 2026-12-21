//! Lecture / écriture des formats WAVEFORMATEX / WAVEFORMATEXTENSIBLE de WASAPI.

use std::ptr;
use windows::core::GUID;
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};

pub const WAVE_FORMAT_PCM: u16 = 1;
pub const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
pub const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

const KSDATAFORMAT_SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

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
    /// Profondeur du conteneur (`wBitsPerSample`, ex. 32 pour du 24-in-32).
    pub bits: u16,
    /// Profondeur réelle des échantillons (`wValidBitsPerSample`, ex. 24 pour du 24-in-32).
    pub valid_bits: u16,
}

impl AudioFormat {
    pub fn label(&self) -> String {
        let depth = if self.format == SampleFormat::F32 {
            "32 bits float".to_string()
        } else {
            format!("{} bits", self.valid_bits)
        };
        format!(
            "{} kHz · {} · {} can.",
            format_khz(self.sample_rate),
            depth,
            self.channels
        )
    }

    /// Libellé lisible de la qualité (ex. `"24 bits · 96 kHz"` ou `"32 bits float · 192 kHz"`).
    pub fn quality_label(&self) -> String {
        let depth = if self.format == SampleFormat::F32 {
            "32 bits float".to_string()
        } else {
            format!("{} bits", self.valid_bits)
        };
        let base = format!("{} · {} kHz", depth, format_khz(self.sample_rate));
        if self.channels != 2 {
            format!("{base} · {} can.", self.channels)
        } else {
            base
        }
    }

    /// Libellé compact (ex. `"24b · 96 kHz"` ou `"32f · 192 kHz"`).
    pub fn compact_quality(&self) -> String {
        let tag = if self.format == SampleFormat::F32 {
            "32f".to_string()
        } else {
            format!("{}b", self.valid_bits)
        };
        format!("{tag} · {} kHz", format_khz(self.sample_rate))
    }

    /// Clé de comparaison pour classer les formats par qualité (fréquence, bits valides, float).
    pub fn quality_rank(&self) -> (u32, u16, u8) {
        (
            self.sample_rate,
            self.valid_bits,
            (self.format == SampleFormat::F32) as u8,
        )
    }
}

pub fn format_khz(rate: u32) -> String {
    if rate % 1000 == 0 {
        format!("{}", rate / 1000)
    } else {
        format!("{:.1}", rate as f32 / 1000.0).replace('.', ",")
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
    let mut valid_bits = bits;
    let mut is_float = tag == WAVE_FORMAT_IEEE_FLOAT;
    let mut is_pcm = tag == WAVE_FORMAT_PCM;

    if tag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        let ext = unsafe { ptr::read_unaligned(ptr as *const WAVEFORMATEXTENSIBLE) };
        let vb = unsafe { ext.Samples.wValidBitsPerSample };
        if vb > 0 && vb <= bits {
            valid_bits = vb;
        }
        let g = ext.SubFormat;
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
        if valid_bits == 24 {
            SampleFormat::I24
        } else {
            SampleFormat::I32
        }
    } else {
        return Err(format!(
            "format audio non pris en charge (tag 0x{tag:04X}, {bits} bits)"
        ));
    };

    let min_align = wf.nChannels as usize * (bits as usize / 8).max(1);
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
        valid_bits,
    })
}

/// Construit un `WAVEFORMATEXTENSIBLE` (utile pour sonder les capacités réelles d'un périphérique).
pub fn extensible_format(
    sample_rate: u32,
    channels: u16,
    valid_bits: u16,
    container_bits: u16,
    is_float: bool,
) -> WAVEFORMATEXTENSIBLE {
    let block_align = channels * (container_bits / 8);
    let mut wf = WAVEFORMATEXTENSIBLE::default();
    wf.Format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_EXTENSIBLE,
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: container_bits,
        cbSize: 22,
    };
    wf.Samples.wValidBitsPerSample = valid_bits;
    wf.dwChannelMask = match channels {
        1 => 0x4,
        2 => 0x3,
        _ => 0,
    };
    wf.SubFormat = if is_float {
        KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    } else {
        KSDATAFORMAT_SUBTYPE_PCM
    };
    wf
}

/// Construit un `WAVEFORMATEX` simple (repli lors des sondes `IsFormatSupported`).
pub fn pcm_simple(sample_rate: u32, channels: u16, bits: u16, is_float: bool) -> WAVEFORMATEX {
    let block_align = channels * (bits / 8);
    WAVEFORMATEX {
        wFormatTag: if is_float {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            WAVE_FORMAT_PCM
        },
        nChannels: channels,
        nSamplesPerSec: sample_rate,
        nAvgBytesPerSec: sample_rate * block_align as u32,
        nBlockAlign: block_align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}

/// Construit un WAVEFORMATEX stéréo 48 kHz, float32 ou PCM 16 bits.
pub fn stereo_48k(format: SampleFormat) -> WAVEFORMATEX {
    match format {
        SampleFormat::F32 => pcm_simple(48_000, 2, 32, true),
        _ => pcm_simple(48_000, 2, 16, false),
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
    let sample_bytes = (fmt.bits as usize / 8).max(fmt.format.bytes());
    let sample_at = |ch: usize| -> f32 {
        let p = row.add(ch * sample_bytes);
        match (fmt.format, fmt.bits) {
            (SampleFormat::F32, _) => ptr::read_unaligned(p as *const f32),
            (SampleFormat::I16, _) => ptr::read_unaligned(p as *const i16) as f32 / 32768.0,
            (SampleFormat::I24, 32) | (SampleFormat::I32, _) => {
                ptr::read_unaligned(p as *const i32) as f32 / 2_147_483_648.0
            }
            (SampleFormat::I24, _) => {
                let b0 = *p as i32;
                let b1 = *p.add(1) as i32;
                let b2 = *p.add(2) as i32;
                let v = b0 | (b1 << 8) | (b2 << 16);
                let v = (v << 8) >> 8;
                v as f32 / 8_388_608.0
            }
        }
    };
    if channels == 1 {
        let m = sample_at(0);
        (m, m)
    } else {
        (sample_at(0), sample_at(1))
    }
}

/// Encodage de sortie négocié avec le pilote WASAPI (du 32f jusqu'au 16 bits).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputEncoding {
    F32,
    I32,
    I24In32,
    I24Packed,
    I16,
}

impl OutputEncoding {
    pub fn label(self) -> &'static str {
        match self {
            OutputEncoding::F32 => "32 bits float",
            OutputEncoding::I32 => "32 bits",
            OutputEncoding::I24In32 | OutputEncoding::I24Packed => "24 bits",
            OutputEncoding::I16 => "16 bits",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            OutputEncoding::F32 => "32f",
            OutputEncoding::I32 => "32b",
            OutputEncoding::I24In32 | OutputEncoding::I24Packed => "24b",
            OutputEncoding::I16 => "16b",
        }
    }

    /// `(valid_bits, container_bits, is_float)`
    pub fn spec(self) -> (u16, u16, bool) {
        match self {
            OutputEncoding::F32 => (32, 32, true),
            OutputEncoding::I32 => (32, 32, false),
            OutputEncoding::I24In32 => (24, 32, false),
            OutputEncoding::I24Packed => (24, 24, false),
            OutputEncoding::I16 => (16, 16, false),
        }
    }

    /// Taille d'une frame stéréo en octets pour cet encodage.
    pub fn frame_bytes(self) -> usize {
        let (_, container_bits, _) = self.spec();
        2 * (container_bits as usize / 8)
    }

    pub fn quality_label(self, sample_rate: u32) -> String {
        format!("{} · {} kHz", self.label(), format_khz(sample_rate))
    }

    pub fn compact_label(self, sample_rate: u32) -> String {
        format!("{} · {} kHz", self.short_label(), format_khz(sample_rate))
    }
}

/// Écrit des frames stéréo dans un buffer WASAPI selon l'encodage exact négocié.
///
/// # Safety
/// `dst` doit pouvoir recevoir `frames.len()` frames au format `enc`.
#[inline]
pub unsafe fn write_stereo_frames_encoded(
    dst: *mut u8,
    frames: &[[f32; 2]],
    enc: OutputEncoding,
) {
    match enc {
        OutputEncoding::F32 => {
            let out = dst as *mut f32;
            for (i, f) in frames.iter().enumerate() {
                *out.add(i * 2) = f[0];
                *out.add(i * 2 + 1) = f[1];
            }
        }
        OutputEncoding::I32 => {
            let out = dst as *mut i32;
            for (i, f) in frames.iter().enumerate() {
                let l = ((f[0] as f64).clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32;
                let r = ((f[1] as f64).clamp(-1.0, 1.0) * 2_147_483_647.0).round() as i32;
                *out.add(i * 2) = l;
                *out.add(i * 2 + 1) = r;
            }
        }
        OutputEncoding::I24In32 => {
            let out = dst as *mut i32;
            for (i, f) in frames.iter().enumerate() {
                let l = (f[0].clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                let r = (f[1].clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                *out.add(i * 2) = l << 8;
                *out.add(i * 2 + 1) = r << 8;
            }
        }
        OutputEncoding::I24Packed => {
            for (i, f) in frames.iter().enumerate() {
                let l = (f[0].clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                let r = (f[1].clamp(-1.0, 1.0) * 8_388_607.0).round() as i32;
                let o = i * 6;
                *dst.add(o) = l as u8;
                *dst.add(o + 1) = (l >> 8) as u8;
                *dst.add(o + 2) = (l >> 16) as u8;
                *dst.add(o + 3) = r as u8;
                *dst.add(o + 4) = (r >> 8) as u8;
                *dst.add(o + 5) = (r >> 16) as u8;
            }
        }
        OutputEncoding::I16 => {
            let out = dst as *mut i16;
            for (i, f) in frames.iter().enumerate() {
                let l = (f[0].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                let r = (f[1].clamp(-1.0, 1.0) * 32_767.0).round() as i16;
                *out.add(i * 2) = l;
                *out.add(i * 2 + 1) = r;
            }
        }
    }
}

/// Écrit des frames stéréo dans un buffer WASAPI (float32 ou PCM 16/24/32 bits).
///
/// # Safety
/// `dst` doit pouvoir recevoir `frames.len()` frames au format `fmt`.
#[inline]
pub unsafe fn write_stereo_frames(dst: *mut u8, frames: &[[f32; 2]], fmt: SampleFormat) {
    let enc = match fmt {
        SampleFormat::F32 => OutputEncoding::F32,
        SampleFormat::I32 => OutputEncoding::I32,
        SampleFormat::I24 => OutputEncoding::I24In32,
        SampleFormat::I16 => OutputEncoding::I16,
    };
    write_stereo_frames_encoded(dst, frames, enc);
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
        assert_eq!(f.valid_bits, 32);
    }

    #[test]
    fn parses_pcm16_stereo() {
        let wf = stereo_48k(SampleFormat::I16);
        let f = parse_wave_format(&wf as *const WAVEFORMATEX).unwrap();
        assert_eq!(f.format, SampleFormat::I16);
        assert_eq!(f.block_align, 4);
        assert_eq!(f.valid_bits, 16);
    }

    #[test]
    fn parses_extensible_24_in_32() {
        let ext = extensible_format(96_000, 2, 24, 32, false);
        let f = parse_wave_format(&ext as *const WAVEFORMATEXTENSIBLE as *const WAVEFORMATEX)
            .unwrap();
        assert_eq!(f.sample_rate, 96_000);
        assert_eq!(f.bits, 32);
        assert_eq!(f.valid_bits, 24);
        assert_eq!(f.quality_label(), "24 bits · 96 kHz");
        assert_eq!(f.compact_quality(), "24b · 96 kHz");
    }

    #[test]
    fn decodes_24_bit_signed() {
        let fmt = AudioFormat {
            sample_rate: 48_000,
            channels: 1,
            block_align: 3,
            format: SampleFormat::I24,
            bits: 24,
            valid_bits: 24,
        };
        let raw: [u8; 3] = [0x00, 0x00, 0x80];
        let (l, r) = unsafe { decode_stereo_frame(raw.as_ptr(), 0, &fmt) };
        assert!((l + 1.0).abs() < 1e-6);
        assert_eq!(l, r);
        let raw2: [u8; 3] = [0x00, 0x00, 0x40];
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
            valid_bits: 32,
        };
        let (l, r) = unsafe { decode_stereo_frame(raw.as_ptr(), 1, &fmt) };
        assert!((l - 0.0).abs() < 1e-6);
        assert!((r - 1.0).abs() < 1e-6);
    }

    #[test]
    fn write_encoded_roundtrips_all_pcm_formats() {
        let frames = [[0.5f32, -0.5], [-0.25, 0.75]];

        // I32
        let mut buf32 = [0u8; 16];
        unsafe { write_stereo_frames_encoded(buf32.as_mut_ptr(), &frames, OutputEncoding::I32) };
        let f32_fmt = AudioFormat {
            sample_rate: 192_000,
            channels: 2,
            block_align: 8,
            format: SampleFormat::I32,
            bits: 32,
            valid_bits: 32,
        };
        let (l, r) = unsafe { decode_stereo_frame(buf32.as_ptr(), 1, &f32_fmt) };
        assert!((l + 0.25).abs() < 1e-6 && (r - 0.75).abs() < 1e-6);

        // I24In32 (MSB-aligned)
        let mut buf24_32 = [0u8; 16];
        unsafe {
            write_stereo_frames_encoded(buf24_32.as_mut_ptr(), &frames, OutputEncoding::I24In32)
        };
        let f24_32 = AudioFormat {
            sample_rate: 192_000,
            channels: 2,
            block_align: 8,
            format: SampleFormat::I24,
            bits: 32,
            valid_bits: 24,
        };
        let (l, r) = unsafe { decode_stereo_frame(buf24_32.as_ptr(), 0, &f24_32) };
        assert!((l - 0.5).abs() < 1e-5 && (r + 0.5).abs() < 1e-5);

        // I24Packed (3 bytes/sample)
        let mut buf24p = [0u8; 12];
        unsafe {
            write_stereo_frames_encoded(buf24p.as_mut_ptr(), &frames, OutputEncoding::I24Packed)
        };
        let f24p = AudioFormat {
            sample_rate: 96_000,
            channels: 2,
            block_align: 6,
            format: SampleFormat::I24,
            bits: 24,
            valid_bits: 24,
        };
        let (l, r) = unsafe { decode_stereo_frame(buf24p.as_ptr(), 1, &f24p) };
        assert!((l + 0.25).abs() < 1e-5 && (r - 0.75).abs() < 1e-5);

        // I16
        let mut buf16 = [0u8; 8];
        unsafe { write_stereo_frames_encoded(buf16.as_mut_ptr(), &frames, OutputEncoding::I16) };
        let f16 = AudioFormat {
            sample_rate: 48_000,
            channels: 2,
            block_align: 4,
            format: SampleFormat::I16,
            bits: 16,
            valid_bits: 16,
        };
        let (l, r) = unsafe { decode_stereo_frame(buf16.as_ptr(), 0, &f16) };
        assert!((l - 0.5).abs() < 1e-3 && (r + 0.5).abs() < 1e-3);

        assert_eq!(OutputEncoding::F32.frame_bytes(), 8);
        assert_eq!(OutputEncoding::I32.frame_bytes(), 8);
        assert_eq!(OutputEncoding::I24In32.frame_bytes(), 8);
        assert_eq!(OutputEncoding::I24Packed.frame_bytes(), 6);
        assert_eq!(OutputEncoding::I16.frame_bytes(), 4);
    }
}
