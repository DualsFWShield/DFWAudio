//! Sonde de diagnostic : teste le mode exclusif WASAPI sur chaque sortie.
use dfw_audio::audio::format::{stereo_48k, SampleFormat};
use dfw_audio::audio::{devices::{enumerate_devices, Flow}, ComGuard};
use windows::core::PCWSTR;
use windows::Win32::Media::Audio::{
    IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_ALL};
use windows::Win32::System::Threading::CreateEventW;

fn main() {
    let _com = ComGuard::new();
    let devs = enumerate_devices(Flow::Render).unwrap();
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.unwrap();
    for d in devs {
        let wide: Vec<u16> = d.id.encode_utf16().chain(Some(0)).collect();
        let device = unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) }.unwrap();
        let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None) }.unwrap();
        let (mut def, mut min) = (0i64, 0i64);
        unsafe { client.GetDevicePeriod(Some(&mut def), Some(&mut min)) }.unwrap();
        println!("{} ({}): default={} min={}", d.name, d.format_label(), def, min);
        let event = unsafe { CreateEventW(None, false, false, None) }.unwrap();
        for fmt in [SampleFormat::F32, SampleFormat::I16] {
            let wf = stereo_48k(fmt);
            let hr = unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, &wf, None) };
            print!("  {:?} supported={:08X}", fmt, hr.0 as u32);
            for (pname, period) in [("min", min), ("def", def)] {
                for mult in [1i64, 2, 4, 8] {
                    let r = unsafe {
                        client.Initialize(
                            AUDCLNT_SHAREMODE_EXCLUSIVE,
                            AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                            period * mult,
                            period,
                            &wf,
                            None,
                        )
                    };
                    print!(" [{pname}x{mult}:{:08X}]", r.as_ref().err().map(|e| e.code().0 as u32).unwrap_or(0));
                    if r.is_ok() {
                        let _ = unsafe { client.SetEventHandle(event) };
                        let bs = unsafe { client.GetBufferSize() }.unwrap_or(0);
                        print!("(buf={bs})");
                        break;
                    }
                }
            }
            println!();
        }
    }
}
