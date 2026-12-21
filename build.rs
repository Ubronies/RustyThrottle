//! Окно на Slint, значок app.ico из assets/icon.svg, манифест и сведения о версии в exe.

use std::path::PathBuf;

fn main() {
    println!("cargo::rerun-if-changed=assets/icon.svg");
    println!("cargo::rerun-if-changed=app.manifest");
    println!("cargo::rerun-if-changed=lang");
    let cfg = slint_build::CompilerConfiguration::new()
        .with_edition((1, 19))
        .with_style("fluent-dark".into())
        .with_default_translation_context(slint_build::DefaultTranslationContext::None)
        .with_bundled_translations("lang");
    slint_build::compile_with_config("ui/app.slint", cfg).unwrap();

    let root = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let svg = std::fs::read_to_string(root.join("assets/icon.svg")).unwrap();
    let mut dir = ico::IconDir::new(ico::ResourceType::Icon);
    for size in [16, 20, 24, 32, 40, 48, 64, 256] {
        let image = ico::IconImage::from_rgba_data(size, size, render(&svg, size));
        dir.add_entry(ico::IconDirEntry::encode(&image).unwrap());
    }
    dir.write(std::fs::File::create(out.join("app.ico")).unwrap())
        .unwrap();

    // значок в шапке (16 точек) и в настройках (64) при масштабе 100, 125, 150 и 200 %
    for size in [16, 20, 24, 32, 64, 80, 96, 128] {
        std::fs::write(out.join(format!("icon-{size}.rgba")), render(&svg, size)).unwrap();
    }

    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let manifest = std::fs::read_to_string(root.join("app.manifest"))
        .unwrap()
        .replace("0.0.0.0", &format!("{version}.0"));
    std::fs::write(out.join("app.manifest"), manifest).unwrap();
    // без сведений о версии антивирусы считают такую программу подозрительной; компилятор ресурсов
    // читает файл в ANSI, поэтому только латиница
    let numbers = version.replace('.', ",");
    let rc = out.join("app.rc");
    std::fs::write(
        &rc,
        format!(
            r#"1 24 "app.manifest"
1 ICON "app.ico"
1 VERSIONINFO
FILEVERSION {numbers},0
PRODUCTVERSION {numbers},0
FILEOS 0x40004
FILETYPE 0x1
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "Rusty Inc"
      VALUE "ProductName", "RustyThrottle"
      VALUE "FileDescription", "RustyThrottle"
      VALUE "FileVersion", "{version}"
      VALUE "ProductVersion", "{version}"
      VALUE "OriginalFilename", "RustyThrottle.exe"
      VALUE "LegalCopyright", "Made by Arronax, MIT License"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 0x4B0
  END
END
"#
        ),
    )
    .unwrap();
    embed_resource::compile_for(&rc, ["rusty-throttle"], embed_resource::NONE)
        .manifest_required()
        .unwrap();
    // DLL — только из System32, даже те, что нужны до первой строки программы
    println!("cargo::rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
}

/// SVG в точки RGBA с обычной, не умноженной прозрачностью.
fn render(svg: &str, size: u32) -> Vec<u8> {
    use resvg::{tiny_skia, usvg};
    let tree = usvg::Tree::from_str(svg, &usvg::Options::default()).unwrap();
    let mut map = tiny_skia::Pixmap::new(size, size).unwrap();
    let k = size as f32 / tree.size().width();
    resvg::render(&tree, usvg::Transform::from_scale(k, k), &mut map.as_mut());
    let straight = |p: &tiny_skia::PremultipliedColorU8| {
        let c = p.demultiply();
        [c.red(), c.green(), c.blue(), c.alpha()]
    };
    map.pixels().iter().flat_map(straight).collect()
}
