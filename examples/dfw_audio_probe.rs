//! Sonde ciblée sur les endpoints audio (filtre par nom en argument).
use dfw_audio::audio::devices::{enumerate_devices, endpoint_name, Flow};
use dfw_audio::audio::format::{parse_wave_format, pcm_simple};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    eCommunications, eConsole, eMultimedia, eRender, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Threading::CreateEventW;

fn hex(r: &windows::core::Result<()>) -> String {
    match r {
        Ok(()) => "OK".into(),
        Err(e) => format!("0x{:08X}", e.code().0 as u32),
    }
}

fn main() {
    let _com = dfw_audio::audio::ComGuard::new();
    let filter = std::env::args().nth(1).unwrap_or_default().to_lowercase();
    let en: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.unwrap();
    for (nm, role) in [
        ("console", eConsole),
        ("multimedia", eMultimedia),
        ("comms", eCommunications),
    ] {
        if let Ok(dev) = unsafe { en.GetDefaultAudioEndpoint(eRender, role) } {
            let id = unsafe { dev.GetId() }
                .ok()
                .map(|p| unsafe { p.to_string() }.unwrap_or_default())
                .unwrap_or_default();
            let nm2 = endpoint_name(&en, &id);
            println!("DEFAULT {nm}: {id} {nm2:?}");
        }
    }
    for (flow, label) in [(Flow::Render, "RENDER"), (Flow::Capture, "CAPTURE")] {
        let devs = enumerate_devices(flow).unwrap();
        for d in devs
            .iter()
            .filter(|d| filter.is_empty() || d.name.to_lowercase().contains(&filter))
        {
            println!("=== {label} {} ({})", d.id, d.name);
            let wide: Vec<u16> = d.id.encode_utf16().chain(Some(0)).collect();
            let dev = unsafe { en.GetDevice(PCWSTR(wide.as_ptr())) }.unwrap();
            let client: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None) }.unwrap();
            let mix = unsafe { client.GetMixFormat() }.unwrap();
            let mixf = parse_wave_format(mix).unwrap();
            println!(
                "  mix format: {:?} {} Hz {} ch {} bits",
                mixf.format, mixf.sample_rate, mixf.channels, mixf.bits
            );
            let ev = unsafe { CreateEventW(None, false, false, None) }.unwrap();
            // Partagé, avec le format mixte exact et un format convertible.
            let try_shared = |flags: u32, fmt: &windows::Win32::Media::Audio::WAVEFORMATEX| {
                let c: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None) }.unwrap();
                let r = unsafe { c.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 200_000, 0, fmt, None) };
                if r.is_ok() {
                    let _ = unsafe { c.SetEventHandle(ev) };
                }
                hex(&r)
            };
            let wf_mix = unsafe { &*mix };
            let wf_24 = pcm_simple(48_000, 2, 24, false);
            println!("  shared exact mix flags=0: {}", try_shared(0, wf_mix));
            println!(
                "  shared exact mix event: {}",
                try_shared(AUDCLNT_STREAMFLAGS_EVENTCALLBACK, wf_mix)
            );
            if flow == Flow::Render {
                println!(
                    "  shared exact mix loopback: {}",
                    try_shared(AUDCLNT_STREAMFLAGS_LOOPBACK, wf_mix)
                );
            }
            println!("  shared 24/48: {}", try_shared(0, &wf_24));
            unsafe { CoTaskMemFree(Some(mix as _)) };
            for (rate, bits, f) in [
                (48_000u32, 16u16, false),
                (48_000, 24, false),
                (48_000, 32, true),
                (44_100, 16, false),
                (96_000, 24, false),
            ] {
                let wf = pcm_simple(rate, 2, bits, f);
                let c2: IAudioClient = unsafe { dev.Activate(CLSCTX_ALL, None) }.unwrap();
                let sup = unsafe { c2.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wf, None) };
                let r = unsafe {
                    c2.Initialize(
                        AUDCLNT_SHAREMODE_EXCLUSIVE,
                        AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                        100_000,
                        0,
                        &wf,
                        None,
                    )
                };
                println!(
                    "  exclusive {rate} Hz {bits}{} : init={} support={}",
                    if f { "f" } else { "" },
                    hex(&r),
                    if sup.is_ok() { "yes" } else { "no" }
                );
            }
        }
    }
}
