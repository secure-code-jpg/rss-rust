// Keep the bundled fonts first. Only inspect known system font locations,
// including the read-only host fonts exposed by Flatpak.
use std::fs;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::Arc;

use egui::{FontData, FontDefinitions, FontFamily};

const MAX_BYTES: u64 = 48 * 1024 * 1024;

fn fallback(name: &str) -> bool {
    matches!(
        name,
        "DejaVuSans.ttf"
            | "NotoSansCJK-Regular.ttc"
            | "NotoSansSC-Regular.otf"
            | "NotoSansJP-Regular.otf"
            | "NotoSansKR-Regular.otf"
            | "NotoEmoji-Regular.ttf"
            | "NotoColorEmoji.ttf"
            | "Symbola.ttf"
            | "unifont.otf"
            | "unifont.ttf"
            | "NotoSans-Regular.ttf"
            | "NotoSansSymbols-Regular.ttf"
            | "NotoSansSymbols2-Regular.ttf"
            | "NotoSansMath-Regular.ttf"
            | "NotoSansArabic-Regular.ttf"
            | "NotoNaskhArabic-Regular.ttf"
            | "NotoSansHebrew-Regular.ttf"
            | "NotoSansDevanagari-Regular.ttf"
            | "NotoSansBengali-Regular.ttf"
            | "NotoSansGujarati-Regular.ttf"
            | "NotoSansTamil-Regular.ttf"
            | "NotoSansTelugu-Regular.ttf"
            | "NotoSansThai-Regular.ttf"
            | "NotoSansKhmer-Regular.ttf"
            | "NotoSansGeorgian-Regular.ttf"
            | "NotoSansArmenian-Regular.ttf"
            | "NotoSansEthiopic-Regular.ttf"
            | "NotoSansMyanmar-Regular.ttf"
    )
}

fn load(dir: &Path, depth: usize, fonts: &mut FontDefinitions, remaining: &mut u64) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() && depth > 0 {
            load(&entry.path(), depth - 1, fonts, remaining);
            continue;
        }
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !kind.is_file() || !fallback(&name) || fonts.font_data.contains_key(&name) {
            continue;
        }
        let Ok(file) = fs::File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(entry.path())
        else {
            continue;
        };
        let Ok(meta) = file.metadata() else {
            continue;
        };
        if !meta.is_file() || meta.len() > *remaining || meta.len() < 12 {
            continue;
        }
        let mut bytes = Vec::new();
        if file.take(meta.len()).read_to_end(&mut bytes).is_err()
            || bytes.len() as u64 != meta.len()
        {
            continue;
        }
        *remaining -= meta.len();
        fonts
            .font_data
            .insert(name.clone(), Arc::new(FontData::from_owned(bytes)));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .push(name);
    }
}

pub fn install(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let mut remaining = MAX_BYTES;
    for root in [
        "/usr/share/fonts",
        "/run/host/fonts",
        "/usr/local/share/fonts",
    ] {
        load(Path::new(root), 3, &mut fonts, &mut remaining);
    }
    ctx.set_fonts(fonts);
}

#[cfg(test)]
mod tests {
    #[test]
    fn installed_noto_fallbacks_render_in_the_reader() {
        let file = "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc";
        if !std::path::Path::new(file).is_file() {
            return;
        }
        let ctx = egui::Context::default();
        super::install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let font = egui::FontId::proportional(20.0);
            ui.fonts_mut(|fonts| assert!(fonts.has_glyphs(&font, "中文日本語한국어")));
        });
        output.textures_delta.clear();
    }
}
