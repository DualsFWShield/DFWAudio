//! Script de build : génère l'icône multi-tailles `assets/app.ico` (16 à 256 px)
//! et embarque les ressources Windows (icône, métadonnées PE, manifeste HiDPI).

use std::fs;
use std::path::Path;

const ICON_SIZES: [u32; 7] = [16, 24, 32, 48, 64, 128, 256];

include!("src/icon_art.rs");

fn render_icon_rgba(size: u32) -> Vec<u8> {
    let ss = if size <= 32 { 6 } else { 4 };
    render_icon_rgba_ss(size, ss)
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
    println!("cargo:rerun-if-changed=src/icon_art.rs");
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
