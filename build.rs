//! Сборка: Slint UI + UAC-манифест + иконки.
//! app.ico (16/32/48/256) рендерится из assets/icon.svg; из того же SVG
//! готовятся 4 цветных RGBA-варианта 32×32 для трея (цвет делится в tray.rs).

use std::path::PathBuf;

fn main() {
    slint_build::compile("ui/app.slint").unwrap();

    // UAC: requireAdministrator — драйвер MSR требует прав администратора
    let manifest = manifest_dir().join("app.manifest");
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    let svg = std::fs::read_to_string(manifest_dir().join("assets/icon.svg")).unwrap();
    let icon = render(&svg, 256, 256);

    // app.ico: мультиразмерный (Проводник/панель задач/Alt-Tab)
    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16u32, 32, 48, 256] {
        let px = if size == 256 { icon.clone() } else { render(&svg, size, size) };
        dir.add_entry(ico::IconDirEntry::encode(&ico::IconImage::from_rgba_data(size, size, unpremultiply(&px))).unwrap());
    }
    let ico_path = out.join("app.ico");
    dir.write(std::fs::File::create(&ico_path).unwrap()).unwrap();

    // Ресурсный файл: манифест + иконка + VERSIONINFO. Эвристики антивирусов
    // смотрят метаданные exe: системная утилита без VersionInfo — само по
    // себе подозрение (Behavior:Win32/Execution.Aim по поведению + пустые
    // свойства файла). Строки ASCII-only: rc-компилятор читает файл в ANSI.
    let ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let ver_csv = ver.replace('.', ",");
    let rc = out.join("app.rc");
    std::fs::write(
        &rc,
        format!(
            "1 24 \"{}\"\n1 ICON \"app.ico\"\n1 VERSIONINFO\nFILEVERSION {ver_csv},0\nPRODUCTVERSION {ver_csv},0\nFILEOS 0x40004\nFILETYPE 0x1\nBEGIN\n  BLOCK \"StringFileInfo\"\n  BEGIN\n    BLOCK \"040904B0\"\n    BEGIN\n      VALUE \"CompanyName\", \"Ubronies\"\n      VALUE \"ProductName\", \"RustyThrottle\"\n      VALUE \"FileDescription\", \"RustyThrottle CPU power control\"\n      VALUE \"FileVersion\", \"{ver}.0\"\n      VALUE \"ProductVersion\", \"{ver}.0\"\n      VALUE \"OriginalFilename\", \"RustyThrottle.exe\"\n      VALUE \"LegalCopyright\", \"MIT License\"\n    END\n  END\n  BLOCK \"VarFileInfo\"\n  BEGIN\n    VALUE \"Translation\", 0x409, 0x4B0\n  END\nEND\n",
            manifest.to_string_lossy().replace('\\', "/")
        ),
    )
    .unwrap();
    // Манифест обязателен (без него exe стартует без UAC и не получит права на MSR)
    embed_resource::compile(&rc, embed_resource::NONE).manifest_required().unwrap();

    // Цветные варианты для трея: подложку убираем, акценты перекрашиваем
    for (name, hex) in [
        ("quiet", "#34D399"),
        ("balance", "#38BDF8"),
        ("stock", "#FACC15"),
        ("alarm", "#EF4444"),
    ] {
        let variant = svg
            .replace("fill=\"#1A1D23\"", "fill=\"none\"")
            .replace("#38BDF8", hex)
            .replace("#34D399", hex);
        let px = render(&variant, 32, 32);
        std::fs::write(out.join(format!("tray-{name}.bin")), unpremultiply(&px)).unwrap();
    }
}

fn manifest_dir() -> PathBuf {
    PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
}

/// Рендер SVG в RGBA (premultiplied, как отдаёт tiny-skia).
fn render(svg: &str, w: u32, h: u32) -> Vec<u8> {
    let tree = resvg::usvg::Tree::from_str(svg, &resvg::usvg::Options::default()).unwrap();
    let mut pixmap = resvg::tiny_skia::Pixmap::new(w, h).unwrap();
    let s = w as f32 / tree.size().width();
    resvg::render(&tree, resvg::usvg::Transform::from_scale(s, s), &mut pixmap.as_mut());
    pixmap.data().to_vec()
}

/// Из premultiplied RGBA в прямое (straight) alpha — для ico и tray-icon.
fn unpremultiply(px: &[u8]) -> Vec<u8> {
    px.chunks_exact(4)
        .flat_map(|c| {
            let (r, g, b, a) = (c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32);
            if a == 0 {
                [0, 0, 0, 0]
            } else {
                [(r * 255 / a) as u8, (g * 255 / a) as u8, (b * 255 / a) as u8, a as u8]
            }
        })
        .collect()
}
