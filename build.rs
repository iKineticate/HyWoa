use std::path::PathBuf;
use std::process::Command;

/// 把 RGBA PNG 编码为单条目 256x256 的 BMP-DIB ICO。
fn write_ico_from_png(
    png_path: &std::path::Path,
    ico_path: &std::path::Path,
) -> Result<(), String> {
    use std::io::BufReader;
    let file = std::fs::File::open(png_path).map_err(|e| e.to_string())?;
    let decoder = png::Decoder::new(BufReader::new(file));
    let mut reader = decoder.read_info().map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; reader.output_buffer_size().ok_or("无法获取 PNG 输出大小")?];
    let info = reader.next_frame(&mut buf).map_err(|e| e.to_string())?;
    if info.color_type != png::ColorType::Rgba {
        return Err("logo.png 必须是 RGBA".into());
    }
    let w = info.width;
    let h = info.height;
    if w == 0 || h == 0 || w > 256 || h > 256 {
        return Err("logo.png 尺寸必须在 1..=256".into());
    }
    let src = &buf[..(w as usize * h as usize * 4)];

    let mut dib = Vec::new();
    dib.extend_from_slice(&40u32.to_le_bytes()); // BITMAPINFOHEADER
    dib.extend_from_slice(&(w as i32).to_le_bytes());
    dib.extend_from_slice(&((h as i32) * 2).to_le_bytes()); // ICO 的高度要乘 2
    dib.extend_from_slice(&1u16.to_le_bytes()); // planes
    dib.extend_from_slice(&32u16.to_le_bytes()); // 32-bit BGRA
    dib.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    let pixel_bytes = w as u32 * h as u32 * 4;
    dib.extend_from_slice(&pixel_bytes.to_le_bytes());
    for _ in 0..4 {
        dib.extend_from_slice(&0i32.to_le_bytes()); // xppm/yppm/clrused/clrimportant
    }
    // DIB 的像素行是自下而上的，PNG 是自上而下；并从 RGBA 转成 BGRA。
    for y in (0..h).rev() {
        let start = y as usize * w as usize * 4;
        let row = &src[start..start + w as usize * 4];
        for px in row.as_chunks::<4>().0 {
            dib.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }
    let mask_row = w.div_ceil(32) * 4;
    dib.resize(dib.len() + (mask_row * h) as usize, 0);

    let mut ico = Vec::with_capacity(22 + dib.len());
    ico.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // ICONDIR
    ico.push(if w >= 256 { 0 } else { w as u8 });
    ico.push(if h >= 256 { 0 } else { h as u8 });
    ico.extend_from_slice(&[0, 0]); // color count / reserved
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&32u16.to_le_bytes());
    ico.extend_from_slice(&(dib.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes());
    ico.extend_from_slice(&dib);
    std::fs::write(ico_path, ico).map_err(|e| e.to_string())
}

fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-light".into());
    slint_build::compile_with_config("ui/app.slint", config).unwrap();

    // Windows 资源：由 ui/logo.png 生成图标（所有构建）+ 管理员权限清单（仅 release）。
    // debug 版不嵌 requireAdministrator 清单，方便在低权限环境下做自动化调试。
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rerun-if-changed=ui/logo.png");
        println!("cargo:rerun-if-changed=ui/hywoa.manifest");
        let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
        let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
        let icon_png = manifest_dir.join("ui").join("logo.png");
        let ico = out.join("icon.ico");
        let manifest = manifest_dir.join("ui").join("hywoa.manifest");
        let is_release = std::env::var("PROFILE").as_deref() == Ok("release");

        let mut icon_ready = false;
        match write_ico_from_png(&icon_png, &ico) {
            Ok(()) => icon_ready = true,
            Err(e) => {
                println!("cargo:warning=ui/logo.png -> ico failed: {e}; exe icon not embedded")
            }
        }

        let mut rc_body = String::new();
        if icon_ready {
            let ico_s = ico.to_string_lossy().replace('\\', "/");
            rc_body.push_str(&format!("1 ICON \"{ico_s}\"\n"));
        }
        if is_release {
            if manifest.exists() {
                let manifest_s = manifest.to_string_lossy().replace('\\', "/");
                // RT_MANIFEST = 24，资源 ID 1 是 exe 的应用清单约定。
                rc_body.push_str(&format!("1 24 \"{manifest_s}\"\n"));
            } else {
                println!("cargo:warning=ui/hywoa.manifest not found; admin manifest not embedded");
            }
        }
        if rc_body.is_empty() {
            return;
        }

        let rc_path = out.join("hywoa.rc");
        let res_path = out.join("hywoa.res");
        if std::fs::write(&rc_path, rc_body).is_err() {
            return;
        }

        let arch = match std::env::var("CARGO_CFG_TARGET_ARCH")
            .unwrap_or_default()
            .as_str()
        {
            "aarch64" => "arm64",
            "x86_64" => "x64",
            "x86" => "x86",
            _ => "x64",
        };
        let mut candidates: Vec<PathBuf> = Vec::new();
        for root in [
            r"C:\Program Files (x86)\Windows Kits\10\bin",
            r"C:\Program Files\Windows Kits\10\bin",
        ] {
            if let Ok(rd) = std::fs::read_dir(root) {
                for e in rd.flatten() {
                    let p = e.path().join(arch).join("rc.exe");
                    if p.exists() {
                        candidates.push(p);
                    }
                }
            }
        }
        candidates.sort();
        if let Some(rc_exe) = candidates.last() {
            match Command::new(rc_exe)
                .arg("/nologo")
                .arg("/fo")
                .arg(&res_path)
                .arg(&rc_path)
                .output()
            {
                Ok(o) if o.status.success() => {
                    println!("cargo:rustc-link-arg-bins={}", res_path.display());
                }
                Ok(o) => println!(
                    "cargo:warning=rc.exe failed: {}",
                    String::from_utf8_lossy(&o.stderr)
                ),
                Err(e) => println!("cargo:warning=rc.exe spawn failed: {e}"),
            }
        } else {
            println!("cargo:warning=rc.exe not found; exe resources not embedded");
        }
    }
}
