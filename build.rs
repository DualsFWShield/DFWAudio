//! Script de build : génère l'icône multi-tailles `assets/app.ico` (16 à 256 px)
//! et embarque les ressources Windows (icône, métadonnées PE, manifeste HiDPI).

use std::fs;
use std::path::Path;

const ICON_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

fn rounded_rect_contains(x: f32, y: f32, left: f32, top: f32, right: f32, bottom: f32, radius: f32) -> bool {
    let cx = x.clamp(left + radius, right - radius);
    let cy = y.clamp(top + radius, bottom - radius);
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= radius * radius
}

fn blend_over(dst: &mut [f32; 4], src_rgb: [u8; 3], src_a: f32) {
    let out_a = src_a + dst[3] * (1.0 - src_a);
    if out_a <= 1e-6 {
        return;
    }
    for c in 0..3 {
        let s = src_rgb[c] as f32 / 255.0;
        dst[c] = (s * src_a + dst[c] * dst[3] * (1.0 - src_a)) / out_a;
    }
    dst[3] = out_a;
}

fn sample_logo(u: f32, v: f32) -> [f32; 4] {
    let mut px = [0.0f32; 4];
    // Fond arrondi #10252D
    let outer = rounded_rect_contains(u, v, 0.03, 0.03, 0.97, 0.97, 0.24);
    if !outer {
        return px;
    }
    blend_over(&mut px, [0x10, 0x25, 0x2D], 1.0);
    // Bordure subtile #4FD1E8
    let inner = rounded_rect_contains(u, v, 0.075, 0.075, 0.925, 0.925, 0.205);
    if !inner {
        blend_over(&mut px, [0x4F, 0xD1, 0xE8], 0.55);
    }
    // 4 barres d'onde identiques au logo vectoriel de l'interface
    let bars: [(f32, f32, [u8; 3]); 4] = [
        (0.24, 0.34, [0x4F, 0xD1, 0xE8]),
        (0.41, 0.62, [0x4F, 0xD1, 0xE8]),
        (0.58, 0.46, [0x9B, 0x8C, 0xFF]),
        (0.75, 0.28, [0x9B, 0x8C, 0xFF]),
    ];
    let hw: f32 = 0.052;
    let br: f32 = 0.04;
    for (cx, h, color) in bars {
        let hh = h * 0.5;
        if rounded_rect_contains(u, v, cx - hw, 0.5 - hh, cx + hw, 0.5 + hh, br.min(hw).min(hh)) {
            blend_over(&mut px, color, 1.0);
        }
    }
    px
}

fn render_icon_rgba(size: u32) -> Vec<u8> {
    let ss = 4u32;
    let mut rgba = vec![0u8; (size * size * 4) as usize];
    for y in 0..size {
        for x in 0..size {
            let mut sum = [0.0f32; 4];
            for sy in 0..ss {
                for sx in 0..ss {
                    let u = (x as f32 + (sx as f32 + 0.5) / ss as f32) / size as f32;
                    let v = (y as f32 + (sy as f32 + 0.5) / ss as f32) / size as f32;
                    let s = sample_logo(u, v);
                    sum[0] += s[0] * s[3];
                    sum[1] += s[1] * s[3];
                    sum[2] += s[2] * s[3];
                    sum[3] += s[3];
                }
            }
            let n = (ss * ss) as f32;
            let a = (sum[3] / n).clamp(0.0, 1.0);
            let i = ((y * size + x) * 4) as usize;
            if a > 1e-5 {
                rgba[i] = ((sum[0] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 1] = ((sum[1] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 2] = ((sum[2] / sum[3]).clamp(0.0, 1.0) * 255.0).round() as u8;
                rgba[i + 3] = (a * 255.0).round() as u8;
            }
        }
    }
    rgba
}

fn make_dib_icon_image(size: u32) -> Vec<u8> {
    let rgba = render_icon_rgba(size);
    let xor_bytes = (size * size * 4) as usize;
    let mask_row = (((size + 31) / 32) * 4) as usize;
    let and_bytes = mask_row * size as usize;
    let mut buf = Vec::with_capacity(40 + xor_bytes + and_bytes);

    // BITMAPINFOHEADER (40 octets)
    buf.extend_from_slice(&40u32.to_le_bytes()); // biSize
    buf.extend_from_slice(&(size as i32).to_le_bytes()); // biWidth
    buf.extend_from_slice(&((size * 2) as i32).to_le_bytes()); // biHeight (XOR + AND)
    buf.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    buf.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    buf.extend_from_slice(&0u32.to_le_bytes()); // biCompression (BI_RGB)
    buf.extend_from_slice(&((xor_bytes + and_bytes) as u32).to_le_bytes()); // biSizeImage
    buf.extend_from_slice(&0i32.to_le_bytes()); // biXPelsPerMeter
    buf.extend_from_slice(&0i32.to_le_bytes()); // biYPelsPerMeter
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrUsed
    buf.extend_from_slice(&0u32.to_le_bytes()); // biClrImportant

    // Pixels BGRA bottom-up non prémultipliés
    for y in (0..size).rev() {
        for x in 0..size {
            let i = ((y * size + x) * 4) as usize;
            buf.push(rgba[i + 2]);
            buf.push(rgba[i + 1]);
            buf.push(rgba[i]);
            buf.push(rgba[i + 3]);
        }
    }

    // Masque AND (0 = utiliser le canal alpha 32 bits)
    buf.resize(buf.len() + and_bytes, 0u8);
    buf
}

fn generate_ico() -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = ICON_SIZES
        .iter()
        .map(|&s| (s, make_dib_icon_image(s)))
        .collect();
    let count = images.len() as u16;
    let mut ico = Vec::new();
    // ICONDIR (6 octets)
    ico.extend_from_slice(&0u16.to_le_bytes()); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // type = icon
    ico.extend_from_slice(&count.to_le_bytes());

    let mut offset = 6u32 + (count as u32) * 16u32;
    for (size, data) in &images {
        let dim = if *size >= 256 { 0u8 } else { *size as u8 };
        ico.push(dim); // bWidth
        ico.push(dim); // bHeight
        ico.push(0); // bColorCount
        ico.push(0); // bReserved
        ico.extend_from_slice(&1u16.to_le_bytes()); // wPlanes
        ico.extend_from_slice(&32u16.to_le_bytes()); // wBitCount
        ico.extend_from_slice(&(data.len() as u32).to_le_bytes()); // dwBytesInRes
        ico.extend_from_slice(&offset.to_le_bytes()); // dwImageOffset
        offset += data.len() as u32;
    }
    for (_, data) in images {
        ico.extend_from_slice(&data);
    }
    ico
}

const APP_MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="DFW.AudioRouter" version="0.2.0.0"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
      </requestedPrivileges>
    </security>
  </trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
    </application>
  </compatibility>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.ico");

    let ico_path = Path::new("assets/app.ico");
    let ico_bytes = generate_ico();
    let needs_write = match fs::read(ico_path) {
        Ok(existing) => existing != ico_bytes,
        Err(_) => true,
    };
    if needs_write {
        if let Some(parent) = ico_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        fs::write(ico_path, &ico_bytes).expect("écriture de assets/app.ico impossible");
    }

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/app.ico");
        res.set("ProductName", "DFW Audio Router");
        res.set(
            "FileDescription",
            "Routeur audio multi-sorties et par application Windows 11",
        );
        res.set("OriginalFilename", "dfw-audio.exe");
        res.set("InternalName", "dfw-audio");
        res.set("CompanyName", "DFW Audio");
        res.set("LegalCopyright", "MIT License");
        res.set_manifest(APP_MANIFEST);
        res.compile()
            .expect("compilation des ressources Windows impossible");
    }
}
