use eframe::egui::{self, Color32, Rounding, Stroke};
use serde_json::{json, Value};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

pub fn themes_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("themes")))
            .unwrap_or_else(|| PathBuf::from("themes"))
    })
}
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ThemeChoice {
    Builtin(ThemeId),
    Custom(String), // filename stem in <exe_dir>\themes\<name>.json
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeId {
    Catppuccin,
    Unslop,
    Bleachbooru,
    E621,
    Rule34,
    BooruLight,
}

impl ThemeId {
    pub const ALL: [ThemeId; 6] = [
        ThemeId::Catppuccin,
        ThemeId::Unslop,
        ThemeId::Bleachbooru,
        ThemeId::E621,
        ThemeId::Rule34,
        ThemeId::BooruLight,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            ThemeId::Catppuccin => "Catppuccin (Стандарт)",
            ThemeId::Unslop => "Unslop (Графит)",
            ThemeId::Bleachbooru => "Bleachbooru (Obsidian & Orange)",
            ThemeId::E621 => "e621 (Navy & Gold)",
            ThemeId::Rule34 => "Rule34 (Mint)",
            ThemeId::BooruLight => "Booru Light",
        }
    }

    pub fn key(&self) -> &'static str {
        match self {
            ThemeId::Catppuccin => "catppuccin",
            ThemeId::Unslop => "unslop",
            ThemeId::Bleachbooru => "bleachbooru",
            ThemeId::E621 => "e621",
            ThemeId::Rule34 => "rule34",
            ThemeId::BooruLight => "booru_light",
        }
    }

    pub fn from_key(k: &str) -> Option<Self> {
        match k.trim().to_lowercase().as_str() {
            "catppuccin" => Some(ThemeId::Catppuccin),
            "unslop" => Some(ThemeId::Unslop),
            "bleachbooru" | "bleach" => Some(ThemeId::Bleachbooru),
            "e621" => Some(ThemeId::E621),
            "rule34" => Some(ThemeId::Rule34),
            "booru_light" | "light" => Some(ThemeId::BooruLight),
            _ => None,
        }
    }
}

impl ThemeChoice {
    pub fn key(&self) -> String {
        match self {
            ThemeChoice::Builtin(id) => id.key().to_string(),
            ThemeChoice::Custom(name) => format!("custom:{}", name),
        }
    }

    pub fn from_key(k: &str) -> Self {
        let t = k.trim();
        if let Some(rest) = t.strip_prefix("custom:") {
            if !rest.is_empty() {
                return ThemeChoice::Custom(rest.to_string());
            }
        }
        ThemeChoice::Builtin(ThemeId::from_key(t).unwrap_or(ThemeId::Catppuccin))
    }
}

#[derive(Clone, Debug)]
pub struct CustomTheme {
    pub id: String,
    pub name: String,
    pub palette: ThemePalette,
}

#[derive(Clone, Copy, Debug)]
pub struct ThemePalette {
    pub dark: bool,
    pub bg_base: Color32,
    pub bg_panel: Color32,
    pub bg_surface: Color32,
    pub bg_elevated: Color32,
    pub bg_hover: Color32,
    pub border: Color32,
    pub text_primary: Color32,
    pub text_secondary: Color32,
    pub text_muted: Color32,
    pub accent: Color32,
    pub accent_text: Color32,
    pub selection_bg: Color32,
}

impl ThemeId {
    pub fn palette(&self) -> ThemePalette {
        match self {
            ThemeId::Catppuccin => ThemePalette {
                dark: true,
                bg_base: Color32::from_rgb(18, 19, 30),
                bg_panel: Color32::from_rgb(20, 21, 33),
                bg_surface: Color32::from_rgb(26, 28, 42),
                bg_elevated: Color32::from_rgb(36, 39, 58),
                bg_hover: Color32::from_rgb(48, 52, 76),
                border: Color32::from_rgb(52, 56, 80),
                text_primary: Color32::from_rgb(232, 238, 255),
                text_secondary: Color32::from_rgb(166, 173, 200),
                text_muted: Color32::from_rgb(127, 132, 156),
                accent: Color32::from_rgb(137, 180, 250),
                accent_text: Color32::from_rgb(18, 19, 30),
                selection_bg: Color32::from_rgb(45, 76, 138),
            },
            ThemeId::Unslop => ThemePalette {
                dark: true,
                bg_base: Color32::from_rgb(19, 19, 21),
                bg_panel: Color32::from_rgb(24, 24, 27),
                bg_surface: Color32::from_rgb(30, 30, 34),
                bg_elevated: Color32::from_rgb(39, 39, 44),
                bg_hover: Color32::from_rgb(49, 49, 55),
                border: Color32::from_rgb(52, 52, 58),
                text_primary: Color32::from_rgb(237, 237, 239),
                text_secondary: Color32::from_rgb(161, 161, 170),
                text_muted: Color32::from_rgb(113, 113, 122),
                accent: Color32::from_rgb(217, 119, 54),
                accent_text: Color32::from_rgb(19, 19, 21),
                selection_bg: Color32::from_rgb(56, 44, 34),
            },
            // Bleachbooru: Shinigami Obsidian + Blazing Hollow Orange + stark white ink
            ThemeId::Bleachbooru => ThemePalette {
                dark: true,
                bg_base: Color32::from_rgb(12, 13, 17),
                bg_panel: Color32::from_rgb(18, 19, 25),
                bg_surface: Color32::from_rgb(25, 27, 35),
                bg_elevated: Color32::from_rgb(35, 37, 47),
                bg_hover: Color32::from_rgb(47, 49, 61),
                border: Color32::from_rgb(62, 52, 46),
                text_primary: Color32::from_rgb(242, 244, 248),
                text_secondary: Color32::from_rgb(184, 188, 198),
                text_muted: Color32::from_rgb(128, 132, 144),
                accent: Color32::from_rgb(255, 107, 26),
                accent_text: Color32::from_rgb(14, 14, 16),
                selection_bg: Color32::from_rgb(92, 42, 18),
            },
            ThemeId::E621 => ThemePalette {
                dark: true,
                bg_base: Color32::from_rgb(2, 15, 35),
                bg_panel: Color32::from_rgb(11, 30, 58),
                bg_surface: Color32::from_rgb(21, 47, 86),
                bg_elevated: Color32::from_rgb(31, 60, 103),
                bg_hover: Color32::from_rgb(42, 77, 128),
                border: Color32::from_rgb(48, 84, 138),
                text_primary: Color32::from_rgb(232, 241, 250),
                text_secondary: Color32::from_rgb(180, 199, 217),
                text_muted: Color32::from_rgb(122, 152, 184),
                accent: Color32::from_rgb(252, 177, 63),
                accent_text: Color32::from_rgb(12, 22, 38),
                selection_bg: Color32::from_rgb(43, 82, 138),
            },
            ThemeId::Rule34 => ThemePalette {
                dark: false,
                bg_base: Color32::from_rgb(170, 229, 164),
                bg_panel: Color32::from_rgb(186, 236, 181),
                bg_surface: Color32::from_rgb(215, 247, 212),
                bg_elevated: Color32::from_rgb(154, 219, 148),
                bg_hover: Color32::from_rgb(138, 208, 132),
                border: Color32::from_rgb(118, 188, 112),
                text_primary: Color32::from_rgb(20, 38, 20),
                text_secondary: Color32::from_rgb(42, 74, 42),
                text_muted: Color32::from_rgb(66, 104, 66),
                accent: Color32::from_rgb(28, 116, 48),
                accent_text: Color32::from_rgb(245, 255, 245),
                selection_bg: Color32::from_rgb(126, 204, 120),
            },
            ThemeId::BooruLight => ThemePalette {
                dark: false,
                bg_base: Color32::from_rgb(244, 246, 249),
                bg_panel: Color32::from_rgb(255, 255, 255),
                bg_surface: Color32::from_rgb(248, 250, 252),
                bg_elevated: Color32::from_rgb(233, 237, 243),
                bg_hover: Color32::from_rgb(220, 227, 238),
                border: Color32::from_rgb(206, 214, 226),
                text_primary: Color32::from_rgb(24, 28, 36),
                text_secondary: Color32::from_rgb(76, 86, 106),
                text_muted: Color32::from_rgb(120, 130, 148),
                accent: Color32::from_rgb(0, 115, 255),
                accent_text: Color32::WHITE,
                selection_bg: Color32::from_rgb(212, 231, 255),
            },
        }
    }
}

impl ThemePalette {
    pub fn apply_to_ctx(&self, ctx: &egui::Context) {
        let p = *self;
        let mut v = if p.dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        v.panel_fill = p.bg_base;
        v.window_fill = p.bg_panel;
        v.faint_bg_color = p.bg_surface;
        v.extreme_bg_color = p.bg_base;
        v.window_stroke = Stroke::new(1.0_f32, p.border);
        v.window_rounding = Rounding::same(8.0);
        v.override_text_color = Some(p.text_primary);

        v.widgets.noninteractive.bg_fill = p.bg_panel;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, p.border);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);

        v.widgets.inactive.bg_fill = p.bg_elevated;
        v.widgets.inactive.weak_bg_fill = p.bg_surface;
        v.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
        v.widgets.inactive.rounding = Rounding::same(6.0);

        v.widgets.hovered.bg_fill = p.bg_hover;
        v.widgets.hovered.weak_bg_fill = p.bg_hover;
        v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
        v.widgets.hovered.rounding = Rounding::same(6.0);

        v.widgets.active.bg_fill = p.selection_bg;
        v.widgets.active.bg_stroke = Stroke::new(1.0_f32, p.accent);
        v.widgets.active.fg_stroke = Stroke::new(1.0_f32, p.text_primary);
        v.widgets.active.rounding = Rounding::same(6.0);

        v.selection.bg_fill = p.selection_bg;
        v.selection.stroke = Stroke::new(1.0_f32, p.accent);

        ctx.set_visuals(v);
    }

    pub fn to_json(&self, name: &str) -> String {
        let obj = json!({
            "name": name,
            "dark": self.dark,
            "bg_base": to_hex(self.bg_base),
            "bg_panel": to_hex(self.bg_panel),
            "bg_surface": to_hex(self.bg_surface),
            "bg_elevated": to_hex(self.bg_elevated),
            "bg_hover": to_hex(self.bg_hover),
            "border": to_hex(self.border),
            "text_primary": to_hex(self.text_primary),
            "text_secondary": to_hex(self.text_secondary),
            "text_muted": to_hex(self.text_muted),
            "accent": to_hex(self.accent),
            "accent_text": to_hex(self.accent_text),
            "selection_bg": to_hex(self.selection_bg),
        });
        serde_json::to_string_pretty(&obj).unwrap_or_default()
    }
}

fn to_hex(c: Color32) -> String {
    format!("#{:02X}{:02X}{:02X}", c.r(), c.g(), c.b())
}

fn parse_hex(s: &str) -> Option<Color32> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let r = u8::from_str_radix(&h[0..2], 16).ok()?;
    let g = u8::from_str_radix(&h[2..4], 16).ok()?;
    let b = u8::from_str_radix(&h[4..6], 16).ok()?;
    Some(Color32::from_rgb(r, g, b))
}

fn shift_color(c: Color32, delta: i16) -> Color32 {
    let clamp = |v: i16| v.clamp(0, 255) as u8;
    Color32::from_rgb(
        clamp(c.r() as i16 + delta),
        clamp(c.g() as i16 + delta),
        clamp(c.b() as i16 + delta),
    )
}

fn luma(c: Color32) -> f32 {
    0.299 * c.r() as f32 + 0.587 * c.g() as f32 + 0.114 * c.b() as f32
}

pub fn load_custom_themes() -> Vec<CustomTheme> {
    let mut out = Vec::new();
    let dir = themes_dir();
    let _ = fs::create_dir_all(dir);
    let Ok(rd) = fs::read_dir(dir) else { return out };
    for entry in rd.flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("json")) != Some(true) {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&p) else { continue };
        let Ok(val) = serde_json::from_str::<Value>(raw.trim_start_matches('\u{feff}')) else { continue };
        let id = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
        if id.is_empty() {
            continue;
        }
        let name = val.get("name").and_then(|v| v.as_str()).unwrap_or(&id).to_string();
        let def = ThemeId::Catppuccin.palette();
        let col = |k: &str, fb: Color32| -> Color32 {
            val.get(k).and_then(|v| v.as_str()).and_then(parse_hex).unwrap_or(fb)
        };
        let bg_base = col("bg_base", def.bg_base);
        let dark = val.get("dark").and_then(|v| v.as_bool()).unwrap_or_else(|| luma(bg_base) < 128.0);
        let accent = col("accent", def.accent);
        let pal = ThemePalette {
            dark,
            bg_base,
            bg_panel: col("bg_panel", shift_color(bg_base, if dark { 6 } else { 8 })),
            bg_surface: col("bg_surface", shift_color(bg_base, if dark { 12 } else { 4 })),
            bg_elevated: col("bg_elevated", shift_color(bg_base, if dark { 22 } else { -12 })),
            bg_hover: col("bg_hover", shift_color(bg_base, if dark { 32 } else { -22 })),
            border: col("border", shift_color(bg_base, if dark { 38 } else { -36 })),
            text_primary: col("text_primary", if dark { Color32::from_rgb(235, 238, 245) } else { Color32::from_rgb(22, 26, 34) }),
            text_secondary: col("text_secondary", if dark { Color32::from_rgb(168, 174, 190) } else { Color32::from_rgb(76, 84, 98) }),
            text_muted: col("text_muted", if dark { Color32::from_rgb(120, 126, 140) } else { Color32::from_rgb(122, 130, 144) }),
            accent,
            accent_text: col("accent_text", if luma(accent) > 140.0 { Color32::from_rgb(16, 18, 22) } else { Color32::WHITE }),
            selection_bg: col("selection_bg", Color32::from_rgb(
                ((bg_base.r() as u16 * 2 + accent.r() as u16) / 3) as u8,
                ((bg_base.g() as u16 * 2 + accent.g() as u16) / 3) as u8,
                ((bg_base.b() as u16 * 2 + accent.b() as u16) / 3) as u8,
            )),
        };
        out.push(CustomTheme { id, name, palette: pal });
    }
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    out
}

pub fn resolve_palette(choice: &ThemeChoice, customs: &[CustomTheme]) -> ThemePalette {
    match choice {
        ThemeChoice::Builtin(id) => id.palette(),
        ThemeChoice::Custom(cid) => customs
            .iter()
            .find(|c| c.id.eq_ignore_ascii_case(cid))
            .map(|c| c.palette)
            .unwrap_or_else(|| ThemeId::Catppuccin.palette()),
    }
}

/// Extracts dominant base background + most vibrant accent from an RGBA pixel list
fn palette_from_rgb_samples(samples: &[(u8, u8, u8)]) -> ThemePalette {
    if samples.is_empty() {
        return ThemeId::Catppuccin.palette();
    }
    // Quantize into 16x16x16 color buckets to find dominant background & vibrant accent
    let mut buckets: std::collections::HashMap<(u8, u8, u8), (u64, u64, u64, u64)> =
        std::collections::HashMap::new();
    for &(r, g, b) in samples {
        let key = (r >> 4, g >> 4, b >> 4);
        let e = buckets.entry(key).or_insert((0, 0, 0, 0));
        e.0 += 1;
        e.1 += r as u64;
        e.2 += g as u64;
        e.3 += b as u64;
    }
    let mut best_bg = (22u8, 24u8, 34u8);
    let mut best_bg_score = 0u64;
    let mut best_acc = (137u8, 180u8, 250u8);
    let mut best_acc_score = 0.0f32;

    for &(cnt, sr, sg, sb) in buckets.values() {
        let r = (sr / cnt) as u8;
        let g = (sg / cnt) as u8;
        let b = (sb / cnt) as u8;
        let maxc = r.max(g).max(b) as f32;
        let minc = r.min(g).min(b) as f32;
        let sat = if maxc > 0.0 { (maxc - minc) / maxc } else { 0.0 };

        // Prefer low-saturation dominant colors for background
        let bg_weight = if sat < 0.45 { cnt * 2 } else { cnt };
        if bg_weight > best_bg_score {
            best_bg_score = bg_weight;
            best_bg = (r, g, b);
        }
        // Prefer saturated, visible colors for accent
        let lum = 0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32;
        if sat > 0.28 && lum > 55.0 && lum < 235.0 {
            let score = sat * sat * (cnt as f32).sqrt();
            if score > best_acc_score {
                best_acc_score = score;
                best_acc = (r, g, b);
            }
        }
    }

    let bg_base = Color32::from_rgb(best_bg.0, best_bg.1, best_bg.2);
    let dark = luma(bg_base) < 128.0;
    let accent = Color32::from_rgb(best_acc.0, best_acc.1, best_acc.2);
    ThemePalette {
        dark,
        bg_base,
        bg_panel: shift_color(bg_base, if dark { 7 } else { 8 }),
        bg_surface: shift_color(bg_base, if dark { 14 } else { 4 }),
        bg_elevated: shift_color(bg_base, if dark { 24 } else { -14 }),
        bg_hover: shift_color(bg_base, if dark { 34 } else { -24 }),
        border: shift_color(bg_base, if dark { 42 } else { -38 }),
        text_primary: if dark { Color32::from_rgb(236, 239, 246) } else { Color32::from_rgb(20, 24, 32) },
        text_secondary: if dark { Color32::from_rgb(172, 178, 194) } else { Color32::from_rgb(72, 80, 96) },
        text_muted: if dark { Color32::from_rgb(124, 130, 146) } else { Color32::from_rgb(120, 128, 142) },
        accent,
        accent_text: if luma(accent) > 140.0 { Color32::from_rgb(16, 18, 22) } else { Color32::WHITE },
        selection_bg: Color32::from_rgb(
            ((bg_base.r() as u16 * 2 + accent.r() as u16) / 3) as u8,
            ((bg_base.g() as u16 * 2 + accent.g() as u16) / 3) as u8,
            ((bg_base.b() as u16 * 2 + accent.b() as u16) / 3) as u8,
        ),
    }
}

/// Imports a theme from:
/// - `.json` (copies into <exe_dir>\themes\)
/// - `.acs4` / `.acs5` (AIMP skin: scans embedded PNG streams and extracts dominant palette!)
/// - `.png` / `.jpg` / `.jpeg` / `.webp` / `.bmp` (extracts dominant palette from image/screenshot!)
pub fn import_theme_file(src: &Path) -> Result<String, String> {
    let _ = fs::create_dir_all(themes_dir());
    let stem = src
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "imported".into());
    let ext = src
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    let safe_id: String = stem
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '_' || c == '-' || c == ' ' { c } else { '_' })
        .collect::<String>()
        .trim()
        .to_string();
    let id = if safe_id.is_empty() { "imported_theme".into() } else { safe_id };
    let dst = themes_dir().join(format!("{}.json", id));

    if ext == "json" {
        let raw = fs::read_to_string(src).map_err(|e| e.to_string())?;
        let _: Value = serde_json::from_str(raw.trim_start_matches('\u{feff}'))
            .map_err(|e| format!("Некорректный JSON темы: {}", e))?;
        fs::write(&dst, raw.as_bytes()).map_err(|e| e.to_string())?;
        return Ok(id);
    }

    let mut samples: Vec<(u8, u8, u8)> = Vec::new();
    if matches!(ext.as_str(), "acs4" | "acs5") {
        // Scan binary AIMP skin container for embedded PNG images (\x89PNG\r\n\x1a\n ... IEND)
        let bytes = fs::read(src).map_err(|e| e.to_string())?;
        let png_sig = b"\x89PNG\r\n\x1a\n";
        let iend_sig = b"IEND";
        let mut pos = 0usize;
        let mut decoded = 0usize;
        while pos + 8 < bytes.len() && decoded < 24 {
            if let Some(rel) = bytes[pos..].windows(8).position(|w| w == png_sig) {
                let start = pos + rel;
                if let Some(iend_rel) = bytes[start..].windows(4).position(|w| w == iend_sig) {
                    let end = (start + iend_rel + 8).min(bytes.len());
                    if let Ok(img) = image::load_from_memory(&bytes[start..end]) {
                        let small = img.thumbnail(64, 64).to_rgba8();
                        for px in small.pixels() {
                            if px[3] > 200 {
                                samples.push((px[0], px[1], px[2]));
                            }
                        }
                        decoded += 1;
                    }
                    pos = end;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        if samples.is_empty() {
            return Err("В файле скина AIMP не найдено встроенных PNG-текстур.".into());
        }
    } else {
        // Any image / screenshot -> auto-extract color palette!
        let img = image::open(src).map_err(|e| format!("Не удалось открыть файл как изображение: {}", e))?;
        let small = img.thumbnail(96, 96).to_rgba8();
        for px in small.pixels() {
            if px[3] > 200 {
                samples.push((px[0], px[1], px[2]));
            }
        }
    }

    let pal = palette_from_rgb_samples(&samples);
    let label = if matches!(ext.as_str(), "acs4" | "acs5") {
        format!("{} (AIMP)", stem)
    } else {
        stem
    };
    fs::write(&dst, pal.to_json(&label).as_bytes()).map_err(|e| e.to_string())?;
    Ok(id)
}

pub fn pick_theme_file_dialog() -> Option<PathBuf> {
    let script = r#"
Add-Type -AssemblyName System.Windows.Forms
$dlg = New-Object System.Windows.Forms.OpenFileDialog
$dlg.Title = "Импорт темы (AIMP .acs4/.acs5, JSON или картинка)"
$dlg.Filter = "Темы и скины (*.acs4;*.acs5;*.json;*.png;*.jpg;*.webp)|*.acs4;*.acs5;*.json;*.png;*.jpg;*.jpeg;*.webp|Все файлы (*.*)|*.*"
if ($dlg.ShowDialog() -eq [System.Windows.Forms.DialogResult]::OK) {
    [Console]::OutputEncoding = [System.Text.Encoding]::UTF8
    Write-Output $dlg.FileName
}
"#;
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-STA", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(PathBuf::from(s)) }
}
