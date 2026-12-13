#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod mpv_player;
mod theme;
mod win_tray;

use arboard::{Clipboard, ImageData};
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use egui::{Color32, ColorImage, FontData, FontDefinitions, FontFamily, RichText, Stroke, TextureHandle, Vec2};
use image::codecs::gif::GifDecoder;
use image::imageops::FilterType;
use image::AnimationDecoder;
use mpv_player::{MpvAudioPlayer, MpvPlayer};
use theme::{
    import_theme_file, load_custom_themes, pick_theme_file_dialog, resolve_palette, themes_dir,
    CustomTheme, ThemeChoice, ThemeId, ThemePalette,
};
use win_tray::{TrayCmd, WinTrayHandle};
use rusqlite::{params_from_iter, Connection};
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn env_path(names: &[&str]) -> Option<PathBuf> {
    names
        .iter()
        .find_map(|name| std::env::var(name).ok())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn user_dir(segment: &str) -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| PathBuf::from(p).join(segment))
        .unwrap_or_else(|| PathBuf::from(segment))
}

fn img_base_dir() -> PathBuf {
    env_path(&["LOCALBOORU_IMAGES_DIR", "LOCALBOORU_IMG_DIR"])
        .unwrap_or_else(|| user_dir("Pictures"))
}

fn vid_base_dir() -> PathBuf {
    env_path(&[
        "LOCALBOORU_VIDEOS_DIR",
        "LOCALBOORU_VIDEO_DIR",
        "LOCALBOORU_VID_DIR",
    ])
    .unwrap_or_else(|| user_dir("Videos"))
}

fn aud_base_dir() -> PathBuf {
    env_path(&["LOCALBOORU_AUDIO_DIR", "LOCALBOORU_AUD_DIR"])
        .unwrap_or_else(|| user_dir("Music"))
}

fn picasa_viewer() -> Option<String> {
    std::env::var("LOCALBOORU_PICASA_VIEWER")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn open_with_external_viewer(path: &Path) {
    if let Some(viewer) = picasa_viewer() {
        let _ = Command::new(viewer).arg(path).spawn();
    } else {
        let _ = Command::new("cmd")
            .args(["/C", "start", "", &path.to_string_lossy()])
            .spawn();
    }
}
const PAGE_SIZE: usize = 60;
const AUDIO_PAGE_SIZE: usize = 150;
const THUMB_MAX: u32 = 240;

fn exe_dir() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    })
}

fn vid_thumb_dir() -> PathBuf {
    exe_dir().join("video_thumbs")
}

fn img_thumb_dir() -> PathBuf {
    exe_dir().join("img_thumbs")
}

fn aud_thumb_dir() -> PathBuf {
    exe_dir().join("audio_thumbs")
}

fn db_path() -> PathBuf {
    env_path(&["LOCALBOORU_DB"]).unwrap_or_else(|| exe_dir().join("booru.db"))
}

fn auto_enrich_script() -> PathBuf {
    exe_dir().join("auto_enrich.py")
}

fn window_state_path() -> PathBuf {
    exe_dir().join("window_state.txt")
}

fn theme_state_path() -> PathBuf {
    exe_dir().join("theme.txt")
}

#[derive(Clone, Debug, Deserialize)]
struct TagItem {
    name: String,
    kind: String,
    cnt: i64,
}

#[derive(Clone, Debug, Deserialize)]
struct ImageItem {
    id: i64,
    rel_path: String,
    media_type: String,
    #[allow(dead_code)]
    section_group: i64,
    thumb_rel: String,
    duration_sec: f64,
    category: String,
    creator: String,
    rating: String,
    title: String,
    subtype: String,
    season: String,
    episode: String,
    ocr_text: String,
    tags_str: String,
    #[serde(default)]
    favorite: i64,
    #[serde(default = "default_ep_cnt")]
    episode_count: i64,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: String,
    #[serde(default)]
    bitrate_kbps: i64,
    #[serde(default)]
    audio_codec: String,
    #[serde(default)]
    view_count: i64,
}

fn default_ep_cnt() -> i64 {
    1
}

impl ImageItem {
    fn actual_path(&self) -> PathBuf {
        match self.media_type.as_str() {
            "video" => vid_base_dir().join(&self.rel_path),
            "audio" => aud_base_dir().join(&self.rel_path),
            _ => img_base_dir().join(&self.rel_path),
        }
    }

    fn preview_path(&self) -> PathBuf {
        if self.media_type == "video" && !self.thumb_rel.is_empty() {
            vid_thumb_dir().join(&self.thumb_rel)
        } else if self.media_type == "audio" {
            if !self.thumb_rel.is_empty() {
                aud_thumb_dir().join(&self.thumb_rel)
            } else {
                PathBuf::new()
            }
        } else {
            self.actual_path()
        }
    }

    fn display_title(&self) -> String {
        if !self.title.is_empty() {
            self.title.clone()
        } else {
            Path::new(&self.rel_path)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&self.rel_path)
                .to_string()
        }
    }

    fn thumb_source(&self, remote_url: &Option<String>) -> String {
        if let Some(base) = remote_url {
            format!("{}/thumb/{}", base.trim_end_matches('/'), self.id)
        } else {
            self.preview_path().to_string_lossy().to_string()
        }
    }

    fn media_source(&self, remote_url: &Option<String>) -> String {
        if let Some(base) = remote_url {
            format!("{}/media/{}", base.trim_end_matches('/'), self.id)
        } else {
            self.actual_path().to_string_lossy().to_string()
        }
    }
}

#[derive(Deserialize)]
struct SearchApiResp {
    total: usize,
    items: Vec<ImageItem>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct FileMetaInfo {
    file_size: u64,
    width: u32,
    height: u32,
    #[serde(default)]
    pos_sec: f64,
}

#[derive(Deserialize)]
struct RescanResp {
    added: usize,
    removed: usize,
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn fts_query_for_token(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if cleaned.chars().count() < 2 {
        return None;
    }
    Some(format!("\"{}\"*", cleaned.replace('"', "")))
}

fn format_bytes(b: u64) -> String {
    if b >= 1_073_741_824 {
        format!("{:.2} ГБ", b as f64 / 1_073_741_824.0)
    } else if b >= 1_048_576 {
        format!("{:.1} МБ", b as f64 / 1_048_576.0)
    } else if b >= 1024 {
        format!("{:.0} КБ", b as f64 / 1024.0)
    } else {
        format!("{} Б", b)
    }
}

fn format_bitrate(bps: f64) -> String {
    if bps >= 1_000_000.0 {
        format!("{:.2} Мбит/с", bps / 1_000_000.0)
    } else if bps >= 1_000.0 {
        format!("{:.0} Кбит/с", bps / 1_000.0)
    } else {
        format!("{:.0} бит/с", bps)
    }
}

fn meaningful_filename(rel_path: &str) -> Option<String> {
    let fname = Path::new(rel_path).file_stem()?.to_str()?.trim();
    if fname.chars().count() < 4 {
        return None;
    }
    let low = fname.to_lowercase();
    // Skip camera/telegram/generic dump names and auto-tagged WD14 filenames
    for pref in [
        "img_", "vid_", "photo_", "video_", "screenshot", "bandicam", "obs_", "desktop ",
        "animation", "document_", "file_", "1girl_", "1boy_", "2girls_", "solo_", "no_humans_",
        "multiple_girls_", "monochrome_", "comic_",
    ] {
        if low.starts_with(pref) {
            return None;
        }
    }
    // Skip pure digits / punctuation / "(14)" / "12345_p0"
    let alpha_cnt = fname.chars().filter(|c| c.is_alphabetic()).count();
    if alpha_cnt < 3 {
        return None;
    }
    // Skip hex hashes (MD5/SHA/UUIDs like 07a23d5cbc5b368b...)
    let alnum: String = fname.chars().filter(|c| c.is_alphanumeric()).collect();
    if alnum.len() >= 12 && alnum.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    // Skip underscore-only auto-tag lists (e.g. >= 4 underscores and no spaces)
    if !fname.contains(' ') && fname.matches('_').count() >= 4 {
        return None;
    }
    Some(fname.to_string())
}

fn find_ffmpeg_tool(exe_name: &str) -> String {
    if let Some(dir) = env_path(&["LOCALBOORU_FFMPEG_DIR"]) {
        for cand in [dir.join(exe_name), dir.join("bin").join(exe_name)] {
            if cand.exists() {
                return cand.to_string_lossy().to_string();
            }
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        let base = Path::new(&local).join("ffmpeg");
        if let Ok(entries) = fs::read_dir(&base) {
            for e in entries.flatten() {
                let cand = e.path().join("bin").join(exe_name);
                if cand.exists() {
                    return cand.to_string_lossy().to_string();
                }
            }
        }
    }
    let sibling = exe_dir().join(exe_name);
    if sibling.exists() {
        return sibling.to_string_lossy().to_string();
    }
    exe_name.to_string()
}

fn is_video_ext(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.ends_with(".mp4")
        || low.ends_with(".mkv")
        || low.ends_with(".avi")
        || low.ends_with(".webm")
        || low.ends_with(".mov")
        || low.ends_with(".m4v")
}

fn is_audio_ext(path: &str) -> bool {
    let low = path.to_ascii_lowercase();
    low.ends_with(".mp3")
        || low.ends_with(".flac")
        || low.ends_with(".opus")
        || low.ends_with(".wav")
        || low.ends_with(".aac")
        || low.ends_with(".m4a")
        || low.ends_with(".ogg")
        || low.ends_with(".3gpp")
        || low.ends_with(".amr")
        || low.ends_with(".wma")
}

fn format_duration(sec: f64) -> String {
    let total = sec.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

fn close_icon_button(ui: &mut egui::Ui, size: Vec2, tip: &str) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let visuals = ui.style().interact(&resp);
    let p = ui.painter();
    p.rect(rect, visuals.rounding, visuals.bg_fill, visuals.bg_stroke);
    let c = rect.center();
    let d = (size.x.min(size.y) * 0.17).clamp(3.2, 4.6);
    let stroke = Stroke::new(1.5_f32, visuals.fg_stroke.color);
    p.line_segment([egui::pos2(c.x - d, c.y - d), egui::pos2(c.x + d, c.y + d)], stroke);
    p.line_segment([egui::pos2(c.x + d, c.y - d), egui::pos2(c.x - d, c.y + d)], stroke);
    if !tip.is_empty() {
        resp.on_hover_text(tip)
    } else {
        resp
    }
}

/// Fixed-width clipped sidebar item row with right-aligned count (prevents SidePanel blowout / black void!).
fn sidebar_count_row(
    ui: &mut egui::Ui,
    row_w: f32,
    label: &str,
    count: Option<i64>,
    selected: bool,
    color: Color32,
) -> egui::Response {
    let w = row_w.max(60.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 22.0), egui::Sense::click());
    let hovered = resp.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let p = ui.painter();
    if selected {
        p.rect_filled(rect, 5.0, Color32::from_rgb(45, 76, 136));
        p.rect_stroke(rect, 5.0, Stroke::new(1.0_f32, Color32::from_rgb(137, 180, 250)));
    } else if hovered {
        p.rect_filled(rect, 5.0, Color32::from_rgb(35, 38, 56));
    }
    let cy = rect.center().y;
    let cnt_reserve = if count.is_some() { 40.0 } else { 8.0 };
    let text_rect = egui::Rect::from_min_max(
        egui::pos2(rect.left() + 6.0, rect.top()),
        egui::pos2((rect.right() - cnt_reserve).max(rect.left() + 20.0), rect.bottom()),
    );
    let fg = if selected { Color32::WHITE } else { color };
    let gal = p.layout_no_wrap(label.to_string(), egui::FontId::proportional(13.0), fg);
    let clipped = gal.size().x > text_rect.width();
    p.with_clip_rect(text_rect).galley(
        egui::pos2(text_rect.left(), cy - gal.size().y * 0.5),
        gal,
        Color32::WHITE,
    );
    if let Some(cnt) = count {
        let ccol = if selected {
            Color32::from_rgb(220, 232, 255)
        } else {
            Color32::from_rgb(127, 132, 156)
        };
        let cgal = p.layout_no_wrap(format!("{}", cnt), egui::FontId::proportional(11.0), ccol);
        p.galley(
            egui::pos2(rect.right() - cgal.size().x - 6.0, cy - cgal.size().y * 0.5),
            cgal,
            Color32::WHITE,
        );
    }
    if clipped {
        resp.on_hover_text(label)
    } else {
        resp
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagTab {
    All,
    Tags,
    Creators,
    Categories,
    Ratings,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SectionFilter {
    All,
    Other,
    Movies,
    Memes,
    Asmr,
    Audio,
    Adult,
}

impl SectionFilter {
    fn group_id(self) -> i64 {
        match self {
            SectionFilter::All => 0,
            SectionFilter::Adult => 1,
            SectionFilter::Memes => 2,
            SectionFilter::Other => 3,
            SectionFilter::Asmr => 4,
            SectionFilter::Movies => 5,
            SectionFilter::Audio => 6,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MiniDockEdge {
    Floating,
    Top,
    Left,
    Right,
}

impl MiniDockEdge {
    fn label(&self) -> &'static str {
        match self {
            MiniDockEdge::Floating => "Свободное окно",
            MiniDockEdge::Top => "Верхний край",
            MiniDockEdge::Left => "Левый край",
            MiniDockEdge::Right => "Правый край",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MediaFilter {
    All,
    ImagesOnly,
    VideosOnly,
    AudioOnly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortMode {
    Default,
    Random,
    Duration,
    Favorites,
    Newest,
    Unviewed,
}

impl SortMode {
    fn as_param(self) -> &'static str {
        match self {
            SortMode::Default => "default",
            SortMode::Random => "random",
            SortMode::Duration => "duration",
            SortMode::Favorites => "favorites",
            SortMode::Newest => "newest",
            SortMode::Unviewed => "unviewed",
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortMode::Default => "По умолчанию",
            SortMode::Random => "🎲 Случайно",
            SortMode::Duration => "⏱ Длительность",
            SortMode::Favorites => "⭐ Избранное",
            SortMode::Newest => "🆕 Новые",
            SortMode::Unviewed => "👁 Непросмотр.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioViewMode {
    TrackList,
    Albums,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioSidebarTab {
    Artists,
    Albums,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AsmrSidebarTab {
    Authors,
    Tags,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RepeatMode {
    Off,
    All,
    One,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct FacetCount {
    name: String,
    cnt: i64,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AlbumFacet {
    album: String,
    artist: String,
    cnt: i64,
    thumb_id: i64,
    #[serde(default)]
    thumb_rel: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct AudioFacets {
    subtypes: Vec<FacetCount>,
    artists: Vec<FacetCount>,
    albums: Vec<AlbumFacet>,
}

struct LoadReq {
    item_id: i64,
    is_thumb: bool,
    is_video: bool,
    is_audio: bool,
    source: String,
    key: String,
    max_dim: u32,
}

struct LoadRes {
    key: String,
    frames: Vec<(ColorImage, Duration)>,
    orig_dims: Option<(u32, u32)>,
}

enum BgMsg {
    RemoteSearch {
        req_id: u64,
        append: bool,
        total: usize,
        items: Vec<ImageItem>,
    },
    RemoteSeries {
        title: String,
        episodes: Vec<ImageItem>,
    },
    RemoteAudioFacets(AudioFacets),
    RemoteContinue(Vec<ImageItem>),
    ItemMeta {
        item_id: i64,
        meta: FileMetaInfo,
    },
    RescanDone {
        added: usize,
        removed: usize,
    },
    EnrichProgress {
        text: String,
        frac: Option<f32>,
    },
    EnrichDone {
        ok: bool,
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NavSnapshot {
    section_filter: SectionFilter,
    media_filter: MediaFilter,
    sort_mode: SortMode,
    subtype_filter: String,
    group_series: bool,
    audio_subcat: String,
    audio_artist_filter: String,
    audio_album_filter: String,
    audio_view: AudioViewMode,
    asmr_author_filter: String,
    asmr_subcat: String,
    search_input: String,
    selected_item_id: Option<i64>,
}

struct LocalBooruApp {
    conn: Option<Connection>,
    remote_url: Option<String>,
    all_tags: Vec<TagItem>,
    exact_tag_set: HashSet<String>,
    tag_tab: TagTab,
    tag_filter: String,

    section_filter: SectionFilter,
    media_filter: MediaFilter,
    sort_mode: SortMode,
    subtype_filter: String,
    group_series: bool,
    search_input: String,
    active_query: String,
    where_sql_cache: String,
    params_cache: Vec<rusqlite::types::Value>,
    total_count: usize,
    results: Vec<ImageItem>,
    search_req_id: u64,
    remote_loading: bool,

    tx_req: Sender<LoadReq>,
    rx_res: Receiver<LoadRes>,
    tx_bg: Sender<BgMsg>,
    rx_bg: Receiver<BgMsg>,
    textures: HashMap<String, Option<TextureHandle>>,
    lru_keys: VecDeque<String>,
    pending_keys: HashSet<String>,
    full_cache: HashMap<String, Vec<(TextureHandle, Duration)>>,
    full_lru: VecDeque<String>,
    grid_card_target: f32,
    hud_toast: Option<(String, Instant)>,
    nav_back: Vec<NavSnapshot>,
    nav_forward: Vec<NavSnapshot>,
    pending_restore_item_id: Option<i64>,

    selected_idx: Option<usize>,
    selected_meta: Option<(i64, FileMetaInfo)>,
    full_tex_key: Option<String>,
    full_frames: Vec<(TextureHandle, Duration)>,
    gif_frame_idx: usize,
    gif_last_tick: Instant,
    zoom: f32,
    pan: Vec2,
    is_fullscreen: bool,
    was_maximized: bool,
    restore_rect: Option<egui::Rect>,
    show_autocomplete: bool,
    ac_selected_idx: usize,
    last_wheel_nav: Instant,
    last_mouse_activity: Instant,
    prev_pointer_pos: Option<egui::Pos2>,
    mpv: MpvPlayer,
    audio_mpv: MpvAudioPlayer,
    tray: WinTrayHandle,
    hidden_to_tray: bool,
    show_mini_player: bool,
    mini_noactivate_applied: bool,
    mini_dock_edge: MiniDockEdge,
    mini_collapsed: bool,
    mini_hover_expand: bool,
    mini_hover_left_at: Option<Instant>,
    mini_last_geom: (i32, i32, i32, i32),
    theme_choice: ThemeChoice,
    custom_themes: Vec<CustomTheme>,
    theme_import_rx: Option<Receiver<Result<String, String>>>,
    show_audio_drawer: bool,
    auto_mini_outside_audio: bool,
    audio_queue: Vec<ImageItem>,
    audio_queue_idx: Option<usize>,
    audio_shuffle: bool,
    audio_repeat: RepeatMode,
    show_audio_queue: bool,
    last_audio_history_save: Instant,
    audio_view: AudioViewMode,
    audio_group_by_artist: bool,
    collapsed_audio_groups: HashSet<String>,
    audio_sidebar_tab: AudioSidebarTab,
    audio_subcat: String,
    audio_artist_filter: String,
    audio_album_filter: String,
    audio_sidebar_filter: String,
    audio_facets: AudioFacets,
    asmr_authors: Vec<FacetCount>,
    asmr_author_filter: String,
    asmr_subcat: String,
    asmr_subcat_counts: (i64, i64, i64),
    asmr_sidebar_tab: AsmrSidebarTab,
    continue_items: Vec<ImageItem>,
    movie_titles: Vec<FacetCount>,
    movie_sidebar_filter: String,
    last_history_save: Instant,
    series_episodes: Vec<ImageItem>,
    selected_season: String,
    confirm_delete_idx: Option<usize>,
    pending_video_click: Option<(Instant, usize)>,
    rescan_running: bool,
    enrich_running: bool,
    enrich_label: Option<String>,
    enrich_frac: Option<f32>,
    status_msg: String,
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ImageItem> {
    Ok(ImageItem {
        id: row.get(0)?,
        rel_path: row.get(1)?,
        media_type: row.get(2)?,
        section_group: row.get(3)?,
        thumb_rel: row.get(4)?,
        duration_sec: row.get(5)?,
        category: row.get(6)?,
        creator: row.get(7)?,
        rating: row.get(8)?,
        title: row.get(9)?,
        subtype: row.get(10)?,
        season: row.get(11)?,
        episode: row.get(12)?,
        ocr_text: row.get(13)?,
        tags_str: row.get(14)?,
        favorite: row.get(15).unwrap_or(0),
        episode_count: row.get(16).unwrap_or(1),
        artist: row.get(17).unwrap_or_default(),
        album: row.get(18).unwrap_or_default(),
        bitrate_kbps: row.get(19).unwrap_or(0),
        audio_codec: row.get(20).unwrap_or_default(),
        view_count: row.get(21).unwrap_or(0),
    })
}

impl LocalBooruApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_dark_style_and_fonts(&cc.egui_ctx);
        let _ = fs::create_dir_all(img_thumb_dir());
        let _ = fs::create_dir_all(aud_thumb_dir());

        let arg_remote = std::env::args().skip_while(|a| a != "--remote").nth(1);
        let env_remote = std::env::var("LOCALBOORU_REMOTE_URL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let file_remote = fs::read_to_string(exe_dir().join("remote.txt"))
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let remote_url = arg_remote.or(env_remote).or(file_remote);

        let mut conn: Option<Connection> = None;
        let mut all_tags = Vec::new();
        let mut exact_tag_set = HashSet::new();
        let mut startup_error = String::new();

        if let Some(ref base_url) = remote_url {
            let tags_url = format!("{}/api/tags", base_url.trim_end_matches('/'));
            if let Ok(resp) = ureq::get(&tags_url).timeout(Duration::from_secs(5)).call() {
                if let Ok(tags) = resp.into_json::<Vec<TagItem>>() {
                    for t in tags {
                        exact_tag_set.insert(t.name.clone());
                        all_tags.push(t);
                    }
                }
            }
        } else {
            match Connection::open(db_path()) {
                Ok(db) => {
                    let _ = db.busy_timeout(Duration::from_millis(3000));
                    let _ = db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
                    if let Ok(mut stmt) = db.prepare("SELECT name, kind, cnt FROM tags ORDER BY cnt DESC") {
                        if let Ok(rows) = stmt.query_map([], |row| {
                            Ok(TagItem {
                                name: row.get(0)?,
                                kind: row.get(1)?,
                                cnt: row.get(2)?,
                            })
                        }) {
                            for r in rows.flatten() {
                                exact_tag_set.insert(r.name.clone());
                                all_tags.push(r);
                            }
                        }
                    }
                    conn = Some(db);
                }
                Err(e) => {
                    startup_error = format!("Не удалось открыть базу: {}", e);
                }
            }
        }

        let (tx_req, rx_req) = unbounded::<LoadReq>();
        let (tx_res, rx_res) = unbounded::<LoadRes>();
        let (tx_bg, rx_bg) = unbounded::<BgMsg>();
        let ctx_clone = cc.egui_ctx.clone();
        let is_local = remote_url.is_none();

        for _ in 0..6 {
            let rx = rx_req.clone();
            let tx = tx_res.clone();
            let ctx = ctx_clone.clone();
            thread::spawn(move || {
                while let Ok(req) = rx.recv() {
                    let (frames, orig_dims) = load_frames(&req, is_local);
                    let _ = tx.send(LoadRes {
                        key: req.key,
                        frames,
                        orig_dims,
                    });
                    ctx.request_repaint();
                }
            });
        }

        let saved_win = fs::read_to_string(window_state_path()).unwrap_or_else(|_| "maximized".to_string());
        let saved_win = saved_win.trim();
        let is_fullscreen = saved_win == "fullscreen";
        let was_maximized = saved_win == "maximized";
        if is_fullscreen {
            apply_fullscreen(&cc.egui_ctx, true, was_maximized, None);
        } else if was_maximized {
            cc.egui_ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        }

        let custom_themes = load_custom_themes();
        let saved_theme = fs::read_to_string(theme_state_path())
            .map(|s| ThemeChoice::from_key(&s))
            .unwrap_or(ThemeChoice::Builtin(ThemeId::Catppuccin));
        resolve_palette(&saved_theme, &custom_themes).apply_to_ctx(&cc.egui_ctx);

        let mpv = MpvPlayer::new(&cc.egui_ctx);
        let audio_mpv = MpvAudioPlayer::new();
        let tray = WinTrayHandle::start(cc.egui_ctx.clone());
        let mut app = Self {
            conn,
            remote_url,
            all_tags,
            exact_tag_set,
            tag_tab: TagTab::All,
            tag_filter: String::new(),
            section_filter: SectionFilter::Other,
            media_filter: MediaFilter::All,
            sort_mode: SortMode::Default,
            subtype_filter: String::new(),
            group_series: true,
            search_input: String::new(),
            active_query: String::new(),
            where_sql_cache: String::new(),
            params_cache: Vec::new(),
            total_count: 0,
            results: Vec::new(),
            search_req_id: 0,
            remote_loading: false,
            tx_req,
            rx_res,
            tx_bg,
            rx_bg,
            textures: HashMap::new(),
            lru_keys: VecDeque::new(),
            pending_keys: HashSet::new(),
            full_cache: HashMap::new(),
            full_lru: VecDeque::new(),
            grid_card_target: 215.0,
            hud_toast: None,
            nav_back: Vec::new(),
            nav_forward: Vec::new(),
            pending_restore_item_id: None,
            selected_idx: None,
            selected_meta: None,
            full_tex_key: None,
            full_frames: Vec::new(),
            gif_frame_idx: 0,
            gif_last_tick: Instant::now(),
            zoom: 1.0,
            pan: Vec2::ZERO,
            is_fullscreen,
            was_maximized,
            restore_rect: None,
            show_autocomplete: false,
            ac_selected_idx: 0,
            last_wheel_nav: Instant::now(),
            last_mouse_activity: Instant::now(),
            prev_pointer_pos: None,
            mpv,
            audio_mpv,
            tray,
            hidden_to_tray: false,
            show_mini_player: false,
            mini_noactivate_applied: false,
            mini_dock_edge: MiniDockEdge::Floating,
            mini_collapsed: false,
            mini_hover_expand: false,
            mini_hover_left_at: None,
            mini_last_geom: (0, 0, 0, 0),
            theme_choice: saved_theme,
            custom_themes,
            theme_import_rx: None,
            show_audio_drawer: false,
            auto_mini_outside_audio: false,
            audio_queue: Vec::new(),
            audio_queue_idx: None,
            audio_shuffle: false,
            audio_repeat: RepeatMode::All,
            show_audio_queue: false,
            last_audio_history_save: Instant::now(),
            audio_view: AudioViewMode::TrackList,
            audio_group_by_artist: true,
            collapsed_audio_groups: HashSet::new(),
            audio_sidebar_tab: AudioSidebarTab::Artists,
            audio_subcat: String::new(),
            audio_artist_filter: String::new(),
            audio_album_filter: String::new(),
            audio_sidebar_filter: String::new(),
            audio_facets: AudioFacets::default(),
            asmr_authors: Vec::new(),
            asmr_author_filter: String::new(),
            asmr_subcat: String::new(),
            asmr_subcat_counts: (0, 0, 0),
            asmr_sidebar_tab: AsmrSidebarTab::Authors,
            continue_items: Vec::new(),
            movie_titles: Vec::new(),
            movie_sidebar_filter: String::new(),
            last_history_save: Instant::now(),
            series_episodes: Vec::new(),
            selected_season: String::new(),
            confirm_delete_idx: None,
            pending_video_click: None,
            rescan_running: false,
            enrich_running: false,
            enrich_label: None,
            enrich_frac: None,
            status_msg: startup_error,
        };
        app.refresh_audio_facets(&cc.egui_ctx);
        app.refresh_asmr_authors();
        app.refresh_continue_items(&cc.egui_ctx);
        app.run_search(&cc.egui_ctx);
        app
    }

    fn save_current_watch_pos(&mut self) {
        if !self.mpv.active || self.mpv.pos_sec < 2.0 {
            return;
        }
        let Some(sel_idx) = self.selected_idx else { return };
        let Some(item) = self.results.get(sel_idx) else { return };
        let total_dur = self.mpv.duration_sec.max(item.duration_sec);
        if item.media_type != "video" || total_dur < 180.0 {
            return;
        }
        let id = item.id;
        let pos = self.mpv.pos_sec;
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/history/{}?pos={:.1}", base_url.trim_end_matches('/'), id, pos);
            thread::spawn(move || {
                let _ = ureq::post(&url).timeout(Duration::from_secs(4)).call();
            });
        } else if let Some(ref conn) = self.conn {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
            let _ = conn.execute(
                "INSERT INTO watch_history(image_id, pos_sec, updated_at) VALUES(?, ?, ?) \
                 ON CONFLICT(image_id) DO UPDATE SET pos_sec = excluded.pos_sec, updated_at = excluded.updated_at",
                rusqlite::params![id, pos, now],
            );
        }
    }

    fn save_current_audio_pos(&mut self) {
        if !self.audio_mpv.active || self.audio_mpv.pos_sec < 3.0 {
            return;
        }
        let Some(qidx) = self.audio_queue_idx else { return };
        let Some(item) = self.audio_queue.get(qidx) else { return };
        let total_dur = self.audio_mpv.duration_sec.max(item.duration_sec);
        if total_dur < 180.0 {
            return;
        }
        let id = item.id;
        let pos = self.audio_mpv.pos_sec;
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/history/{}?pos={:.1}", base_url.trim_end_matches('/'), id, pos);
            thread::spawn(move || {
                let _ = ureq::post(&url).timeout(Duration::from_secs(4)).call();
            });
        } else if let Some(ref conn) = self.conn {
            let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
            let _ = conn.execute(
                "INSERT INTO watch_history(image_id, pos_sec, updated_at) VALUES(?, ?, ?) \
                 ON CONFLICT(image_id) DO UPDATE SET pos_sec = excluded.pos_sec, updated_at = excluded.updated_at",
                rusqlite::params![id, pos, now],
            );
        }
    }

    fn increment_view_count(&mut self, item_id: i64) {
        if let Some(it) = self.results.iter_mut().find(|r| r.id == item_id) {
            it.view_count += 1;
        }
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/view/{}", base_url.trim_end_matches('/'), item_id);
            thread::spawn(move || {
                let _ = ureq::post(&url).timeout(Duration::from_secs(3)).call();
            });
        } else if let Some(ref conn) = self.conn {
            let _ = conn.execute("UPDATE images SET view_count = view_count + 1 WHERE id = ?", [item_id]);
        }
    }

    fn refresh_audio_facets(&mut self, ctx: &egui::Context) {
        if let Some(ref base_url) = self.remote_url {
            let url = format!(
                "{}/api/audio_facets?subtype={}",
                base_url.trim_end_matches('/'),
                url_encode(&self.audio_subcat)
            );
            let tx = self.tx_bg.clone();
            let ctx_c = ctx.clone();
            thread::spawn(move || {
                if let Ok(resp) = ureq::get(&url).timeout(Duration::from_secs(6)).call() {
                    if let Ok(facets) = resp.into_json::<AudioFacets>() {
                        let _ = tx.send(BgMsg::RemoteAudioFacets(facets));
                        ctx_c.request_repaint();
                    }
                }
            });
            return;
        }
        let Some(ref conn) = self.conn else { return };
        let mut subtypes = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT subtype, COUNT(id) FROM images WHERE section_group = 6 AND subtype != '' GROUP BY subtype ORDER BY COUNT(id) DESC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok(FacetCount { name: r.get(0)?, cnt: r.get(1)? })) {
                for r in rows.flatten() {
                    subtypes.push(r);
                }
            }
        }

        let mut artists = Vec::new();
        let (a_sql, a_params): (&str, Vec<rusqlite::types::Value>) = if self.audio_subcat.is_empty() {
            (
                "SELECT artist, COUNT(id) FROM images WHERE section_group = 6 AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 250",
                vec![],
            )
        } else {
            (
                "SELECT artist, COUNT(id) FROM images WHERE section_group = 6 AND subtype = ? AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 250",
                vec![self.audio_subcat.clone().into()],
            )
        };
        if let Ok(mut stmt) = conn.prepare(a_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(a_params.iter()), |r| {
                Ok(FacetCount { name: r.get(0)?, cnt: r.get(1)? })
            }) {
                for r in rows.flatten() {
                    artists.push(r);
                }
            }
        }

        let mut albums = Vec::new();
        let (al_sql, al_params): (&str, Vec<rusqlite::types::Value>) = if self.audio_subcat.is_empty() {
            (
                "SELECT album, MAX(artist), COUNT(id), COALESCE(MAX(CASE WHEN thumb_rel != '' THEN id ELSE NULL END), MIN(id)), MAX(thumb_rel) \
                 FROM images WHERE section_group = 6 AND album != '' GROUP BY album ORDER BY COUNT(id) DESC LIMIT 300",
                vec![],
            )
        } else {
            (
                "SELECT album, MAX(artist), COUNT(id), COALESCE(MAX(CASE WHEN thumb_rel != '' THEN id ELSE NULL END), MIN(id)), MAX(thumb_rel) \
                 FROM images WHERE section_group = 6 AND subtype = ? AND album != '' GROUP BY album ORDER BY COUNT(id) DESC LIMIT 300",
                vec![self.audio_subcat.clone().into()],
            )
        };
        if let Ok(mut stmt) = conn.prepare(al_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(al_params.iter()), |r| {
                Ok(AlbumFacet {
                    album: r.get(0)?,
                    artist: r.get(1)?,
                    cnt: r.get(2)?,
                    thumb_id: r.get(3)?,
                    thumb_rel: r.get(4).unwrap_or_default(),
                })
            }) {
                for r in rows.flatten() {
                    albums.push(r);
                }
            }
        }
        self.audio_facets = AudioFacets { subtypes, artists, albums };
    }

    fn is_audio_player_view(&self) -> bool {
        self.section_filter == SectionFilter::Audio
            || (self.section_filter == SectionFilter::Asmr && self.media_filter == MediaFilter::AudioOnly)
    }

    fn refresh_asmr_authors(&mut self) {
        let Some(ref conn) = self.conn else { return };
        let asmr_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(id) FROM images WHERE section_group = 4 AND media_type = 'audio' AND subtype = 'ASMR'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let horny_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(id) FROM images WHERE section_group = 4 AND media_type = 'audio' AND subtype = 'Аудиохорни'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let raw_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(id) FROM images WHERE section_group = 4 AND media_type = 'audio' AND subtype = 'Исходники'",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        self.asmr_subcat_counts = (asmr_cnt, horny_cnt, raw_cnt);

        let mtype = if self.media_filter == MediaFilter::AudioOnly {
            "audio"
        } else {
            "video"
        };
        let mut out = Vec::new();
        let (sql, params): (&str, Vec<rusqlite::types::Value>) = if mtype == "audio" && !self.asmr_subcat.is_empty() {
            (
                "SELECT artist, COUNT(id) FROM images WHERE section_group = 4 AND media_type = ? AND subtype = ? AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 120",
                vec![mtype.to_string().into(), self.asmr_subcat.clone().into()],
            )
        } else if mtype == "audio" {
            (
                "SELECT artist, COUNT(id) FROM images WHERE section_group = 4 AND media_type = ? AND subtype != 'Исходники' AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 120",
                vec![mtype.to_string().into()],
            )
        } else {
            (
                "SELECT artist, COUNT(id) FROM images WHERE section_group = 4 AND media_type = ? AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 120",
                vec![mtype.to_string().into()],
            )
        };
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(params.iter()), |r| {
                Ok(FacetCount { name: r.get(0)?, cnt: r.get(1)? })
            }) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        self.asmr_authors = out;
        if !self.asmr_author_filter.is_empty()
            && !self.asmr_authors.iter().any(|a| a.name == self.asmr_author_filter)
        {
            self.asmr_author_filter.clear();
        }
    }

    fn refresh_continue_items(&mut self, ctx: &egui::Context) {
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/continue", base_url.trim_end_matches('/'));
            let tx = self.tx_bg.clone();
            let ctx_c = ctx.clone();
            thread::spawn(move || {
                if let Ok(resp) = ureq::get(&url).timeout(Duration::from_secs(5)).call() {
                    if let Ok(items) = resp.into_json::<Vec<ImageItem>>() {
                        let _ = tx.send(BgMsg::RemoteContinue(items));
                        ctx_c.request_repaint();
                    }
                }
            });
            return;
        }
        let Some(ref conn) = self.conn else { return };
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT i.id, i.rel_path, i.media_type, i.section_group, i.thumb_rel, i.duration_sec, i.category, i.creator, i.rating, i.title, i.subtype, i.season, i.episode, i.ocr_text, i.tags_str, i.favorite, 1, i.artist, i.album, i.bitrate_kbps, i.audio_codec, i.view_count \
             FROM watch_history wh JOIN images i ON i.id = wh.image_id \
             WHERE wh.pos_sec > 3 AND i.section_group = 5 ORDER BY wh.updated_at DESC LIMIT 10",
        ) {
            if let Ok(rows) = stmt.query_map([], row_to_item) {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        self.continue_items = out;

        let mut titles = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT title, COUNT(id) FROM images WHERE section_group = 5 AND title != '' GROUP BY title ORDER BY title ASC LIMIT 200",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| Ok(FacetCount { name: r.get(0)?, cnt: r.get(1)? })) {
                for r in rows.flatten() {
                    titles.push(r);
                }
            }
        }
        self.movie_titles = titles;
    }

    fn play_audio_item(&mut self, item: ImageItem, queue_source: Option<Vec<ImageItem>>) {
        self.save_current_audio_pos();
        if let Some(src_list) = queue_source {
            let filtered: Vec<ImageItem> = src_list.into_iter().filter(|x| x.media_type == "audio").collect();
            if let Some(pos) = filtered.iter().position(|x| x.id == item.id) {
                self.audio_queue = filtered;
                self.audio_queue_idx = Some(pos);
            } else {
                self.audio_queue = vec![item.clone()];
                self.audio_queue_idx = Some(0);
            }
        } else if let Some(pos) = self.audio_queue.iter().position(|x| x.id == item.id) {
            self.audio_queue_idx = Some(pos);
        } else {
            self.audio_queue = vec![item.clone()];
            self.audio_queue_idx = Some(0);
        }

        let mut resume_pos = 0.0;
        if item.duration_sec >= 180.0 {
            if let Some(ref conn) = self.conn {
                let p = conn
                    .query_row("SELECT pos_sec FROM watch_history WHERE image_id = ?", [item.id], |r| r.get::<_, f64>(0))
                    .unwrap_or(0.0);
                if p > 3.0 && p < (item.duration_sec - 5.0).max(5.0) {
                    resume_pos = p;
                }
            }
        }

        self.audio_mpv.load(item.media_source(&self.remote_url), resume_pos, item.duration_sec);
        self.last_audio_history_save = Instant::now();
        if !self.show_mini_player {
            self.show_audio_drawer = true;
        }
        self.increment_view_count(item.id);
        let disp = if !item.artist.is_empty() {
            format!("🎵 {} — {}", item.artist, item.display_title())
        } else {
            format!("🎵 {}", item.display_title())
        };
        self.show_hud(disp);
    }

    fn play_next_audio(&mut self, step: isize, auto_eof: bool) {
        if self.audio_queue.is_empty() {
            return;
        }
        let cur = self.audio_queue_idx.unwrap_or(0);
        if auto_eof && self.audio_repeat == RepeatMode::One {
            if let Some(it) = self.audio_queue.get(cur).cloned() {
                self.audio_mpv.load(it.media_source(&self.remote_url), 0.0, it.duration_sec);
            }
            return;
        }
        let len = self.audio_queue.len();
        let next_idx = if self.audio_shuffle && len > 1 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos() as usize)
                .unwrap_or(1);
            let cand = nanos % len;
            if cand == cur { (cand + 1) % len } else { cand }
        } else {
            let raw = cur as isize + step;
            if raw < 0 {
                if self.audio_repeat == RepeatMode::All || !auto_eof {
                    len - 1
                } else {
                    0
                }
            } else if (raw as usize) >= len {
                if self.audio_repeat == RepeatMode::All || !auto_eof {
                    0
                } else {
                    return;
                }
            } else {
                raw as usize
            }
        };
        if let Some(next_item) = self.audio_queue.get(next_idx).cloned() {
            self.audio_queue_idx = Some(next_idx);
            self.play_audio_item(next_item, None);
        }
    }

    fn toggle_favorite_by_id(&mut self, id: i64) {
        let mut next = 1;
        if let Some(it) = self.results.iter_mut().find(|r| r.id == id) {
            it.favorite = if it.favorite == 0 { 1 } else { 0 };
            next = it.favorite;
        } else if let Some(it) = self.audio_queue.iter_mut().find(|r| r.id == id) {
            it.favorite = if it.favorite == 0 { 1 } else { 0 };
            next = it.favorite;
        }
        if let Some(it) = self.audio_queue.iter_mut().find(|r| r.id == id) {
            it.favorite = next;
        }
        if let Some(it) = self.results.iter_mut().find(|r| r.id == id) {
            it.favorite = next;
        }
        self.show_hud(if next != 0 { "★ Добавлено в избранное" } else { "☆ Убрано из избранного" });
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/favorite/{}", base_url.trim_end_matches('/'), id);
            thread::spawn(move || {
                let _ = ureq::post(&url).timeout(Duration::from_secs(4)).call();
            });
        } else if let Some(ref conn) = self.conn {
            let _ = conn.execute("UPDATE images SET favorite = ? WHERE id = ?", rusqlite::params![next, id]);
        }
    }

    fn show_hud(&mut self, msg: impl Into<String>) {
        self.hud_toast = Some((msg.into(), Instant::now()));
    }

    fn capture_snapshot(&self) -> NavSnapshot {
        let selected_item_id = self
            .selected_idx
            .and_then(|i| self.results.get(i))
            .map(|it| it.id);
        NavSnapshot {
            section_filter: self.section_filter,
            media_filter: self.media_filter,
            sort_mode: self.sort_mode,
            subtype_filter: self.subtype_filter.clone(),
            group_series: self.group_series,
            audio_subcat: self.audio_subcat.clone(),
            audio_artist_filter: self.audio_artist_filter.clone(),
            audio_album_filter: self.audio_album_filter.clone(),
            audio_view: self.audio_view,
            asmr_author_filter: self.asmr_author_filter.clone(),
            asmr_subcat: self.asmr_subcat.clone(),
            search_input: self.active_query.clone(),
            selected_item_id,
        }
    }

    fn push_nav_snapshot(&mut self, snap: NavSnapshot) {
        if self.nav_back.last() == Some(&snap) {
            return;
        }
        self.nav_back.push(snap);
        if self.nav_back.len() > 50 {
            self.nav_back.remove(0);
        }
        self.nav_forward.clear();
    }

    fn restore_snapshot(&mut self, snap: NavSnapshot, ctx: &egui::Context) {
        self.section_filter = snap.section_filter;
        self.media_filter = snap.media_filter;
        self.sort_mode = snap.sort_mode;
        self.subtype_filter = snap.subtype_filter;
        self.group_series = snap.group_series;
        self.audio_subcat = snap.audio_subcat;
        self.audio_artist_filter = snap.audio_artist_filter;
        self.audio_album_filter = snap.audio_album_filter;
        self.audio_view = snap.audio_view;
        self.asmr_author_filter = snap.asmr_author_filter;
        self.asmr_subcat = snap.asmr_subcat;
        self.search_input = snap.search_input;
        self.pending_restore_item_id = snap.selected_item_id;
        if self.section_filter == SectionFilter::Audio {
            self.refresh_audio_facets(ctx);
        } else if self.section_filter == SectionFilter::Asmr {
            self.refresh_asmr_authors();
        }
        self.run_search(ctx);

        // In local mode results are loaded synchronously — immediately reopen the item if we were viewing one
        if self.remote_url.is_none() {
            if let Some(target_id) = self.pending_restore_item_id.take() {
                // Ограничиваем догрузку: при ошибке БД load_more не добавляет строк,
                // и без проверки прироста цикл стал бы бесконечным.
                let mut attempts = 0usize;
                while !self.results.iter().any(|r| r.id == target_id)
                    && self.results.len() < self.total_count
                    && self.results.len() < 1200
                    && attempts < 64
                {
                    let before = self.results.len();
                    self.load_more(ctx);
                    attempts += 1;
                    if self.results.len() == before {
                        break;
                    }
                }
                if let Some(pos) = self.results.iter().position(|r| r.id == target_id) {
                    self.select_item(pos, ctx);
                }
            }
        }
    }

    fn navigate_back(&mut self, ctx: &egui::Context) {
        let Some(prev) = self.nav_back.pop() else { return };
        let cur = self.capture_snapshot();
        self.nav_forward.push(cur);
        self.restore_snapshot(prev, ctx);
        self.show_hud("◀ Назад");
    }

    fn navigate_forward(&mut self, ctx: &egui::Context) {
        let Some(next) = self.nav_forward.pop() else { return };
        let cur = self.capture_snapshot();
        self.nav_back.push(cur);
        self.restore_snapshot(next, ctx);
        self.show_hud("▶ Вперёд");
    }

    fn toggle_favorite(&mut self, idx: usize) {
        let Some(item) = self.results.get_mut(idx) else { return };
        let id = item.id;
        let next = if item.favorite == 0 { 1 } else { 0 };
        item.favorite = next;
        self.show_hud(if next != 0 { "★ Добавлено в избранное" } else { "☆ Убрано из избранного" });
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/favorite/{}", base_url.trim_end_matches('/'), id);
            thread::spawn(move || {
                let _ = ureq::post(&url).timeout(Duration::from_secs(4)).call();
            });
        } else if let Some(ref conn) = self.conn {
            let _ = conn.execute("UPDATE images SET favorite = ? WHERE id = ?", rusqlite::params![next, id]);
        }
    }

    fn trigger_rescan(&mut self, ctx: &egui::Context) {
        if self.rescan_running || self.enrich_running {
            return;
        }
        self.rescan_running = true;
        self.status_msg = "🔄 Сканирую библиотеку...".to_string();
        let tx = self.tx_bg.clone();
        let ctx_c = ctx.clone();
        if let Some(ref base_url) = self.remote_url {
            let url = format!("{}/api/rescan", base_url.trim_end_matches('/'));
            thread::spawn(move || {
                let (added, removed) = ureq::post(&url)
                    .timeout(Duration::from_secs(60))
                    .call()
                    .ok()
                    .and_then(|r| r.into_json::<RescanResp>().ok())
                    .map(|r| (r.added, r.removed))
                    .unwrap_or((0, 0));
                let _ = tx.send(BgMsg::RescanDone { added, removed });
                ctx_c.request_repaint();
            });
        } else {
            thread::spawn(move || {
                let (added, removed) = rescan_local_library();
                let _ = tx.send(BgMsg::RescanDone { added, removed });
                ctx_c.request_repaint();
            });
        }
    }

    /// Тихая фоновая доиндексация новых файлов: auto_enrich.py заполняет
    /// пустые tags_str (WD-ViT), ocr_text (WinRT OCR) и duration_sec/bitrate/codec
    /// (ffprobe). Скрипт пишет JSON-строки прогресса в stdout; здесь мы только
    /// читаем их и показываем полоску в top-bar. Файлы пользователя не трогаются.
    fn trigger_enrich(&mut self, ctx: &egui::Context) {
        if self.enrich_running || self.rescan_running {
            return;
        }
        if self.remote_url.is_some() {
            self.show_hud("Доиндексация доступна только в локальном режиме");
            return;
        }
        let script_path = auto_enrich_script();
        if !script_path.exists() {
            let msg = format!("auto_enrich.py не найден: {}", script_path.display());
            self.status_msg = msg.clone();
            self.show_hud(msg);
            return;
        }
        let script = script_path;

        let mut py_candidates: Vec<String> = Vec::new();
        if let Ok(p) = std::env::var("LOCALBOORU_PYTHON") {
            if !p.trim().is_empty() {
                py_candidates.push(p);
            }
        }
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let cand = Path::new(&local).join(r"Programs\Python\Python312\python.exe");
            if cand.exists() {
                py_candidates.push(cand.to_string_lossy().into_owned());
            }
        }
        py_candidates.push("python".to_string());

        self.enrich_running = true;
        self.enrich_label = Some("Индексация: запуск…".to_string());
        self.enrich_frac = None;

        let tx = self.tx_bg.clone();
        let ctx_c = ctx.clone();
        thread::spawn(move || {
            use std::io::{BufRead, BufReader};
            use std::os::windows::process::CommandExt;
            use std::process::Stdio;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;

            let mut child_opt: Option<std::process::Child> = None;
            let mut last_err = String::new();
            for py in &py_candidates {
                match Command::new(py)
                    .arg(&script)
                    .creation_flags(CREATE_NO_WINDOW)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                {
                    Ok(child) => {
                        child_opt = Some(child);
                        break;
                    }
                    Err(e) => {
                        last_err = format!("{}: {}", py, e);
                    }
                }
            }
            let Some(mut child) = child_opt else {
                let _ = tx.send(BgMsg::EnrichDone {
                    ok: false,
                    message: format!("Не удалось запустить Python для доиндексации ({})", last_err),
                });
                ctx_c.request_repaint();
                return;
            };

            // stderr читаем отдельным потоком, чтобы stdout не блокировался
            let err_handle = child.stderr.take().map(|se| {
                thread::spawn(move || {
                    let mut reader = BufReader::new(se);
                    let mut acc = String::new();
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                acc.push_str(&line);
                                if acc.len() > 4000 {
                                    let mut cut = acc.len() - 2000;
                                    while cut < acc.len() && !acc.is_char_boundary(cut) {
                                        cut += 1;
                                    }
                                    acc = acc[cut..].to_string();
                                }
                            }
                        }
                    }
                    acc
                })
            });

            let stdout = child.stdout.take().expect("stdout piped");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            let mut summary: Option<serde_json::Value> = None;
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
                            continue;
                        };
                        match v.get("kind").and_then(|k| k.as_str()) {
                            Some("progress") => {
                                let stage = v.get("stage").and_then(|s| s.as_str()).unwrap_or("");
                                let done = v.get("done").and_then(|d| d.as_u64()).unwrap_or(0);
                                let total = v.get("total").and_then(|d| d.as_u64()).unwrap_or(0);
                                let ru = match stage {
                                    "tags" => "теги",
                                    "ocr" => "OCR",
                                    "meta" => "метаданные",
                                    _ => "индексация",
                                };
                                let text = format!("Индексация: {} {}/{}", ru, done, total);
                                let frac = if total > 0 {
                                    Some((done as f32 / total as f32).clamp(0.0, 1.0))
                                } else {
                                    None
                                };
                                let _ = tx.send(BgMsg::EnrichProgress { text, frac });
                                ctx_c.request_repaint();
                            }
                            Some("done") => {
                                summary = Some(v);
                            }
                            _ => {}
                        }
                    }
                }
            }

            let (exit_ok, code_str) = match child.wait() {
                Ok(s) => (s.success(), s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".into())),
                Err(e) => (false, format!("wait: {}", e)),
            };
            let err_tail = err_handle.and_then(|h| h.join().ok()).unwrap_or_default();
            let mut snippet = err_tail.trim().replace('\n', " ");
            if snippet.len() > 300 {
                let mut cut = snippet.len() - 300;
                while cut < snippet.len() && !snippet.is_char_boundary(cut) {
                    cut += 1;
                }
                snippet = snippet[cut..].to_string();
            }
            let err_note = if snippet.is_empty() {
                String::new()
            } else {
                format!(" ({})", snippet)
            };

            let (ok, message) = match &summary {
                Some(v) if exit_ok && v.get("ok").and_then(|x| x.as_bool()).unwrap_or(true) => {
                    let tags = v.get("tags_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    let ocr = v.get("ocr_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    let meta = v.get("meta_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    (
                        true,
                        format!(
                            "Индексация завершена: теги +{}, OCR +{}, метаданные +{}",
                            tags, ocr, meta
                        ),
                    )
                }
                Some(v) => {
                    let tags = v.get("tags_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    let ocr = v.get("ocr_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    let meta = v.get("meta_updated").and_then(|x| x.as_u64()).unwrap_or(0);
                    (
                        false,
                        format!(
                            "Индексация завершена с ошибками (код {}): теги +{}, OCR +{}, метаданные +{}{}",
                            code_str, tags, ocr, meta, err_note
                        ),
                    )
                }
                None => (
                    false,
                    format!("Индексация не завершилась (код {}){}", code_str, err_note),
                ),
            };
            let _ = tx.send(BgMsg::EnrichDone { ok, message });
            ctx_c.request_repaint();
        });
    }

    fn reload_local_tags(&mut self) {
        let Some(ref conn) = self.conn else { return };
        let mut tags = Vec::new();
        let mut set = HashSet::new();
        let mut ok = false;
        if let Ok(mut stmt) = conn.prepare("SELECT name, kind, cnt FROM tags ORDER BY cnt DESC") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok(TagItem {
                    name: row.get(0)?,
                    kind: row.get(1)?,
                    cnt: row.get(2)?,
                })
            }) {
                ok = true;
                for r in rows.flatten() {
                    set.insert(r.name.clone());
                    tags.push(r);
                }
            }
        }
        if ok {
            self.all_tags = tags;
            self.exact_tag_set = set;
        }
    }

    fn run_search(&mut self, ctx: &egui::Context) {
        self.save_current_watch_pos();
        self.active_query = self.search_input.trim().to_string();
        self.selected_idx = None;
        self.selected_meta = None;
        self.confirm_delete_idx = None;
        self.pending_video_click = None;
        self.mpv.stop();
        self.full_frames.clear();
        self.full_tex_key = None;
        self.search_req_id += 1;

        if self.remote_url.is_some() {
            self.total_count = 0;
            self.results.clear();
            self.remote_loading = false;
            self.load_more(ctx);
            return;
        }

        let Some(ref conn) = self.conn else { return };
        let mut where_clauses = Vec::new();
        let mut params: Vec<rusqlite::types::Value> = Vec::new();

        let sec_id = self.section_filter.group_id();
        if sec_id > 0 {
            where_clauses.push("section_group = ?".to_string());
            params.push(sec_id.into());
        }
        match self.media_filter {
            MediaFilter::All => {}
            MediaFilter::ImagesOnly => where_clauses.push("media_type = 'image'".to_string()),
            MediaFilter::VideosOnly => where_clauses.push("media_type = 'video'".to_string()),
            MediaFilter::AudioOnly => where_clauses.push("media_type = 'audio'".to_string()),
        }
        if self.section_filter == SectionFilter::Movies && !self.subtype_filter.is_empty() {
            where_clauses.push("subtype = ?".to_string());
            params.push(self.subtype_filter.clone().into());
        }
        if self.section_filter == SectionFilter::Audio {
            if !self.audio_subcat.is_empty() {
                where_clauses.push("subtype = ?".to_string());
                params.push(self.audio_subcat.clone().into());
            }
            if !self.audio_artist_filter.is_empty() {
                where_clauses.push("artist = ?".to_string());
                params.push(self.audio_artist_filter.clone().into());
            }
            if !self.audio_album_filter.is_empty() {
                where_clauses.push("album = ?".to_string());
                params.push(self.audio_album_filter.clone().into());
            }
        }
        if self.section_filter == SectionFilter::Asmr {
            if self.media_filter == MediaFilter::AudioOnly {
                if !self.asmr_subcat.is_empty() {
                    where_clauses.push("subtype = ?".to_string());
                    params.push(self.asmr_subcat.clone().into());
                } else {
                    // Keep raw WAV Исходники out of default playback mix; accessible via dedicated Исходники pill
                    where_clauses.push("subtype != 'Исходники'".to_string());
                }
            }
            if !self.asmr_author_filter.is_empty() {
                where_clauses.push("artist = ?".to_string());
                params.push(self.asmr_author_filter.clone().into());
            }
        }
        if self.sort_mode == SortMode::Favorites {
            where_clauses.push("favorite = 1".to_string());
        }

        for tok in self.active_query.split_whitespace() {
            if let Some(neg) = tok.strip_prefix('-') {
                if !neg.is_empty() {
                    if self.exact_tag_set.contains(neg) {
                        where_clauses.push(
                            "NOT EXISTS (SELECT 1 FROM image_tags it JOIN tags tg ON tg.id = it.tag_id WHERE it.image_id = images.id AND tg.name = ?)".to_string(),
                        );
                        params.push(neg.to_string().into());
                    } else {
                        let like = format!("%{}%", neg.to_lowercase());
                        where_clauses.push("(LOWER(ocr_text) NOT LIKE ? AND LOWER(rel_path) NOT LIKE ?)".to_string());
                        params.push(like.clone().into());
                        params.push(like.into());
                    }
                }
            } else if self.exact_tag_set.contains(tok) {
                where_clauses.push(
                    "EXISTS (SELECT 1 FROM image_tags it JOIN tags tg ON tg.id = it.tag_id WHERE it.image_id = images.id AND tg.name = ?)".to_string(),
                );
                params.push(tok.to_string().into());
            } else {
                let raw = tok.strip_prefix("text:").unwrap_or(tok).to_lowercase();
                if !raw.is_empty() {
                    if let Some(fts_q) = fts_query_for_token(&raw) {
                        where_clauses.push(
                            "images.id IN (SELECT rowid FROM images_fts WHERE images_fts MATCH ?)".to_string(),
                        );
                        params.push(fts_q.into());
                    } else {
                        let like = format!("%{}%", raw);
                        where_clauses.push("(LOWER(ocr_text) LIKE ? OR LOWER(rel_path) LIKE ? OR LOWER(tags_str) LIKE ?)".to_string());
                        params.push(like.clone().into());
                        params.push(like.clone().into());
                        params.push(like.into());
                    }
                }
            }
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!("WHERE {}", where_clauses.join(" AND "))
        };

        let count_sql = if self.section_filter == SectionFilter::Movies && self.group_series {
            format!(
                "SELECT COUNT(*) FROM (SELECT 1 FROM images {} GROUP BY CASE WHEN title != '' AND season != '' THEN title || '|' || subtype ELSE CAST(id AS TEXT) END)",
                where_sql
            )
        } else {
            format!("SELECT COUNT(*) FROM images {}", where_sql)
        };
        let cnt: i64 = conn
            .query_row(&count_sql, params_from_iter(params.iter()), |r| r.get(0))
            .unwrap_or(0);
        self.total_count = cnt.max(0) as usize;
        self.where_sql_cache = where_sql;
        self.params_cache = params;
        self.results.clear();
        self.load_more(ctx);
    }

    fn load_more(&mut self, ctx: &egui::Context) {
        if self.results.len() >= self.total_count && self.total_count > 0 {
            return;
        }
        let offset = self.results.len();

        if let Some(ref base_url) = self.remote_url {
            if self.remote_loading {
                return;
            }
            self.remote_loading = true;
            let media_str = match self.media_filter {
                MediaFilter::All => "all",
                MediaFilter::ImagesOnly => "image",
                MediaFilter::VideosOnly => "video",
                MediaFilter::AudioOnly => "audio",
            };
            let grp = if self.section_filter == SectionFilter::Movies && self.group_series {
                "&group_series=1"
            } else {
                ""
            };
            let st_val = if self.section_filter == SectionFilter::Movies {
                &self.subtype_filter
            } else if self.section_filter == SectionFilter::Audio {
                &self.audio_subcat
            } else if self.section_filter == SectionFilter::Asmr && self.media_filter == MediaFilter::AudioOnly {
                &self.asmr_subcat
            } else {
                ""
            };
            let st = if !st_val.is_empty() {
                format!("&subtype={}", url_encode(st_val))
            } else {
                String::new()
            };
            let art_val = if self.section_filter == SectionFilter::Audio {
                &self.audio_artist_filter
            } else if self.section_filter == SectionFilter::Asmr {
                &self.asmr_author_filter
            } else {
                ""
            };
            let art = if !art_val.is_empty() {
                format!("&artist={}", url_encode(art_val))
            } else {
                String::new()
            };
            let alb = if self.section_filter == SectionFilter::Audio && !self.audio_album_filter.is_empty() {
                format!("&album={}", url_encode(&self.audio_album_filter))
            } else {
                String::new()
            };
            let page_lim = if self.is_audio_player_view() {
                AUDIO_PAGE_SIZE
            } else {
                PAGE_SIZE
            };
            let url = format!(
                "{}/api/search?section={}&media={}&sort={}{}{}{}{}&q={}&offset={}&limit={}",
                base_url.trim_end_matches('/'),
                self.section_filter.group_id(),
                media_str,
                self.sort_mode.as_param(),
                grp,
                st,
                art,
                alb,
                url_encode(&self.active_query),
                offset,
                page_lim
            );
            let req_id = self.search_req_id;
            let append = offset > 0;
            let tx = self.tx_bg.clone();
            let ctx_c = ctx.clone();
            self.status_msg = "🌐 Загрузка...".to_string();
            thread::spawn(move || {
                if let Ok(resp) = ureq::get(&url).timeout(Duration::from_secs(10)).call() {
                    if let Ok(data) = resp.into_json::<SearchApiResp>() {
                        let _ = tx.send(BgMsg::RemoteSearch {
                            req_id,
                            append,
                            total: data.total,
                            items: data.items,
                        });
                        ctx_c.request_repaint();
                        return;
                    }
                }
                let _ = tx.send(BgMsg::RemoteSearch {
                    req_id,
                    append,
                    total: 0,
                    items: Vec::new(),
                });
                ctx_c.request_repaint();
            });
            return;
        }

        let Some(ref conn) = self.conn else { return };
        let order_sql = match self.sort_mode {
            SortMode::Random => "ORDER BY RANDOM()",
            SortMode::Duration => "ORDER BY duration_sec DESC, id ASC",
            SortMode::Newest => "ORDER BY mtime DESC, id DESC",
            SortMode::Unviewed => "ORDER BY view_count ASC, sort_rank ASC, id ASC",
            SortMode::Favorites => "ORDER BY sort_rank ASC, creator ASC, id DESC",
            SortMode::Default if self.is_audio_player_view() => {
                "ORDER BY sort_rank ASC, CASE WHEN artist GLOB '[A-Za-z]*' THEN 0 WHEN artist GLOB '[А-Яа-яЁё]*' THEN 1 ELSE 2 END, LOWER(artist) ASC, LOWER(album) ASC, rel_path ASC"
            }
            SortMode::Default => "ORDER BY sort_rank ASC, creator ASC, id ASC",
        };

        let query_sql = if self.section_filter == SectionFilter::Movies && self.group_series {
            format!(
                "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, COUNT(*) AS ep_cnt, artist, album, bitrate_kbps, audio_codec, view_count \
                 FROM images {} \
                 GROUP BY CASE WHEN title != '' AND season != '' THEN title || '|' || subtype ELSE CAST(id AS TEXT) END \
                 {} LIMIT ? OFFSET ?",
                self.where_sql_cache, order_sql
            )
        } else {
            format!(
                "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count \
                 FROM images {} {} LIMIT ? OFFSET ?",
                self.where_sql_cache, order_sql
            )
        };

        let page_lim = if self.is_audio_player_view() {
            if self.audio_group_by_artist && self.sort_mode == SortMode::Default {
                5000
            } else {
                AUDIO_PAGE_SIZE
            }
        } else {
            PAGE_SIZE
        };
        let mut q_params = self.params_cache.clone();
        q_params.push((page_lim as i64).into());
        q_params.push((offset as i64).into());

        if let Ok(mut stmt) = conn.prepare(&query_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(q_params.iter()), row_to_item) {
                for r in rows.flatten() {
                    self.results.push(r);
                }
            }
        }
        self.status_msg = format!("Показано {} из {}", self.results.len(), self.total_count);
    }

    fn poll_bg(&mut self, ctx: &egui::Context) {
        while let Ok(msg) = self.rx_bg.try_recv() {
            match msg {
                BgMsg::RemoteSearch {
                    req_id,
                    append,
                    total,
                    items,
                } => {
                    if req_id == self.search_req_id {
                        self.remote_loading = false;
                        self.total_count = total;
                        if !append {
                            self.results.clear();
                        }
                        self.results.extend(items);
                        self.status_msg = format!("🌐 Показано {} из {}", self.results.len(), self.total_count);
                        if !append {
                            if let Some(target_id) = self.pending_restore_item_id.take() {
                                if let Some(pos) = self.results.iter().position(|r| r.id == target_id) {
                                    self.select_item(pos, ctx);
                                }
                            }
                        }
                    }
                }
                BgMsg::RemoteSeries { title, episodes } => {
                    if let Some(sel) = self.selected_idx {
                        if self.results.get(sel).map(|i| i.title.as_str()) == Some(title.as_str()) {
                            self.series_episodes = episodes;
                        }
                    }
                }
                BgMsg::RemoteAudioFacets(facets) => {
                    self.audio_facets = facets;
                }
                BgMsg::RemoteContinue(items) => {
                    self.continue_items = items;
                }
                BgMsg::ItemMeta { item_id, meta } => {
                    if let Some(sel) = self.selected_idx {
                        if let Some(it) = self.results.get(sel) {
                            if it.id == item_id {
                                let resume = meta.pos_sec;
                                self.selected_meta = Some((item_id, meta));
                                if it.media_type == "video"
                                    && it.duration_sec >= 180.0
                                    && resume > 3.0
                                    && resume < (it.duration_sec - 5.0).max(5.0)
                                    && self.mpv.active
                                    && self.mpv.pos_sec < 2.0
                                {
                                    self.mpv.seek_absolute(resume);
                                }
                            }
                        }
                    }
                }
                BgMsg::RescanDone { added, removed } => {
                    self.rescan_running = false;
                    self.refresh_audio_facets(ctx);
                    self.refresh_asmr_authors();
                    self.refresh_continue_items(ctx);
                    self.run_search(ctx);
                    self.status_msg = format!(
                        "Обновлено (+{}, -{}) | Показано {} из {}",
                        added,
                        removed,
                        self.results.len(),
                        self.total_count
                    );
                    // После обновления тихо доиндексируем новые файлы (только локально;
                    // в remote-режиме БД на сервере, локальный скрипт её не трогает).
                    if self.remote_url.is_none() {
                        self.trigger_enrich(ctx);
                    }
                }
                BgMsg::EnrichProgress { text, frac } => {
                    self.enrich_running = true;
                    self.enrich_label = Some(text);
                    self.enrich_frac = frac;
                }
                BgMsg::EnrichDone { ok, message } => {
                    self.enrich_running = false;
                    self.enrich_label = None;
                    self.enrich_frac = None;
                    let msg = message.clone();
                    self.status_msg = msg.clone();
                    self.show_hud(message);
                    if ok && self.remote_url.is_none() {
                        self.reload_local_tags();
                        self.refresh_audio_facets(ctx);
                        self.refresh_asmr_authors();
                        self.refresh_continue_items(ctx);
                        self.run_search(ctx);
                        // run_search переписал status_msg в «Показано …» — восстанавливаем итог индексации
                        self.status_msg = msg;
                    }
                }
            }
        }
    }

    fn poll_images(&mut self, ctx: &egui::Context) {
        // Upload at most 6 decoded textures per frame so loading a new 60-item page never hitches UI
        let mut uploaded = 0usize;
        while uploaded < 6 {
            let Ok(res) = self.rx_res.try_recv() else { break };
            uploaded += 1;
            self.pending_keys.remove(&res.key);
            if res.key.starts_with("full:") {
                if !res.frames.is_empty() {
                    let loaded: Vec<(TextureHandle, Duration)> = res
                        .frames
                        .into_iter()
                        .enumerate()
                        .map(|(i, (img, delay))| {
                            let tex = ctx.load_texture(
                                format!("{}_f{}", res.key, i),
                                img,
                                egui::TextureOptions::LINEAR,
                            );
                            (tex, delay)
                        })
                        .collect();

                    if Some(res.key.as_str()) == self.full_tex_key.as_deref() {
                        if let (Some((ow, oh)), Some((_, ref mut meta))) = (res.orig_dims, &mut self.selected_meta) {
                            if meta.width == 0 {
                                meta.width = ow;
                                meta.height = oh;
                            }
                        }
                        self.full_frames = loaded.clone();
                        self.gif_frame_idx = 0;
                        self.gif_last_tick = Instant::now();
                    }

                    // Keep up to 6 full-res images in LRU for 0ms next/prev flipping
                    self.full_cache.insert(res.key.clone(), loaded);
                    self.full_lru.retain(|k| k != &res.key);
                    self.full_lru.push_back(res.key);
                    while self.full_lru.len() > 6 {
                        if let Some(old) = self.full_lru.pop_front() {
                            self.full_cache.remove(&old);
                        }
                    }
                }
            } else {
                let tex = res
                    .frames
                    .into_iter()
                    .next()
                    .map(|(img, _)| ctx.load_texture(&res.key, img, egui::TextureOptions::LINEAR));
                self.textures.insert(res.key.clone(), tex);
                self.lru_keys.push_back(res.key);
                while self.lru_keys.len() > 600 {
                    if let Some(old) = self.lru_keys.pop_front() {
                        self.textures.remove(&old);
                    }
                }
            }
        }
        if uploaded >= 6 {
            ctx.request_repaint();
        }
    }

    fn request_thumb(&mut self, item: &ImageItem) -> Option<TextureHandle> {
        if item.media_type == "audio" && item.thumb_rel.is_empty() {
            return None;
        }
        let key = if item.media_type == "audio" {
            format!("athumb:{}", item.thumb_rel)
        } else {
            format!("thumb:{}:{}", item.id, item.rel_path)
        };
        if let Some(opt) = self.textures.get(&key) {
            return opt.clone();
        }
        if !self.pending_keys.contains(&key) {
            self.pending_keys.insert(key.clone());
            let _ = self.tx_req.send(LoadReq {
                item_id: item.id,
                is_thumb: true,
                is_video: item.media_type == "video",
                is_audio: item.media_type == "audio",
                source: item.thumb_source(&self.remote_url),
                key,
                max_dim: THUMB_MAX,
            });
        }
        None
    }

    fn request_album_thumb(&mut self, album: &AlbumFacet) -> Option<TextureHandle> {
        if self.remote_url.is_none() && album.thumb_rel.is_empty() {
            return None;
        }
        let key = if !album.thumb_rel.is_empty() {
            format!("athumb:{}", album.thumb_rel)
        } else {
            format!("albthumb:{}", album.thumb_id)
        };
        if let Some(opt) = self.textures.get(&key) {
            return opt.clone();
        }
        if !self.pending_keys.contains(&key) {
            self.pending_keys.insert(key.clone());
            let source = if let Some(ref base) = self.remote_url {
                format!("{}/thumb/{}", base.trim_end_matches('/'), album.thumb_id)
            } else {
                aud_thumb_dir().join(&album.thumb_rel).to_string_lossy().to_string()
            };
            let _ = self.tx_req.send(LoadReq {
                item_id: album.thumb_id,
                is_thumb: true,
                is_video: false,
                is_audio: true,
                source,
                key,
                max_dim: THUMB_MAX,
            });
        }
        None
    }

    fn load_series_episodes(&mut self, title: &str, subtype: &str, season: &str, ctx: &egui::Context) {
        self.series_episodes.clear();
        self.selected_season = season.to_string();
        if title.is_empty() {
            return;
        }
        if let Some(ref base_url) = self.remote_url {
            let url = format!(
                "{}/api/series?title={}&subtype={}",
                base_url.trim_end_matches('/'),
                url_encode(title),
                url_encode(subtype)
            );
            let title_owned = title.to_string();
            let tx = self.tx_bg.clone();
            let ctx_c = ctx.clone();
            thread::spawn(move || {
                if let Ok(resp) = ureq::get(&url).timeout(Duration::from_secs(6)).call() {
                    if let Ok(episodes) = resp.into_json::<Vec<ImageItem>>() {
                        let _ = tx.send(BgMsg::RemoteSeries {
                            title: title_owned,
                            episodes,
                        });
                        ctx_c.request_repaint();
                    }
                }
            });
            return;
        }
        let Some(ref conn) = self.conn else { return };
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count \
             FROM images WHERE title = ? ORDER BY season ASC, episode ASC, rel_path ASC",
        ) {
            if let Ok(rows) = stmt.query_map([title], row_to_item) {
                for r in rows.flatten() {
                    self.series_episodes.push(r);
                }
            }
        }
    }

    fn select_item(&mut self, idx: usize, ctx: &egui::Context) {
        if let Some(item) = self.results.get(idx).cloned() {
            if item.media_type == "audio" {
                let q = self.results.clone();
                self.play_audio_item(item, Some(q));
                return;
            }
        }
        self.save_current_watch_pos();
        self.selected_idx = Some(idx);
        self.selected_meta = None;
        self.zoom = 1.0;
        self.pan = Vec2::ZERO;
        self.pending_video_click = None;
        self.mpv.stop();

        if let Some(item) = self.results.get(idx).cloned() {
            self.increment_view_count(item.id);
            if !item.title.is_empty() && !item.season.is_empty() {
                self.load_series_episodes(&item.title, &item.subtype, &item.season, ctx);
            } else {
                self.series_episodes.clear();
                self.selected_season.clear();
            }

            let mut resume_pos = 0.0;
            if let Some(ref base_url) = self.remote_url {
                let url = format!("{}/api/meta/{}", base_url.trim_end_matches('/'), item.id);
                let item_id = item.id;
                let tx = self.tx_bg.clone();
                let ctx_c = ctx.clone();
                thread::spawn(move || {
                    if let Ok(resp) = ureq::get(&url).timeout(Duration::from_secs(5)).call() {
                        if let Ok(meta) = resp.into_json::<FileMetaInfo>() {
                            let _ = tx.send(BgMsg::ItemMeta { item_id, meta });
                            ctx_c.request_repaint();
                        }
                    }
                });
            } else {
                let full = item.actual_path();
                let file_size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
                let (width, height) = if item.media_type == "image" {
                    image::image_dimensions(&full).unwrap_or((0, 0))
                } else {
                    (0, 0)
                };
                if item.media_type == "video" && item.duration_sec >= 180.0 {
                    if let Some(ref conn) = self.conn {
                        resume_pos = conn
                            .query_row("SELECT pos_sec FROM watch_history WHERE image_id = ?", [item.id], |r| r.get::<_, f64>(0))
                            .unwrap_or(0.0);
                        if resume_pos < 3.0 || (item.duration_sec > 10.0 && resume_pos >= item.duration_sec - 5.0) {
                            resume_pos = 0.0;
                        }
                    }
                }
                self.selected_meta = Some((
                    item.id,
                    FileMetaInfo {
                        file_size,
                        width,
                        height,
                        pos_sec: resume_pos,
                    },
                ));
            }

            if item.media_type == "video" {
                // Auto-pause background music/ASMR dock when starting a video
                if self.audio_mpv.playing {
                    self.audio_mpv.set_paused(true);
                }
                self.mpv.load(item.media_source(&self.remote_url), resume_pos, item.duration_sec);
                self.last_history_save = Instant::now();
            } else {
                let key = format!("full:{}:{}", item.id, item.rel_path);
                if self.full_tex_key.as_deref() != Some(&key) {
                    self.full_tex_key = Some(key.clone());
                    self.gif_frame_idx = 0;
                    self.gif_last_tick = Instant::now();
                    if let Some(cached) = self.full_cache.get(&key).cloned() {
                        self.full_frames = cached;
                    } else {
                        self.full_frames.clear();
                        if !self.pending_keys.contains(&key) {
                            self.pending_keys.insert(key.clone());
                            let _ = self.tx_req.send(LoadReq {
                                item_id: item.id,
                                is_thumb: false,
                                is_video: false,
                                is_audio: false,
                                source: item.media_source(&self.remote_url),
                                key,
                                max_dim: 2560,
                            });
                        }
                    }
                }
                // Silently prefetch adjacent images (+1, -1) for instant 0ms flipping
                for adj in [idx.checked_add(1), idx.checked_sub(1)].into_iter().flatten() {
                    if let Some(adj_item) = self.results.get(adj) {
                        if adj_item.media_type == "image" {
                            let adj_key = format!("full:{}:{}", adj_item.id, adj_item.rel_path);
                            if !self.full_cache.contains_key(&adj_key) && !self.pending_keys.contains(&adj_key) {
                                self.pending_keys.insert(adj_key.clone());
                                let _ = self.tx_req.send(LoadReq {
                                    item_id: adj_item.id,
                                    is_thumb: false,
                                    is_video: false,
                                    is_audio: false,
                                    source: adj_item.media_source(&self.remote_url),
                                    key: adj_key,
                                    max_dim: 2560,
                                });
                            }
                        }
                    }
                }
            }
        }
    }

    fn apply_tag_click(&mut self, tag: &str, modifiers: &egui::Modifiers, ctx: &egui::Context) {
        let prev_snap = self.capture_snapshot();
        self.push_nav_snapshot(prev_snap);
        if modifiers.ctrl || modifiers.command {
            if !self.search_input.split_whitespace().any(|t| t == tag) {
                if !self.search_input.trim().is_empty() {
                    self.search_input.push(' ');
                }
                self.search_input.push_str(tag);
            }
        } else if modifiers.shift {
            let neg = format!("-{}", tag);
            if !self.search_input.split_whitespace().any(|t| t == neg) {
                if !self.search_input.trim().is_empty() {
                    self.search_input.push(' ');
                }
                self.search_input.push_str(&neg);
            }
        } else {
            self.search_input = tag.to_string();
        }
        self.run_search(ctx);
    }

    fn delete_item(&mut self, idx: usize, ctx: &egui::Context) {
        if self.remote_url.is_some() {
            return;
        }
        let Some(item) = self.results.get(idx).cloned() else { return };
        self.mpv.stop();
        let full = item.actual_path();
        // Сначала файл: если он занят/не удалился, не выкидываем запись из БД.
        if full.exists() {
            if let Err(e) = fs::remove_file(&full) {
                self.status_msg = format!("Не удалось удалить файл: {}", e);
                return;
            }
        }
        let sidecar = PathBuf::from(format!("{}.txt", full.to_string_lossy()));
        if sidecar.exists() {
            let _ = fs::remove_file(&sidecar);
        }
        let mut db_failed = false;
        if let Some(ref conn) = self.conn {
            let res = (|| -> rusqlite::Result<()> {
                conn.execute_batch("BEGIN IMMEDIATE;")?;
                conn.execute("DELETE FROM image_tags WHERE image_id = ?", [item.id])?;
                conn.execute("DELETE FROM images WHERE id = ?", [item.id])?;
                conn.execute_batch("COMMIT;")
            })();
            if res.is_err() {
                let _ = conn.execute_batch("ROLLBACK;");
                db_failed = true;
            }
        }
        self.results.remove(idx);
        self.total_count = self.total_count.saturating_sub(1);
        if let Some(sel) = self.selected_idx {
            if self.results.is_empty() {
                self.selected_idx = None;
                self.mpv.stop();
            } else {
                let next = if idx < sel { sel - 1 } else { sel.min(self.results.len() - 1) };
                self.select_item(next, ctx);
            }
        }
        self.status_msg = if db_failed {
            "Файл удалён, но запись в БД не удалилась".to_string()
        } else {
            format!("Удалено | Показано {} из {}", self.results.len(), self.total_count)
        };
    }

    fn show_context_menu(&mut self, ui: &mut egui::Ui, idx: usize, item: &ImageItem, _ctx: &egui::Context) {
        let fav_lbl = if item.favorite != 0 {
            "★ Убрать из избранного"
        } else {
            "☆ В избранное"
        };
        if ui.button(fav_lbl).clicked() {
            self.toggle_favorite(idx);
            ui.close_menu();
        }
        if self.remote_url.is_some() {
            if ui.button("📄 Копировать URL").clicked() {
                if let Ok(mut cb) = Clipboard::new() {
                    let _ = cb.set_text(item.media_source(&self.remote_url));
                }
                ui.close_menu();
            }
            return;
        }
        if item.media_type != "audio" && ui.button("📋 Копировать картинку в буфер").clicked() {
            copy_image_to_clipboard(&item.preview_path());
            ui.close_menu();
        }
        if ui.button("📄 Копировать путь").clicked() {
            if let Ok(mut cb) = Clipboard::new() {
                let _ = cb.set_text(item.actual_path().to_string_lossy().to_string());
            }
            ui.close_menu();
        }
        if ui.button("📂 Открыть папку").clicked() {
            let _ = Command::new("explorer").arg("/select,").arg(item.actual_path()).spawn();
            ui.close_menu();
        }
        let open_lbl = if item.media_type == "video" || item.media_type == "audio" {
            "▶ Открыть во внешнем плеере"
        } else {
            "🖼 Открыть в Picasa-Rs"
        };
        if ui.button(open_lbl).clicked() {
            if item.media_type == "video" {
                self.mpv.set_paused(true);
                let _ = Command::new("cmd")
                    .args(["/C", "start", "", &item.actual_path().to_string_lossy()])
                    .spawn();
            } else if item.media_type == "audio" {
                self.audio_mpv.set_paused(true);
                let _ = Command::new("cmd")
                    .args(["/C", "start", "", &item.actual_path().to_string_lossy()])
                    .spawn();
            } else {
                open_with_external_viewer(&item.actual_path());
            }
            ui.close_menu();
        }
        ui.separator();
        if ui
            .button(RichText::new("🗑 Удалить файл с диска").color(Color32::from_rgb(243, 139, 168)))
            .clicked()
        {
            self.confirm_delete_idx = Some(idx);
            ui.close_menu();
        }
    }

    fn set_fullscreen(&mut self, ctx: &egui::Context, fullscreen: bool) {
        if fullscreen && !self.is_fullscreen {
            self.restore_rect = ctx.input(|i| i.viewport().outer_rect);
        }
        self.is_fullscreen = fullscreen;
        apply_fullscreen(ctx, fullscreen, self.was_maximized, self.restore_rect);
    }

    fn draw_video_controls_bar(&mut self, ui: &mut egui::Ui, item: &ImageItem, _total_width: f32) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let pp_lbl = if self.mpv.playing { "⏸" } else { "▶" };
            if ui.button(RichText::new(pp_lbl).size(16.0)).clicked() {
                self.mpv.toggle_pause();
            }

            let dur = self.mpv.duration_sec.max(item.duration_sec).max(0.1);
            let mut seek_pos = self.mpv.pos_sec.clamp(0.0, dur);
            ui.label(RichText::new(format_duration(seek_pos)).monospace());

            // Dynamically fill all available space right up to the right controls
            let right_reserve = if dur >= 3600.0 { 308.0 } else { 290.0 };
            let bar_w = (ui.available_width() - right_reserve).max(60.0);
            let (bar_rect, bar_resp) = ui.allocate_exact_size(Vec2::new(bar_w, 22.0), egui::Sense::click_and_drag());
            let pad_x = 7.0_f32;
            let track_left = bar_rect.left() + pad_x;
            let track_right = (bar_rect.right() - pad_x).max(track_left + 1.0);
            let track_w = track_right - track_left;

            if bar_resp.dragged() || bar_resp.clicked() {
                if let Some(ptr) = bar_resp.interact_pointer_pos() {
                    let frac = ((ptr.x - track_left) / track_w).clamp(0.0, 1.0) as f64;
                    seek_pos = frac * dur;
                    self.mpv.pos_sec = seek_pos;
                }
            }
            if bar_resp.drag_stopped() || bar_resp.clicked() {
                self.mpv.seek_absolute(seek_pos);
            }

            let frac = (seek_pos / dur).clamp(0.0, 1.0) as f32;
            let cy = bar_rect.center().y;
            let track_h = if bar_resp.hovered() || bar_resp.dragged() { 6.0 } else { 4.5 };
            let painter = ui.painter();

            // Background track
            let bg_rect = egui::Rect::from_min_max(
                egui::pos2(track_left, cy - track_h * 0.5),
                egui::pos2(track_right, cy + track_h * 0.5),
            );
            painter.rect_filled(bg_rect, track_h * 0.5, Color32::from_rgb(56, 59, 82));

            // Filled elapsed portion
            let knob_x = track_left + frac * track_w;
            if knob_x > track_left {
                let fill_rect = egui::Rect::from_min_max(
                    egui::pos2(track_left, cy - track_h * 0.5),
                    egui::pos2(knob_x, cy + track_h * 0.5),
                );
                painter.rect_filled(fill_rect, track_h * 0.5, Color32::from_rgb(137, 180, 250));
            }

            // Smooth gliding circle knob
            let knob_r = if bar_resp.dragged() {
                8.0
            } else if bar_resp.hovered() {
                7.2
            } else {
                6.0
            };
            painter.circle_filled(egui::pos2(knob_x, cy), knob_r, Color32::from_rgb(205, 214, 244));
            painter.circle_stroke(
                egui::pos2(knob_x, cy),
                knob_r,
                Stroke::new(1.5_f32, Color32::from_rgb(137, 180, 250)),
            );

            // Hover time tooltip
            if bar_resp.hovered() {
                if let Some(hp) = ui.ctx().pointer_hover_pos() {
                    let hfrac = ((hp.x - track_left) / track_w).clamp(0.0, 1.0) as f64;
                    let htime = format_duration(hfrac * dur);
                    bar_resp.on_hover_text(htime);
                }
            }

            ui.label(RichText::new(format_duration(dur)).monospace());

            ui.separator();
            let spd_lbl = format!("{:.2}x", self.mpv.speed).replace(".00", "");
            if ui.button(RichText::new(spd_lbl).small()).on_hover_text("Скорость воспроизведения").clicked() {
                let next_spd = match (self.mpv.speed * 100.0).round() as i32 {
                    ..=74 => 0.75,
                    75..=99 => 1.0,
                    100..=124 => 1.25,
                    125..=149 => 1.5,
                    150..=199 => 2.0,
                    _ => 0.5,
                };
                self.mpv.set_speed(next_spd);
                self.show_hud(format!("⚡ Скорость {:.2}x", next_spd).replace(".00", ""));
            }

            let vol_icon = if self.mpv.volume == 0 { "🔇" } else { "🔊" };
            if ui.add(egui::Button::new(vol_icon).frame(false)).clicked() {
                let next = if self.mpv.volume == 0 { 80 } else { 0 };
                self.mpv.set_volume(next);
                self.show_hud(if next == 0 { "🔇 Без звука".to_string() } else { format!("🔊 {}%", next) });
            }

            // Custom sleek volume bar matching the seek progress bar
            let (vrect, vresp) = ui.allocate_exact_size(Vec2::new(76.0, 22.0), egui::Sense::click_and_drag());
            let vpad = 6.0_f32;
            let vl = vrect.left() + vpad;
            let vr = (vrect.right() - vpad).max(vl + 1.0);
            let vw = vr - vl;
            if vresp.dragged() || vresp.clicked() {
                if let Some(ptr) = vresp.interact_pointer_pos() {
                    let vf = ((ptr.x - vl) / vw).clamp(0.0, 1.0);
                    let new_vol = (vf * 150.0).round() as i32;
                    if new_vol != self.mpv.volume {
                        self.mpv.set_volume(new_vol);
                    }
                }
            }
            let vfrac = (self.mpv.volume as f32 / 150.0).clamp(0.0, 1.0);
            let vcy = vrect.center().y;
            let vth = if vresp.hovered() || vresp.dragged() { 5.0 } else { 4.0 };
            let vp = ui.painter();
            vp.rect_filled(
                egui::Rect::from_min_max(egui::pos2(vl, vcy - vth * 0.5), egui::pos2(vr, vcy + vth * 0.5)),
                vth * 0.5,
                Color32::from_rgb(56, 59, 82),
            );
            let vkx = vl + vfrac * vw;
            if vkx > vl {
                let vcol = if self.mpv.volume > 100 {
                    Color32::from_rgb(249, 226, 175)
                } else {
                    Color32::from_rgb(166, 227, 161)
                };
                vp.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(vl, vcy - vth * 0.5), egui::pos2(vkx, vcy + vth * 0.5)),
                    vth * 0.5,
                    vcol,
                );
            }
            let vkr = if vresp.dragged() { 6.5 } else if vresp.hovered() { 6.0 } else { 5.0 };
            vp.circle_filled(egui::pos2(vkx, vcy), vkr, Color32::from_rgb(205, 214, 244));

            ui.label(
                RichText::new(format!("{:>3}%", self.mpv.volume))
                    .monospace()
                    .color(Color32::from_rgb(166, 173, 200)),
            );

            ui.separator();
            let fs_lbl = if self.is_fullscreen { "🗗" } else { "⛶" };
            if ui
                .button(RichText::new(fs_lbl).size(15.0))
                .on_hover_text("На весь экран (F11)")
                .clicked()
            {
                let ctx = ui.ctx().clone();
                let next = !self.is_fullscreen;
                self.set_fullscreen(&ctx, next);
            }
        });
    }

    fn current_palette(&self) -> ThemePalette {
        resolve_palette(&self.theme_choice, &self.custom_themes)
    }

    fn is_on_audio_tab(&self) -> bool {
        self.section_filter == SectionFilter::Audio
            || (self.section_filter == SectionFilter::Asmr && self.media_filter == MediaFilter::AudioOnly)
    }

    fn collapse_to_mini_player(&mut self) {
        self.show_mini_player = true;
        self.mini_noactivate_applied = false;
        self.hidden_to_tray = true;
        win_tray::hide_window_by_title("LocalBooru");
    }

    fn expand_from_mini_player(&mut self) {
        self.show_mini_player = false;
        self.mini_noactivate_applied = false;
        self.hidden_to_tray = false;
        win_tray::restore_window_by_title("LocalBooru");
    }

    fn draw_audio_drawer(&mut self, ctx: &egui::Context) {
        if !self.show_audio_drawer {
            return;
        }
        let cur_item = self.audio_queue_idx.and_then(|i| self.audio_queue.get(i)).cloned();
        let Some(item) = cur_item else {
            return;
        };
        if !self.audio_mpv.active {
            return;
        }
        if self.auto_mini_outside_audio && !self.is_on_audio_tab() {
            return;
        }

        let cover_tex = self.request_thumb(&item);
        let mut action_prev = false;
        let mut action_next = false;
        let mut action_stop = false;
        let mut action_fav = false;
        let mut action_to_mini = false;
        let mut jump_queue_idx: Option<usize> = None;

        let pal = self.current_palette();
        egui::SidePanel::right("audio_drawer")
            .default_width(305.0)
            .min_width(255.0)
            .max_width(400.0)
            .frame(
                egui::Frame::none()
                    .fill(pal.bg_panel)
                    .stroke(Stroke::new(1.0_f32, pal.border))
                    .inner_margin(egui::Margin::same(12.0)),
            )
            .show(ctx, |ui| {
                ui.set_max_width(ui.available_width());

                // Header: Title + Collapse to Mini-Player + Close Drawer
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("🎵 Аудиоплеер")
                            .strong()
                            .size(14.0)
                            .color(Color32::from_rgb(220, 228, 252)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if close_icon_button(ui, Vec2::new(24.0, 24.0), "Свернуть панель плеера (музыка продолжит играть)").clicked() {
                            self.show_audio_drawer = false;
                        }
                        if ui
                            .add(egui::Button::new(RichText::new("🗗").size(13.0)).min_size(Vec2::new(26.0, 24.0)))
                            .on_hover_text("Свернуть в мини-плеер (скрыть основное окно, Ctrl+Alt+M)")
                            .clicked()
                        {
                            action_to_mini = true;
                        }
                    });
                });
                ui.add_space(8.0);

                // Centered Cover Art
                let cov_sz = (ui.available_width() * 0.62).clamp(120.0, 180.0);
                ui.vertical_centered(|ui| {
                    let (cov_rect, _) = ui.allocate_exact_size(Vec2::new(cov_sz, cov_sz), egui::Sense::hover());
                    let p = ui.painter();
                    p.rect_filled(cov_rect, 10.0, Color32::from_rgb(28, 30, 46));
                    if let Some(t) = cover_tex {
                        p.with_clip_rect(cov_rect).image(
                            t.id(),
                            cov_rect,
                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    } else {
                        let gal = p.layout_no_wrap(
                            "🎵".to_string(),
                            egui::FontId::proportional(44.0),
                            Color32::from_rgb(137, 180, 250),
                        );
                        p.galley(cov_rect.center() - gal.size() * 0.5, gal, Color32::WHITE);
                    }
                    p.rect_stroke(cov_rect, 10.0, Stroke::new(1.0_f32, Color32::from_rgb(56, 61, 88)));
                });
                ui.add_space(8.0);

                // Track title + Favorite + Artist/Album + Format badge
                let title_str = item.display_title();
                ui.horizontal(|ui| {
                    let fav_col = if item.favorite != 0 {
                        Color32::from_rgb(249, 226, 175)
                    } else {
                        Color32::from_rgb(127, 132, 156)
                    };
                    if ui
                        .add(egui::Button::new(RichText::new(if item.favorite != 0 { "★" } else { "☆" }).size(15.0).color(fav_col)).frame(false))
                        .on_hover_text("В избранное")
                        .clicked()
                    {
                        action_fav = true;
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(&title_str)
                                .strong()
                                .size(14.0)
                                .color(Color32::from_rgb(235, 240, 255)),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&title_str);
                });

                let mut sub_parts = Vec::new();
                if !item.artist.is_empty() {
                    sub_parts.push(item.artist.as_str());
                }
                if !item.album.is_empty() {
                    sub_parts.push(item.album.as_str());
                }
                let sub_str = if sub_parts.is_empty() {
                    item.subtype.clone()
                } else {
                    sub_parts.join(" • ")
                };
                if !sub_str.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(&sub_str).size(12.0).color(Color32::from_rgb(156, 164, 194)))
                            .truncate(),
                    )
                    .on_hover_text(&sub_str);
                }
                if !item.audio_codec.is_empty() {
                    let badge = if item.bitrate_kbps > 0 {
                        format!("{} {} kbps", item.audio_codec.to_uppercase(), item.bitrate_kbps)
                    } else {
                        item.audio_codec.to_uppercase()
                    };
                    let bcol = if item.audio_codec == "flac" || item.audio_codec.starts_with("pcm") || item.audio_codec == "wav" {
                        Color32::from_rgb(166, 227, 161)
                    } else {
                        Color32::from_rgb(203, 166, 247)
                    };
                    ui.label(RichText::new(badge).monospace().size(11.0).color(bcol));
                }

                ui.add_space(8.0);

                // Seek bar + timestamps
                let dur = self.audio_mpv.duration_sec.max(item.duration_sec).max(0.1);
                let mut seek_pos = self.audio_mpv.pos_sec.clamp(0.0, dur);
                let (bar_r, bar_resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 18.0), egui::Sense::click_and_drag());
                let bl = bar_r.left() + 5.0;
                let br = (bar_r.right() - 5.0).max(bl + 1.0);
                let bw = br - bl;
                if bar_resp.dragged() || bar_resp.clicked() {
                    if let Some(ptr) = bar_resp.interact_pointer_pos() {
                        let frac = ((ptr.x - bl) / bw).clamp(0.0, 1.0) as f64;
                        seek_pos = frac * dur;
                        self.audio_mpv.pos_sec = seek_pos;
                    }
                }
                if bar_resp.drag_stopped() || bar_resp.clicked() {
                    self.audio_mpv.seek_absolute(seek_pos);
                }
                let frac = (seek_pos / dur).clamp(0.0, 1.0) as f32;
                let cy = bar_r.center().y;
                let bp = ui.painter();
                bp.rect_filled(
                    egui::Rect::from_min_max(egui::pos2(bl, cy - 2.5), egui::pos2(br, cy + 2.5)),
                    2.5,
                    Color32::from_rgb(50, 54, 76),
                );
                let kx = bl + frac * bw;
                if kx > bl {
                    bp.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(bl, cy - 2.5), egui::pos2(kx, cy + 2.5)),
                        2.5,
                        Color32::from_rgb(137, 180, 250),
                    );
                }
                bp.circle_filled(
                    egui::pos2(kx, cy),
                    if bar_resp.hovered() || bar_resp.dragged() { 6.5 } else { 5.0 },
                    Color32::from_rgb(235, 240, 255),
                );

                ui.horizontal(|ui| {
                    ui.label(RichText::new(format_duration(seek_pos)).monospace().size(11.0).color(Color32::from_rgb(156, 164, 194)));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(RichText::new(format_duration(dur)).monospace().size(11.0).color(Color32::from_rgb(138, 146, 178)));
                    });
                });

                ui.add_space(6.0);

                // Transport buttons centered
                ui.horizontal(|ui| {
                    let row_w = ui.available_width();
                    let pad = ((row_w - 208.0) * 0.5).max(0.0);
                    if pad > 0.0 {
                        ui.add_space(pad);
                    }
                    let shuf_col = if self.audio_shuffle {
                        Color32::from_rgb(137, 180, 250)
                    } else {
                        Color32::from_rgb(147, 155, 184)
                    };
                    if ui
                        .add_sized(Vec2::new(28.0, 28.0), egui::Button::new(RichText::new("🔀").color(shuf_col)))
                        .on_hover_text("Перемешать очередь")
                        .clicked()
                    {
                        self.audio_shuffle = !self.audio_shuffle;
                    }
                    if ui.add_sized(Vec2::new(32.0, 30.0), egui::Button::new("⏮")).clicked() {
                        action_prev = true;
                    }
                    let pp_txt = if self.audio_mpv.playing { "⏸" } else { "▶" };
                    if ui
                        .add_sized(
                            Vec2::new(42.0, 32.0),
                            egui::Button::new(RichText::new(pp_txt).size(15.0).color(Color32::WHITE))
                                .fill(Color32::from_rgb(45, 92, 186)),
                        )
                        .clicked()
                    {
                        self.audio_mpv.toggle_pause();
                    }
                    if ui.add_sized(Vec2::new(32.0, 30.0), egui::Button::new("⏭")).clicked() {
                        action_next = true;
                    }
                    let (rep_ico, rep_col, rep_tip) = match self.audio_repeat {
                        RepeatMode::Off => ("🔁", Color32::from_rgb(127, 132, 156), "Повтор: выкл"),
                        RepeatMode::All => ("🔁", Color32::from_rgb(137, 180, 250), "Повтор: вся очередь"),
                        RepeatMode::One => ("🔂", Color32::from_rgb(166, 227, 161), "Повтор: один трек"),
                    };
                    if ui
                        .add_sized(Vec2::new(28.0, 28.0), egui::Button::new(RichText::new(rep_ico).color(rep_col)))
                        .on_hover_text(rep_tip)
                        .clicked()
                    {
                        self.audio_repeat = match self.audio_repeat {
                            RepeatMode::Off => RepeatMode::All,
                            RepeatMode::All => RepeatMode::One,
                            RepeatMode::One => RepeatMode::Off,
                        };
                    }
                });

                ui.add_space(8.0);

                // Volume + Speed + Stop
                ui.horizontal(|ui| {
                    let v_ico = if self.audio_mpv.volume == 0 { "🔇" } else { "🔊" };
                    if ui.add(egui::Button::new(v_ico).frame(false)).clicked() {
                        let nv = if self.audio_mpv.volume == 0 { 80 } else { 0 };
                        self.audio_mpv.set_volume(nv);
                    }
                    let vol_w = (ui.available_width() - 122.0).max(60.0);
                    let (vr, vresp) = ui.allocate_exact_size(Vec2::new(vol_w, 18.0), egui::Sense::click_and_drag());
                    let vl = vr.left() + 4.0;
                    let vrr = (vr.right() - 4.0).max(vl + 1.0);
                    let vw = vrr - vl;
                    if vresp.dragged() || vresp.clicked() {
                        if let Some(ptr) = vresp.interact_pointer_pos() {
                            let vf = ((ptr.x - vl) / vw).clamp(0.0, 1.0);
                            let nv = (vf * 150.0).round() as i32;
                            if nv != self.audio_mpv.volume {
                                self.audio_mpv.set_volume(nv);
                            }
                        }
                    }
                    let vfrac = (self.audio_mpv.volume as f32 / 150.0).clamp(0.0, 1.0);
                    let vcy = vr.center().y;
                    let vp = ui.painter();
                    vp.rect_filled(
                        egui::Rect::from_min_max(egui::pos2(vl, vcy - 2.0), egui::pos2(vrr, vcy + 2.0)),
                        2.0,
                        Color32::from_rgb(50, 54, 76),
                    );
                    let vkx = vl + vfrac * vw;
                    if vkx > vl {
                        let vcol = if self.audio_mpv.volume > 100 {
                            Color32::from_rgb(249, 226, 175)
                        } else {
                            Color32::from_rgb(166, 227, 161)
                        };
                        vp.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(vl, vcy - 2.0), egui::pos2(vkx, vcy + 2.0)),
                            2.0,
                            vcol,
                        );
                    }
                    vp.circle_filled(egui::pos2(vkx, vcy), 4.5, Color32::from_rgb(220, 228, 252));
                    ui.label(RichText::new(format!("{:>3}%", self.audio_mpv.volume)).monospace().small().color(Color32::from_rgb(156, 164, 194)));

                    let spd_lbl = format!("{:.2}x", self.audio_mpv.speed).replace(".00", "");
                    if ui
                        .add(egui::Button::new(RichText::new(spd_lbl).small()).min_size(Vec2::new(34.0, 22.0)))
                        .on_hover_text("Скорость воспроизведения")
                        .clicked()
                    {
                        let next_spd = match (self.audio_mpv.speed * 100.0).round() as i32 {
                            ..=99 => 1.0,
                            100..=124 => 1.25,
                            125..=149 => 1.5,
                            150..=199 => 2.0,
                            _ => 0.75,
                        };
                        self.audio_mpv.set_speed(next_spd);
                    }
                    if ui
                        .add(egui::Button::new(RichText::new("⏹").size(12.0).color(Color32::from_rgb(243, 139, 168))).min_size(Vec2::new(24.0, 22.0)))
                        .on_hover_text("Остановить воспроизведение")
                        .clicked()
                    {
                        action_stop = true;
                    }
                });

                ui.add_space(6.0);
                ui.checkbox(
                    &mut self.auto_mini_outside_audio,
                    RichText::new("Авто-мини-плеер вне «Аудио»")
                        .size(11.5)
                        .color(Color32::from_rgb(166, 173, 200)),
                )
                .on_hover_text("При переходе на фото/видео автоматически показывать мини-плеер поверх окна, а при возврате в «Аудио» встраивать обратно");

                ui.add_space(6.0);
                ui.separator();
                ui.label(
                    RichText::new(format!("Очередь ({})", self.audio_queue.len()))
                        .strong()
                        .size(12.0)
                        .color(Color32::from_rgb(156, 164, 194)),
                );
                ui.add_space(4.0);

                // Embedded queue list inside drawer (virtualized!)
                let q_len = self.audio_queue.len();
                let cur_qidx = self.audio_queue_idx;
                ui.spacing_mut().item_spacing.y = 2.0;
                egui::ScrollArea::vertical()
                    .id_salt("audio_drawer_queue_scroll")
                    .auto_shrink([false, false])
                    .show_rows(ui, 26.0, q_len, |ui, range| {
                        let rw = ui.available_width();
                        for qi in range {
                            let Some(qit) = self.audio_queue.get(qi) else { continue };
                            let is_cur = cur_qidx == Some(qi);
                            let (r, resp) = ui.allocate_exact_size(Vec2::new(rw, 26.0), egui::Sense::click());
                            if resp.clicked() {
                                jump_queue_idx = Some(qi);
                            }
                            let bg = if is_cur {
                                Color32::from_rgb(40, 62, 112)
                            } else if resp.hovered() {
                                Color32::from_rgb(34, 38, 56)
                            } else if qi % 2 == 1 {
                                Color32::from_rgb(24, 26, 39)
                            } else {
                                Color32::TRANSPARENT
                            };
                            ui.painter().rect_filled(r, 4.0, bg);
                            let txt = if !qit.artist.is_empty() {
                                format!("{} {} — {}", if is_cur { "▶" } else { " " }, qit.artist, qit.display_title())
                            } else {
                                format!("{} {}", if is_cur { "▶" } else { " " }, qit.display_title())
                            };
                            let col = if is_cur {
                                Color32::from_rgb(235, 240, 255)
                            } else {
                                Color32::from_rgb(176, 184, 212)
                            };
                            let g = ui.painter().layout_no_wrap(txt, egui::FontId::proportional(11.5), col);
                            ui.painter().with_clip_rect(r.shrink2(Vec2::new(6.0, 2.0))).galley(
                                egui::pos2(r.left() + 6.0, r.center().y - g.size().y * 0.5),
                                g,
                                Color32::WHITE,
                            );
                        }
                    });
            });

        if action_to_mini {
            self.collapse_to_mini_player();
        }
        if action_fav {
            self.toggle_favorite_by_id(item.id);
        }
        if action_prev {
            self.play_next_audio(-1, false);
        } else if action_next {
            self.play_next_audio(1, false);
        } else if let Some(qi) = jump_queue_idx {
            if let Some(qit) = self.audio_queue.get(qi).cloned() {
                self.audio_queue_idx = Some(qi);
                self.play_audio_item(qit, None);
            }
        } else if action_stop {
            self.save_current_audio_pos();
            self.audio_mpv.stop();
            self.audio_queue_idx = None;
            self.show_audio_drawer = false;
            self.show_audio_queue = false;
        }
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        let mut cmds = Vec::new();
        while let Ok(c) = self.tray.rx.try_recv() {
            cmds.push(c);
        }
        for c in cmds {
            match c {
                TrayCmd::TogglePlayPause => {
                    if self.audio_mpv.active {
                        self.audio_mpv.toggle_pause();
                    } else if let Some(first) = self.audio_queue.first().cloned() {
                        self.play_audio_item(first, None);
                    } else if let Some(first_aud) = self.results.iter().find(|r| r.media_type == "audio").cloned() {
                        let q = self.results.clone();
                        self.play_audio_item(first_aud, Some(q));
                    }
                }
                TrayCmd::NextTrack => {
                    if !self.audio_queue.is_empty() {
                        self.play_next_audio(1, false);
                    }
                }
                TrayCmd::PrevTrack => {
                    if !self.audio_queue.is_empty() {
                        self.play_next_audio(-1, false);
                    }
                }
                TrayCmd::StopAudio => {
                    self.save_current_audio_pos();
                    self.audio_mpv.stop();
                    self.audio_queue_idx = None;
                }
                TrayCmd::ToggleMiniPlayer => {
                    if self.show_mini_player {
                        self.expand_from_mini_player();
                    } else {
                        self.collapse_to_mini_player();
                    }
                }
                TrayCmd::ShowMainWindow => {
                    self.expand_from_mini_player();
                }
                TrayCmd::ToggleMainWindow => {
                    if self.hidden_to_tray {
                        self.hidden_to_tray = false;
                        win_tray::restore_window_by_title("LocalBooru");
                    } else {
                        self.hidden_to_tray = true;
                        win_tray::hide_window_by_title("LocalBooru");
                    }
                }
                TrayCmd::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }

        let tip = if self.audio_mpv.active {
            if let Some(it) = self.audio_queue_idx.and_then(|i| self.audio_queue.get(i)) {
                let st = if self.audio_mpv.playing { "▶" } else { "⏸" };
                if !it.artist.is_empty() {
                    format!("LocalBooru — {} {} — {}", st, it.artist, it.display_title())
                } else {
                    format!("LocalBooru — {} {}", st, it.display_title())
                }
            } else {
                "LocalBooru".to_string()
            }
        } else {
            "LocalBooru".to_string()
        };
        self.tray.sync_state(self.audio_mpv.playing, self.show_mini_player, &tip);
    }

    fn draw_mini_player_viewport(&mut self, ctx: &egui::Context) {
        let auto_mini_now = self.auto_mini_outside_audio
            && self.audio_mpv.active
            && !self.is_on_audio_tab()
            && !(self.is_fullscreen && self.selected_idx.is_some());
        let visible_mini = self.show_mini_player || auto_mini_now;
        if !visible_mini {
            self.mini_noactivate_applied = false;
            self.mini_last_geom = (0, 0, 0, 0);
            return;
        }
        let cur_item = self.audio_queue_idx.and_then(|i| self.audio_queue.get(i)).cloned();
        let cover_tex = cur_item.as_ref().and_then(|it| self.request_thumb(it));
        let playing = self.audio_mpv.playing;
        let active = self.audio_mpv.active;
        let pos_sec = self.audio_mpv.pos_sec;
        let dur_sec = cur_item
            .as_ref()
            .map(|it| self.audio_mpv.duration_sec.max(it.duration_sec).max(0.1))
            .unwrap_or(1.0);
        let volume = self.audio_mpv.volume;
        let pal = self.current_palette();
        let edge = self.mini_dock_edge;
        let collapsed = self.mini_collapsed && edge != MiniDockEdge::Floating;
        let hover_expand = self.mini_hover_expand;

        let (logical_w, logical_h): (f32, f32) = match (edge, collapsed) {
            (MiniDockEdge::Top, true) => (154.0, 24.0),
            (MiniDockEdge::Left | MiniDockEdge::Right, true) => (26.0, 134.0),
            (MiniDockEdge::Left | MiniDockEdge::Right, false) => (238.0, 214.0),
            (MiniDockEdge::Top, false) => (402.0, 72.0),
            (MiniDockEdge::Floating, _) => (402.0, 70.0),
        };

        let mut act_prev = false;
        let mut act_pp = false;
        let mut act_next = false;
        let mut act_mute = false;
        let mut act_seek: Option<f64> = None;
        let mut act_restore = false;
        let mut act_close = false;
        let mut new_edge: Option<MiniDockEdge> = None;
        let mut new_collapsed: Option<bool> = None;
        let mut toggle_hover_expand = false;
        let mut pointer_inside = false;

        let vp_id = egui::ViewportId::from_hash_of("localbooru_mini_player");
        let builder = egui::ViewportBuilder::default()
            .with_title("LocalBooru Mini")
            .with_decorations(false)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            .with_inner_size([logical_w, logical_h]);

        let (t_str, a_str) = if let Some(ref it) = cur_item {
            (
                it.display_title(),
                if !it.artist.is_empty() {
                    it.artist.clone()
                } else {
                    it.subtype.clone()
                },
            )
        } else {
            ("LocalBooru Плеер".to_string(), "Нет активного трека".to_string())
        };
        let frac = if active {
            (pos_sec / dur_sec).clamp(0.0, 1.0) as f32
        } else {
            0.0
        };

        ctx.show_viewport_immediate(vp_id, builder, |mctx, _class| {
            pal.apply_to_ctx(mctx);
            if mctx.input(|i| i.viewport().close_requested()) {
                act_close = true;
            }
            pointer_inside = mctx.input(|i| i.pointer.has_pointer());

            let rounding = match edge {
                MiniDockEdge::Floating => egui::Rounding::same(8.0),
                MiniDockEdge::Top => egui::Rounding { nw: 0.0, ne: 0.0, sw: 8.0, se: 8.0 },
                MiniDockEdge::Left => egui::Rounding { nw: 0.0, sw: 0.0, ne: 8.0, se: 8.0 },
                MiniDockEdge::Right => egui::Rounding { ne: 0.0, se: 0.0, nw: 8.0, sw: 8.0 },
            };
            let margin = if collapsed {
                egui::Margin::symmetric(4.0, 2.0)
            } else {
                egui::Margin::symmetric(8.0, 6.0)
            };

            egui::CentralPanel::default()
                .frame(
                    egui::Frame::none()
                        .fill(pal.bg_panel)
                        .stroke(Stroke::new(1.2_f32, pal.accent))
                        .rounding(rounding)
                        .inner_margin(margin),
                )
                .show(mctx, |ui| {
                    if collapsed && edge == MiniDockEdge::Top {
                        // AIMP Top-Edge Collapsed Pill
                        let (r, resp) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click());
                        if resp.hovered() {
                            mctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            if hover_expand {
                                new_collapsed = Some(false);
                            }
                        }
                        if resp.clicked() {
                            new_collapsed = Some(false);
                        }
                        let p = ui.painter();
                        let label = format!("🎵 {}  ▼", if playing { "▶" } else { "⏸" });
                        let g = p.layout_no_wrap(label, egui::FontId::proportional(11.5), pal.text_primary);
                        p.galley(egui::pos2(r.center().x - g.size().x * 0.5, r.top() + 1.0), g, Color32::WHITE);
                        // Slim progress bar at bottom of pill
                        let bar_y = r.bottom() - 3.0;
                        p.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(r.left() + 6.0, bar_y), egui::pos2(r.right() - 6.0, bar_y + 2.5)),
                            1.5,
                            pal.bg_elevated,
                        );
                        let fill_x = r.left() + 6.0 + frac * (r.width() - 12.0).max(0.0);
                        if fill_x > r.left() + 6.0 {
                            p.rect_filled(
                                egui::Rect::from_min_max(egui::pos2(r.left() + 6.0, bar_y), egui::pos2(fill_x, bar_y + 2.5)),
                                1.5,
                                pal.accent,
                            );
                        }
                    } else if collapsed && matches!(edge, MiniDockEdge::Left | MiniDockEdge::Right) {
                        // AIMP Side-Edge Collapsed Vertical Tab
                        let (r, resp) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click());
                        if resp.hovered() {
                            mctx.set_cursor_icon(egui::CursorIcon::PointingHand);
                            if hover_expand {
                                new_collapsed = Some(false);
                            }
                        }
                        if resp.clicked() {
                            new_collapsed = Some(false);
                        }
                        let p = ui.painter();
                        let g1 = p.layout_no_wrap("🎵".to_string(), egui::FontId::proportional(13.0), pal.accent);
                        p.galley(egui::pos2(r.center().x - g1.size().x * 0.5, r.top() + 8.0), g1, Color32::WHITE);
                        let g2 = p.layout_no_wrap(if playing { "▶" } else { "⏸" }.to_string(), egui::FontId::proportional(11.0), pal.text_primary);
                        p.galley(egui::pos2(r.center().x - g2.size().x * 0.5, r.center().y - g2.size().y * 0.5), g2, Color32::WHITE);
                        let arrow = if edge == MiniDockEdge::Left { "▶" } else { "◀" };
                        let g3 = p.layout_no_wrap(arrow.to_string(), egui::FontId::proportional(10.0), pal.text_muted);
                        p.galley(egui::pos2(r.center().x - g3.size().x * 0.5, r.bottom() - 20.0), g3, Color32::WHITE);

                        // Vertical progress bar along the inner edge
                        let bx = if edge == MiniDockEdge::Left { r.right() - 3.0 } else { r.left() + 0.5 };
                        let top_y = r.top() + 6.0;
                        let bot_y = r.bottom() - 6.0;
                        p.rect_filled(
                            egui::Rect::from_min_max(egui::pos2(bx, top_y), egui::pos2(bx + 2.5, bot_y)),
                            1.5,
                            pal.bg_elevated,
                        );
                        let fill_y = bot_y - frac * (bot_y - top_y).max(0.0);
                        if fill_y < bot_y {
                            p.rect_filled(
                                egui::Rect::from_min_max(egui::pos2(bx, fill_y), egui::pos2(bx + 2.5, bot_y)),
                                1.5,
                                pal.accent,
                            );
                        }
                    } else if matches!(edge, MiniDockEdge::Left | MiniDockEdge::Right) {
                        // Dedicated Vertical Side-Edge Expanded Layout (Left / Right)
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 5.0;
                            // Top controls strip
                            ui.horizontal(|ui| {
                                let col_arrow = if edge == MiniDockEdge::Left { "◀" } else { "▶" };
                                if ui
                                    .add_sized(Vec2::new(22.0, 22.0), egui::Button::new(col_arrow))
                                    .on_hover_text("Свернуть в язычок у края экрана")
                                    .clicked()
                                {
                                    new_collapsed = Some(true);
                                }
                                ui.menu_button(RichText::new("📌").size(12.0), |ui| {
                                    for e in [MiniDockEdge::Top, MiniDockEdge::Left, MiniDockEdge::Right, MiniDockEdge::Floating] {
                                        if ui.selectable_label(edge == e, e.label()).clicked() {
                                            new_edge = Some(e);
                                            ui.close_menu();
                                        }
                                    }
                                    ui.separator();
                                    let mut hv = hover_expand;
                                    if ui.checkbox(&mut hv, "Разворачивать по наведению").changed() {
                                        toggle_hover_expand = true;
                                    }
                                });
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if close_icon_button(ui, Vec2::new(22.0, 22.0), "Скрыть мини-плеер").clicked() {
                                        act_close = true;
                                    }
                                    if ui
                                        .add_sized(Vec2::new(22.0, 22.0), egui::Button::new(RichText::new("⤢").size(12.0)))
                                        .on_hover_text("Развернуть обратно в LocalBooru")
                                        .clicked()
                                    {
                                        act_restore = true;
                                    }
                                });
                            });

                            // Centered cover art
                            ui.vertical_centered(|ui| {
                                let (cov_rect, _) = ui.allocate_exact_size(Vec2::new(76.0, 76.0), egui::Sense::hover());
                                let p = ui.painter();
                                p.rect_filled(cov_rect, 8.0, pal.bg_surface);
                                if let Some(ref t) = cover_tex {
                                    p.with_clip_rect(cov_rect).image(
                                        t.id(),
                                        cov_rect,
                                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    let g = p.layout_no_wrap("🎵".to_string(), egui::FontId::proportional(28.0), pal.accent);
                                    p.galley(cov_rect.center() - g.size() * 0.5, g, Color32::WHITE);
                                }
                                p.rect_stroke(cov_rect, 8.0, Stroke::new(1.0_f32, pal.border));
                            });

                            // Title + Artist
                            ui.add(egui::Label::new(RichText::new(&t_str).strong().size(12.5).color(pal.text_primary)).truncate());
                            ui.add(egui::Label::new(RichText::new(&a_str).size(11.0).color(pal.text_secondary)).truncate());

                            // Seek bar
                            let bw = ui.available_width().max(80.0);
                            let (br, bresp) = ui.allocate_exact_size(Vec2::new(bw, 12.0), egui::Sense::click_and_drag());
                            let cy = br.center().y;
                            let bp = ui.painter();
                            bp.rect_filled(
                                egui::Rect::from_min_max(egui::pos2(br.left(), cy - 2.0), egui::pos2(br.right(), cy + 2.0)),
                                2.0,
                                pal.bg_elevated,
                            );
                            let kx = br.left() + frac * br.width();
                            if kx > br.left() {
                                bp.rect_filled(
                                    egui::Rect::from_min_max(egui::pos2(br.left(), cy - 2.0), egui::pos2(kx, cy + 2.0)),
                                    2.0,
                                    pal.accent,
                                );
                            }
                            if active && (bresp.clicked() || bresp.dragged()) {
                                if let Some(ptr) = bresp.interact_pointer_pos() {
                                    let nf = ((ptr.x - br.left()) / br.width().max(1.0)).clamp(0.0, 1.0) as f64;
                                    act_seek = Some(nf * dur_sec);
                                }
                            }

                            // Transport centered
                            ui.horizontal(|ui| {
                                let pad = ((ui.available_width() - 122.0) * 0.5).max(0.0);
                                if pad > 0.0 {
                                    ui.add_space(pad);
                                }
                                if ui.add_sized(Vec2::new(26.0, 26.0), egui::Button::new("⏮")).clicked() {
                                    act_prev = true;
                                }
                                let pp_lbl = if playing { "⏸" } else { "▶" };
                                if ui
                                    .add_sized(
                                        Vec2::new(34.0, 26.0),
                                        egui::Button::new(RichText::new(pp_lbl).color(pal.accent_text)).fill(pal.accent),
                                    )
                                    .clicked()
                                {
                                    act_pp = true;
                                }
                                if ui.add_sized(Vec2::new(26.0, 26.0), egui::Button::new("⏭")).clicked() {
                                    act_next = true;
                                }
                                let v_ico = if volume == 0 { "🔇" } else { "🔊" };
                                if ui.add_sized(Vec2::new(24.0, 26.0), egui::Button::new(v_ico).frame(false)).clicked() {
                                    act_mute = true;
                                }
                            });
                        });
                    } else {
                        // Horizontal Layout (Floating OR Top-Edge Expanded)
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 7.0;

                            let (cov_rect, cov_resp) = ui.allocate_exact_size(Vec2::new(44.0, 44.0), egui::Sense::drag());
                            if edge == MiniDockEdge::Floating && cov_resp.drag_started() {
                                mctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                            }
                            let p = ui.painter();
                            p.rect_filled(cov_rect, 6.0, pal.bg_surface);
                            if let Some(ref t) = cover_tex {
                                p.with_clip_rect(cov_rect).image(
                                    t.id(),
                                    cov_rect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                let g = p.layout_no_wrap("🎵".to_string(), egui::FontId::proportional(20.0), pal.accent);
                                p.galley(cov_rect.center() - g.size() * 0.5, g, Color32::WHITE);
                            }

                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let top_w = ui.available_width().max(180.0);

                                ui.allocate_ui_with_layout(
                                    Vec2::new(top_w, 34.0),
                                    egui::Layout::left_to_right(egui::Align::Center),
                                    |ui| {
                                        ui.spacing_mut().item_spacing.x = 3.5;
                                        let extra_btn = if edge == MiniDockEdge::Top { 26.0 } else { 0.0 };
                                        let title_w = (top_w - 182.0 - extra_btn).max(74.0);
                                        let (t_rect, t_resp) = ui.allocate_exact_size(Vec2::new(title_w, 32.0), egui::Sense::drag());
                                        if edge == MiniDockEdge::Floating && t_resp.drag_started() {
                                            mctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                                        }
                                        let tp = ui.painter();
                                        let tg = tp.layout_no_wrap(t_str.clone(), egui::FontId::proportional(12.5), pal.text_primary);
                                        tp.with_clip_rect(t_rect).galley(t_rect.min + Vec2::new(0.0, 1.0), tg, Color32::WHITE);
                                        let ag = tp.layout_no_wrap(a_str.clone(), egui::FontId::proportional(10.5), pal.text_secondary);
                                        tp.with_clip_rect(t_rect).galley(t_rect.min + Vec2::new(0.0, 17.0), ag, Color32::WHITE);

                                        if ui.add_sized(Vec2::new(24.0, 24.0), egui::Button::new("⏮")).clicked() {
                                            act_prev = true;
                                        }
                                        let pp_lbl = if playing { "⏸" } else { "▶" };
                                        if ui
                                            .add_sized(
                                                Vec2::new(28.0, 24.0),
                                                egui::Button::new(RichText::new(pp_lbl).color(pal.accent_text)).fill(pal.accent),
                                            )
                                            .clicked()
                                        {
                                            act_pp = true;
                                        }
                                        if ui.add_sized(Vec2::new(24.0, 24.0), egui::Button::new("⏭")).clicked() {
                                            act_next = true;
                                        }
                                        let v_ico = if volume == 0 { "🔇" } else { "🔊" };
                                        if ui.add_sized(Vec2::new(22.0, 24.0), egui::Button::new(v_ico).frame(false)).clicked() {
                                            act_mute = true;
                                        }
                                        // Edge dock menu (Top / Left / Right / Floating + Hover expand)
                                        ui.menu_button(RichText::new("📌").size(11.5), |ui| {
                                            ui.label(RichText::new("Край экрана").strong().small());
                                            for e in [MiniDockEdge::Top, MiniDockEdge::Left, MiniDockEdge::Right, MiniDockEdge::Floating] {
                                                if ui.selectable_label(edge == e, e.label()).clicked() {
                                                    new_edge = Some(e);
                                                    ui.close_menu();
                                                }
                                            }
                                            ui.separator();
                                            let mut hv = hover_expand;
                                            if ui.checkbox(&mut hv, "По наведению").changed() {
                                                toggle_hover_expand = true;
                                            }
                                        });
                                        if edge == MiniDockEdge::Top {
                                            if ui
                                                .add_sized(Vec2::new(22.0, 22.0), egui::Button::new("▲"))
                                                .on_hover_text("Свернуть в язычок у верхнего края")
                                                .clicked()
                                            {
                                                new_collapsed = Some(true);
                                            }
                                        }
                                        if ui
                                            .add_sized(Vec2::new(22.0, 22.0), egui::Button::new(RichText::new("⤢").size(12.0)))
                                            .on_hover_text("Развернуть обратно в LocalBooru")
                                            .clicked()
                                        {
                                            act_restore = true;
                                        }
                                        if close_icon_button(ui, Vec2::new(22.0, 22.0), "Скрыть мини-плеер").clicked() {
                                            act_close = true;
                                        }
                                    },
                                );

                                // Bottom slim seek bar + time
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    ui.label(RichText::new(format_duration(pos_sec)).monospace().size(10.0).color(pal.text_secondary));
                                    let bw = (ui.available_width() - 42.0).max(60.0);
                                    let (br, bresp) = ui.allocate_exact_size(Vec2::new(bw, 12.0), egui::Sense::click_and_drag());
                                    let cy = br.center().y;
                                    let bp = ui.painter();
                                    bp.rect_filled(
                                        egui::Rect::from_min_max(egui::pos2(br.left(), cy - 2.0), egui::pos2(br.right(), cy + 2.0)),
                                        2.0,
                                        pal.bg_elevated,
                                    );
                                    let kx = br.left() + frac * br.width();
                                    if kx > br.left() {
                                        bp.rect_filled(
                                            egui::Rect::from_min_max(egui::pos2(br.left(), cy - 2.0), egui::pos2(kx, cy + 2.0)),
                                            2.0,
                                            pal.accent,
                                        );
                                    }
                                    if active && (bresp.clicked() || bresp.dragged()) {
                                        if let Some(ptr) = bresp.interact_pointer_pos() {
                                            let nf = ((ptr.x - br.left()) / br.width().max(1.0)).clamp(0.0, 1.0) as f64;
                                            act_seek = Some(nf * dur_sec);
                                        }
                                    }
                                    ui.label(RichText::new(format_duration(dur_sec)).monospace().size(10.0).color(pal.text_muted));
                                });
                            });
                        });
                    }
                });
        });

        if !self.mini_noactivate_applied {
            if win_tray::apply_noactivate_topmost("LocalBooru Mini") {
                self.mini_noactivate_applied = true;
            }
        }
        if let Some(ne) = new_edge {
            self.mini_dock_edge = ne;
            self.mini_collapsed = ne != MiniDockEdge::Floating && self.mini_collapsed;
            self.mini_last_geom = (0, 0, 0, 0);
        }
        if let Some(nc) = new_collapsed {
            self.mini_collapsed = nc;
            self.mini_hover_left_at = None;
        }
        if toggle_hover_expand {
            self.mini_hover_expand = !self.mini_hover_expand;
        }

        // Auto-collapse on mouse leave when hover-expand is enabled
        if self.mini_hover_expand && self.mini_dock_edge != MiniDockEdge::Floating && !self.mini_collapsed {
            if pointer_inside {
                self.mini_hover_left_at = None;
            } else {
                let left_at = *self.mini_hover_left_at.get_or_insert_with(Instant::now);
                if left_at.elapsed() >= Duration::from_millis(450) {
                    self.mini_collapsed = true;
                    self.mini_hover_left_at = None;
                } else {
                    ctx.request_repaint_after(Duration::from_millis(80));
                }
            }
        }

        // Apply exact Win32 edge-docked geometry (pixel-accurate across DPI!)
        let cur_edge = self.mini_dock_edge;
        let cur_col = self.mini_collapsed && cur_edge != MiniDockEdge::Floating;
        let (lw, lh): (f32, f32) = match (cur_edge, cur_col) {
            (MiniDockEdge::Top, true) => (154.0, 24.0),
            (MiniDockEdge::Left | MiniDockEdge::Right, true) => (26.0, 134.0),
            (MiniDockEdge::Left | MiniDockEdge::Right, false) => (238.0, 214.0),
            (MiniDockEdge::Top, false) => (402.0, 72.0),
            (MiniDockEdge::Floating, _) => (402.0, 70.0),
        };
        if cur_edge != MiniDockEdge::Floating {
            let ppp = ctx.pixels_per_point().max(1.0);
            let pw = (lw * ppp).round() as i32;
            let ph = (lh * ppp).round() as i32;
            let (wl, wt, wr, wb) = win_tray::primary_work_area_px();
            let (px, py) = match cur_edge {
                MiniDockEdge::Top => (wl + (wr - wl - pw) / 2, wt),
                MiniDockEdge::Left => (wl, wt + (wb - wt - ph) / 2),
                MiniDockEdge::Right => (wr - pw, wt + (wb - wt - ph) / 2),
                MiniDockEdge::Floating => (wl + 40, wt + 40),
            };
            let geom = (px, py, pw, ph);
            if geom != self.mini_last_geom {
                if win_tray::move_resize_topmost_px("LocalBooru Mini", px, py, pw, ph) {
                    self.mini_last_geom = geom;
                }
            }
        }
        if act_prev {
            self.play_next_audio(-1, false);
        } else if act_next {
            self.play_next_audio(1, false);
        } else if act_pp {
            if self.audio_mpv.active {
                self.audio_mpv.toggle_pause();
            } else if let Some(first) = self.audio_queue.first().cloned() {
                self.play_audio_item(first, None);
            }
        } else if act_mute {
            let nv = if self.audio_mpv.volume == 0 { 80 } else { 0 };
            self.audio_mpv.set_volume(nv);
        } else if let Some(t) = act_seek {
            self.audio_mpv.seek_absolute(t);
        }
        if act_restore {
            self.auto_mini_outside_audio = false;
            self.show_audio_drawer = true;
            self.expand_from_mini_player();
        }
        if act_close {
            self.show_mini_player = false;
            self.auto_mini_outside_audio = false;
            self.mini_noactivate_applied = false;
        }
    }

    fn draw_audio_central(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut need_search = false;
        let mut need_facets = false;
        let prev_snap = self.capture_snapshot();

        let is_asmr_audio = self.section_filter == SectionFilter::Asmr;
        // Compact AIMP Library Header Bar
        egui::Frame::none()
            .fill(Color32::from_rgb(22, 24, 36))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(40, 44, 64)))
            .rounding(8.0)
            .inner_margin(egui::Margin::symmetric(10.0, 6.0))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let mut crumb = String::from(if is_asmr_audio { "🎧 ASMR • Аудио" } else { "🎵 Аудио" });
                    if is_asmr_audio {
                        if !self.asmr_subcat.is_empty() {
                            crumb.push_str("  ›  ");
                            crumb.push_str(&self.asmr_subcat);
                        }
                        if !self.asmr_author_filter.is_empty() {
                            crumb.push_str("  ›  ");
                            crumb.push_str(&self.asmr_author_filter);
                        }
                    } else {
                        if !self.audio_subcat.is_empty() {
                            crumb.push_str("  ›  ");
                            crumb.push_str(&self.audio_subcat);
                        }
                        if !self.audio_artist_filter.is_empty() {
                            crumb.push_str("  ›  ");
                            crumb.push_str(&self.audio_artist_filter);
                        }
                        if !self.audio_album_filter.is_empty() {
                            crumb.push_str("  ›  ");
                            crumb.push_str(&self.audio_album_filter);
                        }
                    }
                    ui.label(RichText::new(crumb).strong().size(14.0).color(Color32::from_rgb(220, 228, 252)));

                    let has_flt = if is_asmr_audio {
                        !self.asmr_subcat.is_empty() || !self.asmr_author_filter.is_empty()
                    } else {
                        !self.audio_subcat.is_empty()
                            || !self.audio_artist_filter.is_empty()
                            || !self.audio_album_filter.is_empty()
                    };
                    if has_flt {
                        if ui.small_button("× Сбросить фильтр").clicked() {
                            if is_asmr_audio {
                                self.asmr_subcat.clear();
                                self.asmr_author_filter.clear();
                                self.refresh_asmr_authors();
                            } else {
                                self.audio_subcat.clear();
                                self.audio_artist_filter.clear();
                                self.audio_album_filter.clear();
                                need_facets = true;
                            }
                            need_search = true;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 5.0;
                        if !is_asmr_audio {
                            let old_view = self.audio_view;
                            ui.selectable_value(&mut self.audio_view, AudioViewMode::Albums, "💿 Альбомы");
                            ui.selectable_value(&mut self.audio_view, AudioViewMode::TrackList, "☰ Список");
                            if self.audio_view != old_view {
                                self.push_nav_snapshot(prev_snap.clone());
                            }
                        }
                        let show_grouping_ui =
                            (is_asmr_audio || self.audio_view == AudioViewMode::TrackList) && self.sort_mode == SortMode::Default;
                        if show_grouping_ui {
                            if self.audio_group_by_artist {
                                if ui.small_button("⊞").on_hover_text("Развернуть все группы").clicked() {
                                    self.collapsed_audio_groups.clear();
                                }
                                if ui.small_button("⊟").on_hover_text("Свернуть все группы").clicked() {
                                    for it in &self.results {
                                        let gkey = if !it.artist.is_empty() {
                                            it.artist.clone()
                                        } else if !it.subtype.is_empty() {
                                            it.subtype.clone()
                                        } else {
                                            "Без исполнителя".to_string()
                                        };
                                        self.collapsed_audio_groups.insert(gkey);
                                    }
                                }
                            }
                            if ui
                                .selectable_label(self.audio_group_by_artist, "📂 Группы")
                                .on_hover_text("Группировать и сворачивать треки по исполнителям")
                                .clicked()
                            {
                                self.audio_group_by_artist = !self.audio_group_by_artist;
                                need_search = true;
                            }
                        }
                        if !self.results.is_empty() {
                            if ui.button("🔀 Перемешать").clicked() {
                                self.audio_shuffle = true;
                                let q = self.results.clone();
                                let idx = SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map(|d| d.subsec_nanos() as usize % q.len())
                                    .unwrap_or(0);
                                let first = q[idx].clone();
                                self.play_audio_item(first, Some(q));
                            }
                            if ui
                                .add(egui::Button::new(RichText::new("▶ Играть всё").color(Color32::WHITE)).fill(Color32::from_rgb(45, 92, 186)))
                                .clicked()
                            {
                                let q = self.results.clone();
                                if let Some(first) = q.first().cloned() {
                                    self.play_audio_item(first, Some(q));
                                }
                            }
                        }
                    });
                });
            });

        ui.add_space(6.0);

        // Mode 1: Albums Cover Grid (only for Music/Audio section)
        if !is_asmr_audio && self.audio_view == AudioViewMode::Albums {
            if ctx.input(|i| i.modifiers.ctrl || i.modifiers.command) {
                let sy = ctx.input(|i| i.raw_scroll_delta.y);
                if sy.abs() > 0.1 {
                    let delta = if sy > 0.0 { 16.0 } else { -16.0 };
                    self.grid_card_target = (self.grid_card_target + delta).clamp(145.0, 320.0);
                }
            }
            let q_low = self.active_query.to_lowercase();
            let albums: Vec<AlbumFacet> = self
                .audio_facets
                .albums
                .iter()
                .filter(|a| {
                    q_low.is_empty()
                        || a.album.to_lowercase().contains(&q_low)
                        || a.artist.to_lowercase().contains(&q_low)
                })
                .cloned()
                .collect();

            let avail_w = (ui.available_width() - 4.0).max(160.0);
            let gap = 10.0_f32;
            let cols = (((avail_w + gap) / (self.grid_card_target + gap)).floor() as usize).max(2);
            let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor().max(130.0);
            let cov_h = (card_w - 8.0).clamp(120.0, 290.0);
            let card_h = cov_h + 44.0;
            let mut chosen_album: Option<String> = None;

            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                for chunk_start in (0..albums.len()).step_by(cols) {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for al in &albums[chunk_start..(chunk_start + cols).min(albums.len())] {
                            let tex = self.request_album_thumb(al);
                            let (card_rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), egui::Sense::click());
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            if resp.clicked() {
                                chosen_album = Some(al.album.clone());
                            }
                            let painter = ui.painter();
                            let bg = if hovered { Color32::from_rgb(32, 36, 56) } else { Color32::from_rgb(23, 25, 38) };
                            let border = if hovered { Color32::from_rgb(137, 180, 250) } else { Color32::from_rgb(42, 46, 66) };
                            painter.rect(card_rect, 8.0, bg, Stroke::new(if hovered { 1.4_f32 } else { 1.0_f32 }, border));

                            let thumb_rect = egui::Rect::from_min_size(card_rect.min + Vec2::new(4.0, 4.0), Vec2::new(card_w - 8.0, cov_h));
                            painter.rect_filled(thumb_rect, 6.0, Color32::from_rgb(16, 17, 27));
                            if let Some(t) = tex {
                                let ts = t.size_vec2();
                                let sc = (thumb_rect.width() / ts.x).max(thumb_rect.height() / ts.y);
                                let img_r = egui::Rect::from_center_size(thumb_rect.center(), ts * sc);
                                painter.with_clip_rect(thumb_rect).image(
                                    t.id(),
                                    img_r,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                let gal = painter.layout_no_wrap("💿".to_string(), egui::FontId::proportional(42.0), Color32::from_rgb(90, 98, 130));
                                painter.galley(thumb_rect.center() - gal.size() * 0.5, gal, Color32::WHITE);
                            }

                            // Track count pill
                            let pill = format!("{} тр.", al.cnt);
                            let pgal = painter.layout_no_wrap(pill, egui::FontId::proportional(11.0), Color32::from_rgb(166, 227, 161));
                            let psz = pgal.size() + Vec2::new(10.0, 4.0);
                            let pr = egui::Rect::from_min_size(thumb_rect.left_top() + Vec2::new(5.0, 5.0), psz);
                            painter.rect_filled(pr, 5.0, Color32::from_rgba_unmultiplied(15, 17, 28, 215));
                            painter.galley(pr.min + Vec2::new(5.0, 2.0), pgal, Color32::WHITE);

                            // Album title + artist
                            let t_rect = egui::Rect::from_min_max(
                                egui::pos2(card_rect.left() + 7.0, thumb_rect.bottom() + 4.0),
                                egui::pos2(card_rect.right() - 7.0, thumb_rect.bottom() + 21.0),
                            );
                            let tgal = painter.layout_no_wrap(al.album.clone(), egui::FontId::proportional(12.5), Color32::from_rgb(230, 236, 255));
                            painter.with_clip_rect(t_rect).galley(t_rect.min, tgal, Color32::WHITE);

                            let a_rect = egui::Rect::from_min_max(
                                egui::pos2(card_rect.left() + 7.0, thumb_rect.bottom() + 22.0),
                                egui::pos2(card_rect.right() - 7.0, card_rect.bottom() - 3.0),
                            );
                            let agal = painter.layout_no_wrap(al.artist.clone(), egui::FontId::proportional(11.0), Color32::from_rgb(147, 155, 184));
                            painter.with_clip_rect(a_rect).galley(a_rect.min, agal, Color32::WHITE);
                        }
                    });
                }
            });

            if let Some(alb) = chosen_album {
                self.push_nav_snapshot(prev_snap);
                self.audio_album_filter = alb;
                self.audio_view = AudioViewMode::TrackList;
                self.run_search(ctx);
                return;
            }
            if need_facets {
                self.refresh_audio_facets(ctx);
            }
            if need_search {
                self.push_nav_snapshot(prev_snap);
                self.run_search(ctx);
            }
            return;
        }

        // Mode 2: AIMP-style Compact Tracklist Table
        let avail_w = ui.available_width().max(400.0);
        let col_num = 34.0_f32;
        let col_cov = 36.0_f32;
        let col_fav = 30.0_f32;
        let col_dur = 58.0_f32;
        let col_codec = 96.0_f32;
        let flex_w = (avail_w - col_num - col_cov - col_fav - col_dur - col_codec - 36.0).max(160.0);
        let col_title = (flex_w * 0.46).max(110.0);
        let col_artist = (flex_w * 0.27).max(60.0);
        let col_album = (flex_w * 0.27).max(60.0);

        // Header row
        let (hdr_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, 24.0), egui::Sense::hover());
        let hp = ui.painter();
        hp.rect_filled(hdr_rect, 4.0, Color32::from_rgb(22, 24, 36));
        let hfont = egui::FontId::proportional(11.5);
        let hcol = Color32::from_rgb(138, 146, 178);
        let mut hx = hdr_rect.left() + 8.0;
        let hcy = hdr_rect.center().y;
        let album_col_hdr = if is_asmr_audio { "Раздел" } else { "Альбом" };
        for (txt, w) in [
            ("#", col_num),
            ("", col_cov),
            ("Трек", col_title),
            (if is_asmr_audio { "Автор" } else { "Исполнитель" }, col_artist),
            (album_col_hdr, col_album),
            ("Формат", col_codec),
            ("Время", col_dur),
            ("★", col_fav),
        ] {
            if !txt.is_empty() {
                let g = hp.layout_no_wrap(txt.to_string(), hfont.clone(), hcol);
                hp.galley(egui::pos2(hx, hcy - g.size().y * 0.5), g, Color32::WHITE);
            }
            hx += w;
        }
        ui.add_space(3.0);

        let cur_playing_id = self
            .audio_queue_idx
            .and_then(|i| self.audio_queue.get(i))
            .map(|it| it.id)
            .filter(|_| self.audio_mpv.active);

        let items = self.results.clone();
        let use_groups = self.audio_group_by_artist && self.sort_mode == SortMode::Default;

        enum AudioRow {
            GroupHeader {
                key: String,
                count: usize,
                total_dur: f64,
                start_idx: usize,
                end_idx: usize,
                collapsed: bool,
            },
            Track {
                idx: usize,
                display_num: usize,
            },
        }

        let mut visible_rows: Vec<AudioRow> = Vec::with_capacity(items.len() + 64);
        if use_groups {
            let mut i = 0usize;
            while i < items.len() {
                let gkey = if !items[i].artist.is_empty() {
                    items[i].artist.clone()
                } else if !items[i].subtype.is_empty() {
                    items[i].subtype.clone()
                } else {
                    "Без исполнителя".to_string()
                };
                let gkey_low = gkey.to_lowercase();
                let start = i;
                let mut total_dur = 0.0;
                while i < items.len() {
                    let k = if !items[i].artist.is_empty() {
                        items[i].artist.as_str()
                    } else if !items[i].subtype.is_empty() {
                        items[i].subtype.as_str()
                    } else {
                        "Без исполнителя"
                    };
                    if k.to_lowercase() != gkey_low {
                        break;
                    }
                    total_dur += items[i].duration_sec;
                    i += 1;
                }
                let collapsed = self.collapsed_audio_groups.contains(&gkey);
                visible_rows.push(AudioRow::GroupHeader {
                    key: gkey,
                    count: i - start,
                    total_dur,
                    start_idx: start,
                    end_idx: i,
                    collapsed,
                });
                if !collapsed {
                    for (local_n, idx) in (start..i).enumerate() {
                        visible_rows.push(AudioRow::Track {
                            idx,
                            display_num: local_n + 1,
                        });
                    }
                }
            }
        } else {
            for idx in 0..items.len() {
                visible_rows.push(AudioRow::Track {
                    idx,
                    display_num: idx + 1,
                });
            }
        }

        let mut clicked_play: Option<usize> = None;
        let mut clicked_play_range: Option<(usize, usize)> = None;
        let mut clicked_toggle_group: Option<String> = None;
        let mut clicked_fav: Option<i64> = None;
        let mut clicked_artist: Option<String> = None;
        let mut clicked_album: Option<String> = None;

        // Match outer item_spacing.y to row allocation so show_rows leaves ZERO bottom gap!
        ui.spacing_mut().item_spacing.y = 2.0;
        let scroll_out = egui::ScrollArea::vertical()
            .id_salt("audio_tracklist_scroll")
            .auto_shrink([false, false])
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show_rows(ui, 34.0, visible_rows.len(), |ui, row_range| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let row_w = (ui.available_width() - 2.0).max(360.0);
                for r_idx in row_range {
                    match &visible_rows[r_idx] {
                        AudioRow::GroupHeader {
                            key,
                            count,
                            total_dur,
                            start_idx,
                            end_idx,
                            collapsed,
                        } => {
                            let (rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 34.0), egui::Sense::click());
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }
                            let p = ui.painter();
                            let bg = if hovered {
                                Color32::from_rgb(38, 43, 66)
                            } else {
                                Color32::from_rgb(28, 31, 48)
                            };
                            p.rect_filled(rect, 5.0, bg);
                            // Left AIMP accent stripe
                            let stripe = egui::Rect::from_min_max(
                                rect.min,
                                egui::pos2(rect.left() + 3.0, rect.bottom()),
                            );
                            p.rect_filled(stripe, 2.0, Color32::from_rgb(137, 180, 250));

                            let cy = rect.center().y;
                            let chev = if *collapsed { "▶" } else { "▼" };
                            let cgal = p.layout_no_wrap(chev.to_string(), egui::FontId::proportional(11.0), Color32::from_rgb(137, 180, 250));
                            p.galley(egui::pos2(rect.left() + 10.0, cy - cgal.size().y * 0.5), cgal, Color32::WHITE);

                            let play_btn_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.right() - 20.0, cy),
                                Vec2::new(26.0, 22.0),
                            );
                            let play_hovered = resp.hover_pos().map_or(false, |pos| play_btn_rect.contains(pos));
                            p.rect_filled(
                                play_btn_rect,
                                4.0,
                                if play_hovered {
                                    Color32::from_rgb(56, 108, 212)
                                } else {
                                    Color32::from_rgb(40, 46, 70)
                                },
                            );
                            let pgal = p.layout_no_wrap("▶".to_string(), egui::FontId::proportional(11.0), Color32::WHITE);
                            p.galley(play_btn_rect.center() - pgal.size() * 0.5, pgal, Color32::WHITE);

                            let meta_txt = format!("{} тр.  •  {}", count, format_duration(*total_dur));
                            let mgal = p.layout_no_wrap(meta_txt, egui::FontId::monospace(11.0), Color32::from_rgb(156, 164, 194));
                            let meta_x = (play_btn_rect.left() - mgal.size().x - 12.0).max(rect.left() + 160.0);
                            p.galley(egui::pos2(meta_x, cy - mgal.size().y * 0.5), mgal, Color32::WHITE);

                            let title_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 26.0, rect.top()),
                                egui::pos2((meta_x - 10.0).max(rect.left() + 80.0), rect.bottom()),
                            );
                            let ngal = p.layout_no_wrap(key.clone(), egui::FontId::proportional(13.5), Color32::from_rgb(232, 238, 255));
                            p.with_clip_rect(title_rect).galley(
                                egui::pos2(title_rect.left(), cy - ngal.size().y * 0.5),
                                ngal,
                                Color32::WHITE,
                            );

                            if resp.clicked() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    if play_btn_rect.contains(pos) {
                                        clicked_play_range = Some((*start_idx, *end_idx));
                                    } else {
                                        clicked_toggle_group = Some(key.clone());
                                    }
                                } else {
                                    clicked_toggle_group = Some(key.clone());
                                }
                            }
                        }
                        AudioRow::Track { idx, display_num } => {
                            let idx = *idx;
                            let item = &items[idx];
                            let is_playing = cur_playing_id == Some(item.id);
                            let tex = self.request_thumb(item);
                            let (row_rect, resp) = ui.allocate_exact_size(Vec2::new(row_w, 34.0), egui::Sense::click());
                            let hovered = resp.hovered();
                            if hovered {
                                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                            }

                            let bg = if is_playing {
                                Color32::from_rgb(36, 58, 108)
                            } else if hovered {
                                Color32::from_rgb(31, 34, 52)
                            } else if display_num % 2 == 0 {
                                Color32::from_rgb(20, 22, 34)
                            } else {
                                Color32::from_rgb(17, 18, 28)
                            };
                            let painter = ui.painter();
                            painter.rect_filled(row_rect, 5.0, bg);
                            if is_playing {
                                painter.rect_stroke(row_rect, 5.0, Stroke::new(1.0_f32, Color32::from_rgb(137, 180, 250)));
                            }

                            let mut x = row_rect.left() + 8.0;
                            let cy = row_rect.center().y;

                            // Track # or playing indicator
                            let num_txt = if is_playing {
                                if self.audio_mpv.playing { "▶".to_string() } else { "⏸".to_string() }
                            } else {
                                format!("{}", display_num)
                            };
                            let num_col = if is_playing { Color32::from_rgb(137, 180, 250) } else { Color32::from_rgb(122, 129, 158) };
                            let ngal = painter.layout_no_wrap(num_txt, egui::FontId::monospace(11.5), num_col);
                            painter.galley(egui::pos2(x, cy - ngal.size().y * 0.5), ngal, Color32::WHITE);
                            x += col_num;

                            // Mini 28x28 cover
                            let crect = egui::Rect::from_center_size(egui::pos2(x + 14.0, cy), Vec2::new(28.0, 28.0));
                            painter.rect_filled(crect, 4.0, Color32::from_rgb(28, 30, 46));
                            if let Some(t) = tex {
                                painter.with_clip_rect(crect).image(
                                    t.id(),
                                    crect,
                                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                    Color32::WHITE,
                                );
                            } else {
                                let igal = painter.layout_no_wrap("🎵".to_string(), egui::FontId::proportional(13.0), Color32::from_rgb(116, 128, 168));
                                painter.galley(crect.center() - igal.size() * 0.5, igal, Color32::WHITE);
                            }
                            x += col_cov;

                            // Title
                            let title_rect = egui::Rect::from_min_max(egui::pos2(x, row_rect.top()), egui::pos2(x + col_title - 8.0, row_rect.bottom()));
                            let tcol = if is_playing { Color32::from_rgb(154, 196, 255) } else { Color32::from_rgb(225, 232, 252) };
                            let tgal = painter.layout_no_wrap(item.display_title(), egui::FontId::proportional(13.0), tcol);
                            painter.with_clip_rect(title_rect).galley(egui::pos2(x, cy - tgal.size().y * 0.5), tgal, Color32::WHITE);
                            x += col_title;

                            // Artist
                            let artist_rect = egui::Rect::from_min_max(egui::pos2(x, row_rect.top()), egui::pos2(x + col_artist - 8.0, row_rect.bottom()));
                            let artist_txt = if !item.artist.is_empty() { &item.artist } else { &item.subtype };
                            let agal = painter.layout_no_wrap(artist_txt.clone(), egui::FontId::proportional(12.0), Color32::from_rgb(176, 184, 212));
                            painter.with_clip_rect(artist_rect).galley(egui::pos2(x, cy - agal.size().y * 0.5), agal, Color32::WHITE);
                            x += col_artist;

                            // Album (or Subtype in ASMR Audio)
                            let album_rect = egui::Rect::from_min_max(egui::pos2(x, row_rect.top()), egui::pos2(x + col_album - 8.0, row_rect.bottom()));
                            let col3_txt = if is_asmr_audio {
                                item.subtype.clone()
                            } else {
                                item.album.clone()
                            };
                            let col3_color = if is_asmr_audio && item.subtype == "Аудиохорни" {
                                Color32::from_rgb(243, 139, 168)
                            } else if is_asmr_audio && item.subtype == "Исходники" {
                                Color32::from_rgb(249, 226, 175)
                            } else {
                                Color32::from_rgb(138, 146, 176)
                            };
                            let algal = painter.layout_no_wrap(col3_txt, egui::FontId::proportional(12.0), col3_color);
                            painter.with_clip_rect(album_rect).galley(egui::pos2(x, cy - algal.size().y * 0.5), algal, Color32::WHITE);
                            x += col_album;

                            // Codec + bitrate pill
                            let ctxt = if !item.audio_codec.is_empty() {
                                if item.bitrate_kbps > 0 {
                                    format!("{} {}k", item.audio_codec.to_uppercase(), item.bitrate_kbps)
                                } else {
                                    item.audio_codec.to_uppercase()
                                }
                            } else {
                                String::new()
                            };
                            if !ctxt.is_empty() {
                                let ccol = if item.audio_codec == "flac" || item.audio_codec.starts_with("pcm") || item.audio_codec == "wav" {
                                    Color32::from_rgb(166, 227, 161)
                                } else {
                                    Color32::from_rgb(203, 166, 247)
                                };
                                let cgal = painter.layout_no_wrap(ctxt, egui::FontId::monospace(10.5), ccol);
                                let pill_r = egui::Rect::from_min_size(egui::pos2(x, cy - 9.0), cgal.size() + Vec2::new(8.0, 4.0));
                                painter.rect_filled(pill_r, 4.0, Color32::from_rgb(30, 32, 48));
                                painter.galley(pill_r.min + Vec2::new(4.0, 2.0), cgal, Color32::WHITE);
                            }
                            x += col_codec;

                            // Duration
                            let dgal = painter.layout_no_wrap(format_duration(item.duration_sec), egui::FontId::monospace(11.5), Color32::from_rgb(166, 173, 200));
                            painter.galley(egui::pos2(x, cy - dgal.size().y * 0.5), dgal, Color32::WHITE);
                            x += col_dur;

                            // Favorite star hit area
                            let fav_rect = egui::Rect::from_min_max(egui::pos2(x - 4.0, row_rect.top()), egui::pos2(row_rect.right(), row_rect.bottom()));
                            let fcol = if item.favorite != 0 { Color32::from_rgb(249, 226, 175) } else { Color32::from_rgb(98, 104, 132) };
                            let fgal = painter.layout_no_wrap(if item.favorite != 0 { "★" } else { "☆" }.to_string(), egui::FontId::proportional(14.0), fcol);
                            painter.galley(egui::pos2(x, cy - fgal.size().y * 0.5), fgal, Color32::WHITE);

                            if resp.clicked() {
                                if let Some(pos) = resp.interact_pointer_pos() {
                                    if fav_rect.contains(pos) {
                                        clicked_fav = Some(item.id);
                                    } else {
                                        clicked_play = Some(idx);
                                    }
                                } else {
                                    clicked_play = Some(idx);
                                }
                            }
                            resp.context_menu(|ui| {
                                if ui.button("▶ Играть трек").clicked() {
                                    clicked_play = Some(idx);
                                    ui.close_menu();
                                }
                                if !item.artist.is_empty() && ui.button(format!("🎤 Все треки: {}", item.artist)).clicked() {
                                    clicked_artist = Some(item.artist.clone());
                                    ui.close_menu();
                                }
                                if !is_asmr_audio && !item.album.is_empty() && ui.button(format!("💿 Альбом: {}", item.album)).clicked() {
                                    clicked_album = Some(item.album.clone());
                                    ui.close_menu();
                                }
                                ui.separator();
                                self.show_context_menu(ui, idx, item, ctx);
                            });
                        }
                    }
                }
            });

        if self.results.len() < self.total_count {
            let near_bottom = scroll_out.state.offset.y + scroll_out.inner_rect.height() >= scroll_out.content_size.y - 350.0;
            if near_bottom {
                self.load_more(ctx);
            }
        }

        if let Some(gkey) = clicked_toggle_group {
            if !self.collapsed_audio_groups.remove(&gkey) {
                self.collapsed_audio_groups.insert(gkey);
            }
        }
        if let Some((s, e)) = clicked_play_range {
            if s < e && e <= self.results.len() {
                let grp_q = self.results[s..e].to_vec();
                if let Some(first) = grp_q.first().cloned() {
                    self.play_audio_item(first, Some(grp_q));
                }
            }
        }
        if let Some(id) = clicked_fav {
            self.toggle_favorite_by_id(id);
        }
        if let Some(idx) = clicked_play {
            if let Some(it) = self.results.get(idx).cloned() {
                let q = self.results.clone();
                self.play_audio_item(it, Some(q));
            }
        }
        if let Some(art) = clicked_artist {
            self.push_nav_snapshot(prev_snap.clone());
            if is_asmr_audio {
                self.asmr_author_filter = art;
            } else {
                self.audio_artist_filter = art;
                self.audio_album_filter.clear();
            }
            need_search = true;
        }
        if let Some(alb) = clicked_album {
            self.push_nav_snapshot(prev_snap.clone());
            self.audio_album_filter = alb;
            need_search = true;
        }
        if need_facets {
            self.refresh_audio_facets(ctx);
        }
        if need_search {
            self.run_search(ctx);
        }
    }
}

impl eframe::App for LocalBooruApp {
    fn on_exit(&mut self, gl: Option<&eframe::glow::Context>) {
        self.save_current_watch_pos();
        self.save_current_audio_pos();
        self.tray.shutdown();
        self.mpv.shutdown(gl);
        self.audio_mpv.shutdown();
        let state = if self.is_fullscreen {
            "fullscreen"
        } else if self.was_maximized {
            "maximized"
        } else {
            "normal"
        };
        let _ = fs::write(window_state_path(), state);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_bg(ctx);
        self.poll_images(ctx);
        self.mpv.poll();
        self.audio_mpv.poll();
        self.poll_tray(ctx);
        self.draw_mini_player_viewport(ctx);

        // Periodically save video watch progress (~5s)
        if self.mpv.playing && self.last_history_save.elapsed() >= Duration::from_secs(5) {
            self.last_history_save = Instant::now();
            self.save_current_watch_pos();
        }

        // Periodically save long audio progress (~5s) & smooth dock seek bar repaint
        if self.audio_mpv.playing {
            ctx.request_repaint_after(Duration::from_millis(60));
            if self.last_audio_history_save.elapsed() >= Duration::from_secs(5) {
                self.last_audio_history_save = Instant::now();
                self.save_current_audio_pos();
            }
        }

        // Пока идёт фоновая доиндексация — регулярно перерисовываем полоску прогресса,
        // даже если этапов между JSON-строками пауза (загрузка модели и т.п.)
        if self.enrich_running {
            ctx.request_repaint_after(Duration::from_millis(150));
        }

        // Auto-advance background AIMP audio queue when track finishes
        if self.audio_mpv.track_finished {
            self.play_next_audio(1, true);
        }

        // Auto-advance to next episode when a series episode finishes
        if self.mpv.eof_triggered && !self.series_episodes.is_empty() {
            if let Some(sel) = self.selected_idx {
                if let Some(cur) = self.results.get(sel) {
                    if let Some(pos) = self.series_episodes.iter().position(|e| e.id == cur.id) {
                        if let Some(next_ep) = self.series_episodes.get(pos + 1).cloned() {
                            self.results[sel] = next_ep;
                            self.select_item(sel, ctx);
                        }
                    }
                }
            }
        }

        let (moved, any_ptr, cur_pos) = ctx.input(|i| {
            (
                i.pointer.delta().length_sq() > 1.5,
                i.pointer.any_down() || i.pointer.any_released(),
                i.pointer.latest_pos(),
            )
        });
        if moved || any_ptr {
            self.last_mouse_activity = Instant::now();
        }
        self.prev_pointer_pos = cur_pos;
        if !self.is_fullscreen {
            if let Some(m) = ctx.input(|i| i.viewport().maximized) {
                self.was_maximized = m;
            }
        }

        // Global F11 fullscreen toggle
        if ctx.input(|i| i.key_pressed(egui::Key::F11)) {
            let next = !self.is_fullscreen;
            self.set_fullscreen(ctx, next);
        }

        // Global Back / Forward navigation (Mouse side buttons Extra1/Extra2 or Alt+Left/Right)
        let nav_back_pressed = ctx.input(|i| {
            i.pointer.button_clicked(egui::PointerButton::Extra1)
                || (i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft))
        });
        let nav_fwd_pressed = ctx.input(|i| {
            i.pointer.button_clicked(egui::PointerButton::Extra2)
                || (i.modifiers.alt && i.key_pressed(egui::Key::ArrowRight))
        });
        if nav_back_pressed && !self.nav_back.is_empty() {
            self.navigate_back(ctx);
        } else if nav_fwd_pressed && !self.nav_forward.is_empty() {
            self.navigate_forward(ctx);
        }

        // Keyboard shortcuts in lightbox (only when not typing in a text box)
        let typing = ctx.wants_keyboard_input();
        // Global Space toggles background audio dock when not typing and not viewing a video
        let viewing_video = self
            .selected_idx
            .and_then(|i| self.results.get(i))
            .map(|it| it.media_type == "video")
            .unwrap_or(false);
        if !typing && !viewing_video && self.audio_mpv.active && self.confirm_delete_idx.is_none() {
            if ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                let was_playing = self.audio_mpv.playing;
                self.audio_mpv.toggle_pause();
                self.show_hud(if was_playing { "⏸ Аудио на паузе" } else { "▶ Аудио играет" });
            }
        }

        if let Some(sel) = self.selected_idx {
            if !typing && self.confirm_delete_idx.is_none() {
                let is_video = self.results.get(sel).map(|i| i.media_type == "video").unwrap_or(false);
                let shift = ctx.input(|i| i.modifiers.shift);

                if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    if self.is_fullscreen {
                        self.set_fullscreen(ctx, false);
                    } else {
                        self.save_current_watch_pos();
                        self.selected_idx = None;
                        self.mpv.stop();
                    }
                } else if is_video && ctx.input(|i| i.key_pressed(egui::Key::Space)) {
                    let was_playing = self.mpv.playing;
                    self.mpv.toggle_pause();
                    self.show_hud(if was_playing { "⏸ Пауза" } else { "▶ Воспроизведение" });
                } else if is_video && ctx.input(|i| i.key_pressed(egui::Key::M)) {
                    let next = if self.mpv.volume == 0 { 80 } else { 0 };
                    self.mpv.set_volume(next);
                    self.show_hud(if next == 0 { "🔇 Без звука".to_string() } else { format!("🔊 {}%", next) });
                } else if ctx.input(|i| i.key_pressed(egui::Key::Delete)) && self.remote_url.is_none() {
                    self.confirm_delete_idx = Some(sel);
                } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowRight)) {
                    if is_video && !shift {
                        self.mpv.seek_relative(5.0);
                        self.show_hud("⏩ +5 с");
                    } else {
                        if sel + 1 >= self.results.len() && self.results.len() < self.total_count {
                            self.load_more(ctx);
                        }
                        if sel + 1 < self.results.len() {
                            self.select_item(sel + 1, ctx);
                        }
                    }
                } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowLeft)) {
                    if is_video && !shift {
                        self.mpv.seek_relative(-5.0);
                        self.show_hud("⏪ -5 с");
                    } else if sel > 0 {
                        self.select_item(sel - 1, ctx);
                    }
                } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                    if is_video && shift {
                        let v = (self.mpv.volume + 5).min(150);
                        self.mpv.set_volume(v);
                        self.show_hud(format!("🔊 {}%", v));
                    } else {
                        self.zoom = (self.zoom * 1.15).clamp(0.25, 8.0);
                        self.show_hud(format!("🔍 {:.0}%", self.zoom * 100.0));
                    }
                } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                    if is_video && shift {
                        let v = (self.mpv.volume - 5).max(0);
                        self.mpv.set_volume(v);
                        self.show_hud(format!("🔊 {}%", v));
                    } else {
                        self.zoom = (self.zoom / 1.15).clamp(0.25, 8.0);
                        if (self.zoom - 1.0).abs() < 0.05 {
                            self.zoom = 1.0;
                            self.pan = Vec2::ZERO;
                        }
                        self.show_hud(format!("🔍 {:.0}%", self.zoom * 100.0));
                    }
                }
            }
        }

        let screen_sz = ctx.screen_rect().size();
        let is_portrait = screen_sz.y > screen_sz.x;
        let is_narrow = screen_sz.x < 1220.0 || is_portrait;

        // Top Search & Mode Bar (hidden in fullscreen viewer)
        let mut ac_rect: Option<egui::Rect> = None;
        let mut search_box_rect: Option<egui::Rect> = None;
        if !(self.is_fullscreen && self.selected_idx.is_some()) {
            let prev_snap_before_bar = self.capture_snapshot();
            let mut bar_nav_changed = false;
            let bar_pal = self.current_palette();
            if let Some(rx) = &self.theme_import_rx {
                match rx.try_recv() {
                    Ok(Ok(id)) => {
                        self.custom_themes = load_custom_themes();
                        self.theme_choice = ThemeChoice::Custom(id.clone());
                        self.current_palette().apply_to_ctx(ctx);
                        let _ = fs::write(theme_state_path(), self.theme_choice.key());
                        self.show_hud(format!("🎨 Импортирована тема: {}", id));
                        self.theme_import_rx = None;
                    }
                    Ok(Err(e)) => {
                        self.show_hud(format!("Ошибка импорта темы: {}", e));
                        self.theme_import_rx = None;
                    }
                    Err(crossbeam_channel::TryRecvError::Disconnected) => {
                        self.theme_import_rx = None;
                    }
                    Err(crossbeam_channel::TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                }
            }
            egui::TopBottomPanel::top("top_bar")
                .frame(
                    egui::Frame::none()
                        .fill(bar_pal.bg_panel)
                        .stroke(Stroke::new(1.0_f32, bar_pal.border))
                        .inner_margin(egui::Margin::symmetric(10.0, 6.0)),
                )
                .show(ctx, |ui| {
                    let pill_tray = || {
                        egui::Frame::none()
                            .fill(bar_pal.bg_base)
                            .stroke(Stroke::new(1.0_f32, bar_pal.border))
                            .rounding(7.0)
                            .inner_margin(egui::Margin::symmetric(3.0, 2.0))
                    };
                    // Keep 1-row layout rock-solid on desktop screens (never bounce between 1 and 2 rows on tab switch!)
                    let two_rows = is_narrow;

                    let draw_filters = |ui: &mut egui::Ui,
                                        sec: &mut SectionFilter,
                                        med: &mut MediaFilter,
                                        sort: &mut SortMode,
                                        sub: &mut String,
                                        grp: &mut bool,
                                        changed: &mut bool| {
                        let old_sec = *sec;
                        pill_tray().show(ui, |ui| {
                            ui.horizontal_centered(|ui| {
                                ui.spacing_mut().item_spacing.x = 2.0;
                                ui.spacing_mut().button_padding = Vec2::new(7.0, 3.0);
                                ui.selectable_value(sec, SectionFilter::Other, "✨ Остальное");
                                ui.selectable_value(sec, SectionFilter::Movies, "🎬 Фильмы и сериалы");
                                ui.selectable_value(sec, SectionFilter::Memes, "😂 Мемы");
                                ui.selectable_value(sec, SectionFilter::Asmr, "🎧 ASMR");
                                ui.selectable_value(sec, SectionFilter::Audio, "🎵 Аудио");
                                ui.selectable_value(sec, SectionFilter::Adult, "🔞 18+");
                                ui.selectable_value(sec, SectionFilter::All, "Всё");
                            });
                        });
                        if *sec != old_sec {
                            match *sec {
                                SectionFilter::Audio | SectionFilter::Movies => *med = MediaFilter::All,
                                SectionFilter::Asmr => {
                                    if *med != MediaFilter::AudioOnly {
                                        *med = MediaFilter::VideosOnly;
                                    }
                                }
                                SectionFilter::Other | SectionFilter::Memes | SectionFilter::Adult => {
                                    if *med == MediaFilter::AudioOnly {
                                        *med = MediaFilter::All;
                                    }
                                }
                                SectionFilter::All => {}
                            }
                            *changed = true;
                        }

                        // Fixed-position Sort dropdown right after Sections -> NEVER shifts horizontally when switching tabs!
                        let old_sort = *sort;
                        ui.allocate_ui_with_layout(
                            Vec2::new(124.0, 26.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().interact_size.y = 26.0;
                                ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
                                egui::ComboBox::from_id_salt("sort_combo")
                                    .height(240.0)
                                    .width(120.0)
                                    .selected_text(sort.label())
                                    .show_ui(ui, |ui| {
                                        for m in [
                                            SortMode::Default,
                                            SortMode::Random,
                                            SortMode::Duration,
                                            SortMode::Favorites,
                                            SortMode::Newest,
                                            SortMode::Unviewed,
                                        ] {
                                            ui.selectable_value(sort, m, m.label());
                                        }
                                    });
                            },
                        );
                        if *sort != old_sort {
                            *changed = true;
                        }

                        // Contextual section controls sit AFTER Sort so everything to the left stays pixel-locked!
                        let show_img = matches!(*sec, SectionFilter::Other | SectionFilter::Memes | SectionFilter::Adult | SectionFilter::All);
                        let show_vid = matches!(*sec, SectionFilter::Other | SectionFilter::Memes | SectionFilter::Adult | SectionFilter::Asmr | SectionFilter::All);
                        let show_aud = matches!(*sec, SectionFilter::Asmr | SectionFilter::All);
                        if (show_img as u8 + show_vid as u8 + show_aud as u8) >= 2 {
                            let old_med = *med;
                            pill_tray().show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    ui.spacing_mut().button_padding = Vec2::new(7.0, 3.0);
                                    if *sec != SectionFilter::Asmr {
                                        ui.selectable_value(med, MediaFilter::All, "Все");
                                    }
                                    if show_img {
                                        ui.selectable_value(med, MediaFilter::ImagesOnly, "🖼 Фото");
                                    }
                                    if show_vid {
                                        ui.selectable_value(med, MediaFilter::VideosOnly, "🎬 Видео");
                                    }
                                    if show_aud {
                                        ui.selectable_value(med, MediaFilter::AudioOnly, "🎵 Аудио");
                                    }
                                });
                            });
                            if *med != old_med {
                                *changed = true;
                            }
                        }

                        if *sec == SectionFilter::Movies {
                            let old_sub = sub.clone();
                            let cur_sub_lbl = if sub.is_empty() { "Все подтипы".to_string() } else { sub.clone() };
                            ui.allocate_ui_with_layout(
                                Vec2::new(124.0, 26.0),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    ui.spacing_mut().interact_size.y = 26.0;
                                    ui.spacing_mut().button_padding = Vec2::new(8.0, 3.0);
                                    egui::ComboBox::from_id_salt("subtype_combo")
                                        .width(120.0)
                                        .selected_text(cur_sub_lbl)
                                        .show_ui(ui, |ui| {
                                            ui.selectable_value(sub, String::new(), "Все подтипы");
                                            for st in ["Аниме-сериал", "Сериал", "Мультсериал", "Фильм", "Фильм (перевод)"] {
                                                ui.selectable_value(sub, st.to_string(), st);
                                            }
                                        });
                                },
                            );
                            if *sub != old_sub {
                                *changed = true;
                            }
                            if ui.checkbox(grp, "Группировать").changed() {
                                *changed = true;
                            }
                        }
                    };

                    // Row 1 (fixed 28px height + horizontal_centered -> zero vertical drift / staircase!)
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width(), 28.0),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            ui.label(RichText::new("LocalBooru").strong().size(17.0).color(Color32::from_rgb(137, 180, 250)));

                            let back_btn = ui
                                .add_enabled(
                                    !self.nav_back.is_empty(),
                                    egui::Button::new(RichText::new("◀").size(13.0)).min_size(Vec2::new(26.0, 26.0)),
                                )
                                .on_hover_text("Назад по истории (Alt+← / боковая кнопка мыши)");
                            if back_btn.clicked() {
                                self.navigate_back(ctx);
                            }
                            let fwd_btn = ui
                                .add_enabled(
                                    !self.nav_forward.is_empty(),
                                    egui::Button::new(RichText::new("▶").size(13.0)).min_size(Vec2::new(26.0, 26.0)),
                                )
                                .on_hover_text("Вперёд по истории (Alt+→)");
                            if fwd_btn.clicked() {
                                self.navigate_forward(ctx);
                            }

                            let search_w = if two_rows {
                                (ui.available_width() - 270.0).clamp(150.0, 360.0)
                            } else {
                                185.0
                            };
                            let resp = ui.add_sized(
                                [search_w, 26.0],
                                egui::TextEdit::singleline(&mut self.search_input)
                                    .vertical_align(egui::Align::Center)
                                    .margin(egui::Margin::symmetric(8.0, 2.0))
                                    .hint_text("Теги, -исключение, текст..."),
                            );
                            search_box_rect = Some(resp.rect);
                            if resp.changed() {
                                self.show_autocomplete = true;
                                self.ac_selected_idx = 0;
                            } else if resp.gained_focus() {
                                self.show_autocomplete = true;
                            }
                            if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                self.show_autocomplete = false;
                                bar_nav_changed = true;
                            }
                            if ui
                                .add_sized(Vec2::new(28.0, 26.0), egui::Button::new("🔍"))
                                .on_hover_text("Искать")
                                .clicked()
                            {
                                self.show_autocomplete = false;
                                bar_nav_changed = true;
                            }
                            if close_icon_button(ui, Vec2::new(26.0, 26.0), "Очистить поиск").clicked() {
                                self.search_input.clear();
                                self.show_autocomplete = false;
                                bar_nav_changed = true;
                            }

                            if !two_rows {
                                draw_filters(
                                    ui,
                                    &mut self.section_filter,
                                    &mut self.media_filter,
                                    &mut self.sort_mode,
                                    &mut self.subtype_filter,
                                    &mut self.group_series,
                                    &mut bar_nav_changed,
                                );
                            }

                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let fs_lbl = if self.is_fullscreen { "🗗" } else { "⛶" };
                                if ui
                                    .add(egui::Button::new(fs_lbl).min_size(Vec2::new(28.0, 26.0)))
                                    .on_hover_text("На весь экран (F11)")
                                    .clicked()
                                {
                                    let next = !self.is_fullscreen;
                                    self.set_fullscreen(ctx, next);
                                }
                                if ui
                                    .add(egui::Button::new("🗕").min_size(Vec2::new(28.0, 26.0)))
                                    .on_hover_text("Свернуть в трей (музыка продолжит играть)")
                                    .clicked()
                                {
                                    self.hidden_to_tray = true;
                                    win_tray::hide_window_by_title("LocalBooru");
                                }
                                ui.menu_button(
                                    RichText::new("🎨").size(13.0),
                                    |ui| {
                                        ui.label(RichText::new("Встроенные темы").strong().small());
                                        for tid in ThemeId::ALL {
                                            let choice = ThemeChoice::Builtin(tid);
                                            let sel = self.theme_choice == choice;
                                            if ui.selectable_label(sel, tid.label()).clicked() {
                                                self.theme_choice = choice;
                                                self.current_palette().apply_to_ctx(ctx);
                                                let _ = fs::write(theme_state_path(), self.theme_choice.key());
                                                ui.close_menu();
                                            }
                                        }
                                        if !self.custom_themes.is_empty() {
                                            ui.separator();
                                            ui.label(RichText::new("Свои / импорт (themes/*.json)").strong().small());
                                            let customs_clone = self.custom_themes.clone();
                                            for ct in customs_clone {
                                                let choice = ThemeChoice::Custom(ct.id.clone());
                                                let sel = self.theme_choice == choice;
                                                if ui.selectable_label(sel, &ct.name).clicked() {
                                                    self.theme_choice = choice;
                                                    self.current_palette().apply_to_ctx(ctx);
                                                    let _ = fs::write(theme_state_path(), self.theme_choice.key());
                                                    ui.close_menu();
                                                }
                                            }
                                        }
                                        ui.separator();
                                        if ui
                                            .button("📥 Импорт (.acs4 / .acs5 / .json / фото)...")
                                            .clicked()
                                            && self.theme_import_rx.is_none()
                                        {
                                            let (tx, rx) = unbounded();
                                            self.theme_import_rx = Some(rx);
                                            thread::spawn(move || {
                                                if let Some(p) = pick_theme_file_dialog() {
                                                    let _ = tx.send(import_theme_file(&p));
                                                }
                                            });
                                            ui.close_menu();
                                        }
                                        if ui.button("📤 Сохранить текущую в JSON").clicked() {
                                            let _ = fs::create_dir_all(themes_dir());
                                            let slug = self.theme_choice.key().replace(':', "_");
                                            let out = themes_dir().join(format!("{}_copy.json", slug));
                                            let _ = fs::write(&out, self.current_palette().to_json(&format!("{} (копия)", slug)));
                                            self.custom_themes = load_custom_themes();
                                            self.show_hud(format!("🎨 Сохранено в {}", out.display()));
                                            ui.close_menu();
                                        }
                                        ui.horizontal(|ui| {
                                            if ui.small_button("🔄 Обновить").clicked() {
                                                self.custom_themes = load_custom_themes();
                                                self.current_palette().apply_to_ctx(ctx);
                                            }
                                            if ui.small_button("📂 Папка тем").clicked() {
                                                let _ = fs::create_dir_all(themes_dir());
                                                let _ = Command::new("explorer").arg(themes_dir()).spawn();
                                                ui.close_menu();
                                            }
                                        });
                                    },
                                );
                                if self.audio_mpv.active {
                                    let drawer_lbl = if self.audio_mpv.playing { "🎵 ▶" } else { "🎵 ⏸" };
                                    let drawer_tip = if self.show_audio_drawer {
                                        "Свернуть правую панель аудиоплеера"
                                    } else {
                                        "Открыть правую панель аудиоплеера"
                                    };
                                    if ui
                                        .add(
                                            egui::Button::new(
                                                RichText::new(drawer_lbl)
                                                    .size(12.5)
                                                    .color(if self.show_audio_drawer {
                                                        Color32::WHITE
                                                    } else {
                                                        Color32::from_rgb(137, 180, 250)
                                                    }),
                                            )
                                            .fill(if self.show_audio_drawer {
                                                Color32::from_rgb(45, 92, 186)
                                            } else {
                                                Color32::from_rgb(32, 36, 54)
                                            })
                                            .min_size(Vec2::new(44.0, 26.0)),
                                        )
                                        .on_hover_text(drawer_tip)
                                        .clicked()
                                    {
                                        self.show_audio_drawer = !self.show_audio_drawer;
                                    }
                                }
                                if ui
                                    .add_enabled(!self.rescan_running && !self.enrich_running, egui::Button::new("🔄").min_size(Vec2::new(28.0, 26.0)))
                                    .on_hover_text("Обновить библиотеку (найти новые/удалённые файлы, затем тихо доиндексировать)")
                                    .clicked()
                                {
                                    self.trigger_rescan(ctx);
                                }
                                if ui
                                    .add_enabled(
                                        self.remote_url.is_none() && !self.enrich_running && !self.rescan_running,
                                        egui::Button::new("✨").min_size(Vec2::new(28.0, 26.0)),
                                    )
                                    .on_hover_text(if self.remote_url.is_some() {
                                        "Доиндексация доступна только в локальном режиме"
                                    } else {
                                        "Доиндексация новых файлов: теги WD-ViT, OCR мемов, метаданные аудио/видео"
                                    })
                                    .clicked()
                                {
                                    self.trigger_enrich(ctx);
                                }
                                ui.label(RichText::new(&self.status_msg).small().color(Color32::from_rgb(156, 164, 194)));
                            });
                        },
                    );

                    // Row 2 on narrow/vertical screens or Movies tab with extra subtype controls (also strictly centered!)
                    if two_rows {
                        ui.add_space(4.0);
                        ui.allocate_ui_with_layout(
                            Vec2::new(ui.available_width(), 28.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                draw_filters(
                                    ui,
                                    &mut self.section_filter,
                                    &mut self.media_filter,
                                    &mut self.sort_mode,
                                    &mut self.subtype_filter,
                                    &mut self.group_series,
                                    &mut bar_nav_changed,
                                );
                            },
                        );
                    }

                    // Тихая фоновая доиндексация: маленькая полоска прогресса сразу под
                    // главным рядом; в простое не рисуется вообще (ноль высоты).
                    if self.enrich_running || self.rescan_running {
                        ui.add_space(4.0);
                        ui.horizontal_centered(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let (lbl, frac) = if self.enrich_running {
                                (
                                    self.enrich_label
                                        .clone()
                                        .unwrap_or_else(|| "Индексация…".to_string()),
                                    self.enrich_frac,
                                )
                            } else {
                                ("Индексация: сканирование библиотеки…".to_string(), None)
                            };
                            ui.label(RichText::new(lbl).small().color(Color32::from_rgb(156, 164, 194)));
                            ui.add(
                                egui::ProgressBar::new(frac.unwrap_or(0.0))
                                    .desired_width(180.0)
                                    .animate(true),
                            );
                        });
                    }
                });
            if bar_nav_changed {
                if self.section_filter != prev_snap_before_bar.section_filter {
                    match self.section_filter {
                        SectionFilter::Audio => self.refresh_audio_facets(ctx),
                        SectionFilter::Asmr => self.refresh_asmr_authors(),
                        SectionFilter::Movies => self.refresh_continue_items(ctx),
                        _ => {}
                    }
                } else if self.section_filter == SectionFilter::Asmr
                    && self.media_filter != prev_snap_before_bar.media_filter
                {
                    self.refresh_asmr_authors();
                }
                self.push_nav_snapshot(prev_snap_before_bar);
                self.run_search(ctx);
            }

            // Tag autocomplete dropdown (top 10 most popular matching tags + keyboard ↑/↓/Tab)
            if self.show_autocomplete && !self.search_input.ends_with(' ') && !self.search_input.trim().is_empty() {
                if let Some(srect) = search_box_rect {
                    let raw_tok = self.search_input.split_whitespace().last().unwrap_or("");
                    let (is_neg, clean_tok) = raw_tok.strip_prefix('-').map(|s| (true, s)).unwrap_or((false, raw_tok));
                    let q_low = clean_tok.to_lowercase();
                    if !q_low.is_empty() {
                        let mut matches: Vec<TagItem> = Vec::with_capacity(10);
                        for t in &self.all_tags {
                            let tl = t.name.to_lowercase();
                            let short_creator = t.name.strip_prefix("creator:").unwrap_or("").to_lowercase();
                            if tl.starts_with(&q_low) || (!short_creator.is_empty() && short_creator.starts_with(&q_low)) {
                                matches.push(t.clone());
                                if matches.len() >= 10 {
                                    break;
                                }
                            }
                        }
                        if matches.len() < 10 {
                            for t in &self.all_tags {
                                if matches.iter().any(|m| m.name == t.name) {
                                    continue;
                                }
                                if t.name.to_lowercase().contains(&q_low) {
                                    matches.push(t.clone());
                                    if matches.len() >= 10 {
                                        break;
                                    }
                                }
                            }
                        }
                        if !matches.is_empty() {
                            if self.ac_selected_idx >= matches.len() {
                                self.ac_selected_idx = 0;
                            }
                            if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
                                self.ac_selected_idx = (self.ac_selected_idx + 1) % matches.len();
                            } else if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
                                self.ac_selected_idx = (self.ac_selected_idx + matches.len() - 1) % matches.len();
                            }
                            let tab_accept = ctx.input(|i| i.key_pressed(egui::Key::Tab));
                            let mut chosen_tag: Option<String> = if tab_accept {
                                Some(matches[self.ac_selected_idx].name.clone())
                            } else {
                                None
                            };

                            let area_resp = egui::Area::new(egui::Id::new("search_autocomplete_popup"))
                                .order(egui::Order::Foreground)
                                .fixed_pos(srect.left_bottom() + egui::vec2(0.0, 2.0))
                                .show(ctx, |ui| {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(30, 30, 46))
                                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(69, 71, 90)))
                                        .rounding(6.0)
                                        .inner_margin(6.0)
                                        .show(ui, |ui| {
                                            ui.set_width(srect.width().max(320.0));
                                            for (idx_m, t) in matches.iter().enumerate() {
                                                let color = match t.kind.as_str() {
                                                    "creator" => Color32::from_rgb(243, 139, 168),
                                                    "cat" => Color32::from_rgb(166, 227, 161),
                                                    "rating" => Color32::from_rgb(249, 226, 175),
                                                    _ => Color32::from_rgb(137, 180, 250),
                                                };
                                                let is_sel = idx_m == self.ac_selected_idx;
                                                let bg = if is_sel {
                                                    Color32::from_rgb(49, 50, 68)
                                                } else {
                                                    Color32::TRANSPARENT
                                                };
                                                egui::Frame::none().fill(bg).rounding(4.0).inner_margin(2.0).show(ui, |ui| {
                                                    let row_resp = ui.horizontal(|ui| {
                                                        let btn = ui.add(
                                                            egui::Button::new(RichText::new(&t.name).color(color)).frame(false),
                                                        );
                                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                            ui.label(
                                                                RichText::new(format!("{}", t.cnt))
                                                                    .small()
                                                                    .color(Color32::from_rgb(127, 132, 156)),
                                                            );
                                                        });
                                                        btn
                                                    });
                                                    if row_resp.inner.clicked() {
                                                        chosen_tag = Some(t.name.clone());
                                                    }
                                                });
                                            }
                                        });
                                });
                            ac_rect = Some(area_resp.response.rect);

                            if let Some(tag_name) = chosen_tag {
                                let prev_snap = self.capture_snapshot();
                                self.push_nav_snapshot(prev_snap);
                                let mut parts: Vec<&str> = self.search_input.split_whitespace().collect();
                                let replacement = format!("{}{}", if is_neg { "-" } else { "" }, tag_name);
                                if !parts.is_empty() {
                                    parts.pop();
                                }
                                let mut next_q = parts.join(" ");
                                if !next_q.is_empty() {
                                    next_q.push(' ');
                                }
                                next_q.push_str(&replacement);
                                next_q.push(' ');
                                self.search_input = next_q;
                                self.show_autocomplete = false;
                                self.run_search(ctx);
                            }
                        }
                    }
                }
            }
            if self.show_autocomplete {
                if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                    self.show_autocomplete = false;
                } else if ctx.input(|i| i.pointer.primary_clicked()) {
                    if let Some(pos) = ctx.input(|i| i.pointer.interact_pos()) {
                        let in_search = search_box_rect.map_or(false, |r| r.contains(pos));
                        let in_ac = ac_rect.map_or(false, |r| r.contains(pos));
                        if !in_search && !in_ac {
                            self.show_autocomplete = false;
                        }
                    }
                }
            }
        }

        // Contextual Left Sidebar (adapts per section: Audio AIMP tree, ASMR authors, Movies continue/titles, or Booru tags)
        if !(self.is_fullscreen && self.selected_idx.is_some()) && !(is_narrow && self.selected_idx.is_some()) {
            let mut sidebar_need_search = false;
            let mut sidebar_need_facets = false;
            let mut open_continue_item: Option<ImageItem> = None;
            let sidebar_prev_snap = self.capture_snapshot();

            let sb_pal = self.current_palette();
            egui::SidePanel::left("tag_sidebar")
                .default_width(if is_narrow { 200.0 } else { 256.0 })
                .min_width(if is_narrow { 180.0 } else { 220.0 })
                .max_width(360.0)
                .frame(egui::Frame::none().fill(sb_pal.bg_panel).inner_margin(8.0))
                .show(ctx, |ui| {
                    ui.set_max_width(ui.available_width());
                    match self.section_filter {
                    SectionFilter::Audio => {
                        ui.label(RichText::new("🎵 Категории аудио").strong().size(13.5).color(Color32::from_rgb(220, 228, 252)));
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                            let all_cnt: i64 = self.audio_facets.subtypes.iter().map(|s| s.cnt).sum();
                            if ui
                                .selectable_label(self.audio_subcat.is_empty(), format!("Все ({})", all_cnt))
                                .clicked()
                                && !self.audio_subcat.is_empty()
                            {
                                self.audio_subcat.clear();
                                self.audio_artist_filter.clear();
                                self.audio_album_filter.clear();
                                sidebar_need_facets = true;
                                sidebar_need_search = true;
                            }
                            for st in self.audio_facets.subtypes.clone() {
                                let sel = self.audio_subcat == st.name;
                                if ui.selectable_label(sel, format!("{} ({})", st.name, st.cnt)).clicked() {
                                    if sel {
                                        self.audio_subcat.clear();
                                    } else {
                                        self.audio_subcat = st.name;
                                    }
                                    self.audio_artist_filter.clear();
                                    self.audio_album_filter.clear();
                                    sidebar_need_facets = true;
                                    sidebar_need_search = true;
                                }
                            }
                        });
                        ui.add_space(6.0);
                        ui.separator();
                        ui.add_space(4.0);
                        ui.add_sized(
                            [ui.available_width(), 24.0],
                            egui::TextEdit::singleline(&mut self.audio_sidebar_filter)
                                .vertical_align(egui::Align::Center)
                                .margin(egui::Margin::symmetric(7.0, 2.0))
                                .hint_text("Фильтр исполнителей / альбомов..."),
                        );
                        ui.add_space(4.0);
                        ui.horizontal(|ui| {
                            ui.selectable_value(&mut self.audio_sidebar_tab, AudioSidebarTab::Artists, "🎤 Исполнители");
                            ui.selectable_value(&mut self.audio_sidebar_tab, AudioSidebarTab::Albums, "💿 Альбомы");
                        });
                        ui.separator();

                        let flt = self.audio_sidebar_filter.trim().to_lowercase();
                        egui::ScrollArea::vertical()
                            .id_salt("audio_side_scroll")
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let row_w = ui.available_width();
                                match self.audio_sidebar_tab {
                                    AudioSidebarTab::Artists => {
                                        for a in self.audio_facets.artists.clone() {
                                            if !flt.is_empty() && !a.name.to_lowercase().contains(&flt) {
                                                continue;
                                            }
                                            let is_sel = self.audio_artist_filter == a.name;
                                            let col = if is_sel {
                                                Color32::from_rgb(137, 180, 250)
                                            } else {
                                                Color32::from_rgb(205, 214, 244)
                                            };
                                            if sidebar_count_row(ui, row_w, &a.name, Some(a.cnt), is_sel, col).clicked() {
                                                if is_sel {
                                                    self.audio_artist_filter.clear();
                                                } else {
                                                    self.audio_artist_filter = a.name;
                                                    self.audio_album_filter.clear();
                                                    self.audio_view = AudioViewMode::TrackList;
                                                }
                                                sidebar_need_search = true;
                                            }
                                        }
                                    }
                                    AudioSidebarTab::Albums => {
                                        for al in self.audio_facets.albums.clone() {
                                            if !flt.is_empty()
                                                && !al.album.to_lowercase().contains(&flt)
                                                && !al.artist.to_lowercase().contains(&flt)
                                            {
                                                continue;
                                            }
                                            let is_sel = self.audio_album_filter == al.album;
                                            let col = if is_sel {
                                                Color32::from_rgb(166, 227, 161)
                                            } else {
                                                Color32::from_rgb(205, 214, 244)
                                            };
                                            if sidebar_count_row(ui, row_w, &al.album, Some(al.cnt), is_sel, col).clicked() {
                                                if is_sel {
                                                    self.audio_album_filter.clear();
                                                } else {
                                                    self.audio_album_filter = al.album;
                                                    self.audio_view = AudioViewMode::TrackList;
                                                }
                                                sidebar_need_search = true;
                                            }
                                        }
                                    }
                                }
                            });
                    }
                    SectionFilter::Asmr => {
                        let is_aud = self.media_filter == MediaFilter::AudioOnly;
                        if is_aud {
                            ui.label(RichText::new("🎧 ASMR • Аудио").strong().size(13.5).color(Color32::from_rgb(220, 228, 252)));
                            ui.add_space(4.0);
                            let (c_asmr, c_horny, c_raw) = self.asmr_subcat_counts;
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                if ui
                                    .selectable_label(self.asmr_subcat.is_empty(), format!("Все ({})", c_asmr + c_horny))
                                    .clicked()
                                    && !self.asmr_subcat.is_empty()
                                {
                                    self.asmr_subcat.clear();
                                    self.asmr_author_filter.clear();
                                    self.refresh_asmr_authors();
                                    sidebar_need_search = true;
                                }
                                if ui
                                    .selectable_label(self.asmr_subcat == "ASMR", format!("ASMR ({})", c_asmr))
                                    .clicked()
                                {
                                    self.asmr_subcat = if self.asmr_subcat == "ASMR" { String::new() } else { "ASMR".to_string() };
                                    self.asmr_author_filter.clear();
                                    self.refresh_asmr_authors();
                                    sidebar_need_search = true;
                                }
                                if ui
                                    .selectable_label(
                                        self.asmr_subcat == "Аудиохорни",
                                        RichText::new(format!("Аудиохорни ({})", c_horny)).color(Color32::from_rgb(243, 139, 168)),
                                    )
                                    .clicked()
                                {
                                    self.asmr_subcat = if self.asmr_subcat == "Аудиохорни" {
                                        String::new()
                                    } else {
                                        "Аудиохорни".to_string()
                                    };
                                    self.asmr_author_filter.clear();
                                    self.refresh_asmr_authors();
                                    sidebar_need_search = true;
                                }
                                if c_raw > 0
                                    && ui
                                        .selectable_label(
                                            self.asmr_subcat == "Исходники",
                                            RichText::new(format!("Исходники ({})", c_raw)).color(Color32::from_rgb(249, 226, 175)),
                                        )
                                        .on_hover_text("Исходные WAV-файлы из папок «Исходники»")
                                        .clicked()
                                {
                                    self.asmr_subcat = if self.asmr_subcat == "Исходники" {
                                        String::new()
                                    } else {
                                        "Исходники".to_string()
                                    };
                                    self.asmr_author_filter.clear();
                                    self.refresh_asmr_authors();
                                    sidebar_need_search = true;
                                }
                            });
                            ui.add_space(4.0);
                            ui.separator();
                        } else {
                            ui.horizontal(|ui| {
                                ui.selectable_value(&mut self.asmr_sidebar_tab, AsmrSidebarTab::Authors, "👤 Авторы ASMR");
                                ui.selectable_value(&mut self.asmr_sidebar_tab, AsmrSidebarTab::Tags, "🏷 Теги");
                            });
                            ui.add_space(2.0);
                        }

                        if !is_aud && self.asmr_sidebar_tab == AsmrSidebarTab::Tags {
                            ui.label(
                                RichText::new("Клик — выбрать, Ctrl — добавить, Shift — -минус")
                                    .small()
                                    .color(Color32::from_rgb(147, 153, 178)),
                            );
                            ui.add_space(4.0);
                            ui.add_sized(
                                [ui.available_width(), 24.0],
                                egui::TextEdit::singleline(&mut self.tag_filter)
                                    .vertical_align(egui::Align::Center)
                                    .margin(egui::Margin::symmetric(7.0, 2.0))
                                    .hint_text("Фильтр тегов..."),
                            );
                            ui.separator();
                            let flt = self.tag_filter.trim().to_lowercase();
                            let mut clicked_tag: Option<String> = None;
                            let modifiers = ctx.input(|i| i.modifiers);
                            egui::ScrollArea::vertical()
                                .id_salt("asmr_tags_scroll")
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    let row_w = ui.available_width();
                                    let mut shown = 0usize;
                                    for t in &self.all_tags {
                                        if !flt.is_empty() && !t.name.to_lowercase().contains(&flt) {
                                            continue;
                                        }
                                        let color = match t.kind.as_str() {
                                            "creator" => Color32::from_rgb(243, 139, 168),
                                            "cat" => Color32::from_rgb(166, 227, 161),
                                            "rating" => Color32::from_rgb(249, 226, 175),
                                            _ => Color32::from_rgb(137, 180, 250),
                                        };
                                        if sidebar_count_row(ui, row_w, &t.name, Some(t.cnt), false, color).clicked() {
                                            clicked_tag = Some(t.name.clone());
                                        }
                                        shown += 1;
                                        if shown >= 300 {
                                            break;
                                        }
                                    }
                                });
                            if let Some(tag) = clicked_tag {
                                self.apply_tag_click(&tag, &modifiers, ctx);
                            }
                        } else {
                            if !self.asmr_author_filter.is_empty() {
                                ui.add_space(4.0);
                                if ui.small_button(format!("× Автор: {}", self.asmr_author_filter)).clicked() {
                                    self.asmr_author_filter.clear();
                                    sidebar_need_search = true;
                                }
                            }
                            ui.add_space(4.0);
                            ui.add_sized(
                                [ui.available_width(), 24.0],
                                egui::TextEdit::singleline(&mut self.tag_filter)
                                    .vertical_align(egui::Align::Center)
                                    .margin(egui::Margin::symmetric(7.0, 2.0))
                                    .hint_text("Фильтр авторов..."),
                            );
                            ui.separator();
                            let flt = self.tag_filter.trim().to_lowercase();
                            egui::ScrollArea::vertical()
                                .id_salt("asmr_side_scroll")
                                .auto_shrink([false, false])
                                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                                .show(ui, |ui| {
                                    ui.spacing_mut().item_spacing.y = 2.0;
                                    let row_w = ui.available_width();
                                    for a in self.asmr_authors.clone() {
                                        if !flt.is_empty() && !a.name.to_lowercase().contains(&flt) {
                                            continue;
                                        }
                                        let is_sel = self.asmr_author_filter == a.name;
                                        let col = if is_sel {
                                            Color32::from_rgb(137, 180, 250)
                                        } else {
                                            Color32::from_rgb(205, 214, 244)
                                        };
                                        if sidebar_count_row(ui, row_w, &a.name, Some(a.cnt), is_sel, col).clicked() {
                                            if is_sel {
                                                self.asmr_author_filter.clear();
                                            } else {
                                                self.asmr_author_filter = a.name;
                                            }
                                            sidebar_need_search = true;
                                        }
                                    }
                                });
                        }
                    }
                    SectionFilter::Movies => {
                        if !self.continue_items.is_empty() {
                            ui.label(RichText::new("▶ Продолжить просмотр").strong().size(13.5).color(Color32::from_rgb(166, 227, 161)));
                            ui.add_space(4.0);
                            let cw = ui.available_width();
                            for ci in self.continue_items.iter().take(6).cloned() {
                                let lbl = if !ci.title.is_empty() {
                                    if !ci.episode.is_empty() {
                                        format!("{} ({} {})", ci.title, ci.season, ci.episode)
                                    } else {
                                        ci.title.clone()
                                    }
                                } else {
                                    ci.display_title()
                                };
                                if sidebar_count_row(ui, cw, &lbl, None, false, Color32::from_rgb(220, 228, 252)).clicked() {
                                    open_continue_item = Some(ci);
                                }
                            }
                            ui.add_space(6.0);
                            ui.separator();
                        }
                        ui.label(RichText::new("🎬 Каталог").strong().size(13.5).color(Color32::from_rgb(220, 228, 252)));
                        ui.add_space(4.0);
                        ui.add_sized(
                            [ui.available_width(), 24.0],
                            egui::TextEdit::singleline(&mut self.movie_sidebar_filter)
                                .vertical_align(egui::Align::Center)
                                .margin(egui::Margin::symmetric(7.0, 2.0))
                                .hint_text("Фильтр названий..."),
                        );
                        ui.separator();
                        let flt = self.movie_sidebar_filter.trim().to_lowercase();
                        egui::ScrollArea::vertical()
                            .id_salt("movies_side_scroll")
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let row_w = ui.available_width();
                                for mt in self.movie_titles.clone() {
                                    if !flt.is_empty() && !mt.name.to_lowercase().contains(&flt) {
                                        continue;
                                    }
                                    let is_sel = self.active_query == mt.name;
                                    if sidebar_count_row(ui, row_w, &mt.name, Some(mt.cnt), is_sel, Color32::from_rgb(154, 192, 252)).clicked() {
                                        self.search_input = mt.name;
                                        sidebar_need_search = true;
                                    }
                                }
                            });
                    }
                    _ => {
                        ui.label(
                            RichText::new("Клик — выбрать, Ctrl — добавить, Shift — -минус")
                                .small()
                                .color(Color32::from_rgb(147, 153, 178)),
                        );
                        ui.add_space(4.0);
                        ui.add_sized(
                            [ui.available_width(), 24.0],
                            egui::TextEdit::singleline(&mut self.tag_filter)
                                .vertical_align(egui::Align::Center)
                                .margin(egui::Margin::symmetric(7.0, 2.0))
                                .hint_text("Фильтр списка тегов..."),
                        );
                        ui.add_space(4.0);

                        ui.horizontal_wrapped(|ui| {
                            ui.selectable_value(&mut self.tag_tab, TagTab::All, "Все");
                            ui.selectable_value(&mut self.tag_tab, TagTab::Tags, "Теги");
                            ui.selectable_value(&mut self.tag_tab, TagTab::Creators, "Авторы");
                            ui.selectable_value(&mut self.tag_tab, TagTab::Categories, "Катег.");
                            ui.selectable_value(&mut self.tag_tab, TagTab::Ratings, "Рейт.");
                        });
                        ui.separator();

                        let flt = self.tag_filter.trim().to_lowercase();
                        let mut clicked_tag: Option<String> = None;
                        let modifiers = ctx.input(|i| i.modifiers);

                        egui::ScrollArea::vertical()
                            .id_salt("booru_tags_scroll")
                            .auto_shrink([false, false])
                            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                let row_w = ui.available_width();
                                let mut shown = 0usize;
                                for t in &self.all_tags {
                                    let kind_ok = match self.tag_tab {
                                        TagTab::All => true,
                                        TagTab::Tags => t.kind == "tag",
                                        TagTab::Creators => t.kind == "creator",
                                        TagTab::Categories => t.kind == "cat",
                                        TagTab::Ratings => t.kind == "rating",
                                    };
                                    if !kind_ok {
                                        continue;
                                    }
                                    if !flt.is_empty() && !t.name.to_lowercase().contains(&flt) {
                                        continue;
                                    }
                                    let color = match t.kind.as_str() {
                                        "creator" => Color32::from_rgb(243, 139, 168),
                                        "cat" => Color32::from_rgb(166, 227, 161),
                                        "rating" => Color32::from_rgb(249, 226, 175),
                                        _ => Color32::from_rgb(137, 180, 250),
                                    };
                                    if sidebar_count_row(ui, row_w, &t.name, Some(t.cnt), false, color).clicked() {
                                        clicked_tag = Some(t.name.clone());
                                    }
                                    shown += 1;
                                    if shown >= 350 {
                                        break;
                                    }
                                }
                            });

                        if let Some(tag) = clicked_tag {
                            self.apply_tag_click(&tag, &modifiers, ctx);
                        }
                    }
                    }
                });

            if sidebar_need_facets {
                self.refresh_audio_facets(ctx);
            }
            if sidebar_need_search {
                self.push_nav_snapshot(sidebar_prev_snap);
                self.run_search(ctx);
            }
            if let Some(ci) = open_continue_item {
                if ci.media_type == "audio" {
                    self.play_audio_item(ci, None);
                } else {
                    if let Some(pos) = self.results.iter().position(|r| r.id == ci.id) {
                        self.select_item(pos, ctx);
                    } else {
                        self.results.insert(0, ci);
                        self.total_count += 1;
                        self.select_item(0, ctx);
                    }
                }
            }
        }

        // Collapsible Right AIMP Audio Player Drawer (zero reserved bottom space!)
        if self.selected_idx.is_none() && !self.is_fullscreen {
            self.draw_audio_drawer(ctx);
        }

        // Right Metadata Sidebar in Lightbox (only in windowed mode)
        let mut viewer_tag_clicked: Option<String> = None;
        let mut jump_to_episode: Option<ImageItem> = None;
        let modifiers = ctx.input(|i| i.modifiers);
        if let Some(sel_idx) = self.selected_idx {
            if !self.is_fullscreen {
                if let Some(item) = self.results.get(sel_idx).cloned() {
                    egui::SidePanel::right("viewer_meta")
                        .default_width(if is_portrait { 220.0 } else { 290.0 })
                        .min_width(180.0)
                        .frame(egui::Frame::none().fill(Color32::from_rgb(24, 24, 37)).inner_margin(10.0))
                        .show(ctx, |ui| {
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                let card_frame = || {
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(26, 28, 42))
                                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(42, 46, 66)))
                                        .rounding(8.0)
                                        .inner_margin(10.0)
                                };

                                // Overview card
                                card_frame().show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new("Информация").strong().size(14.5).color(Color32::from_rgb(220, 227, 250)));
                                    ui.add_space(4.0);
                                    if !item.title.is_empty() {
                                        ui.label(RichText::new(&item.title).strong().color(Color32::from_rgb(249, 226, 175)));
                                    }
                                    let muted = Color32::from_rgb(156, 164, 194);
                                    if !item.subtype.is_empty() {
                                        ui.label(RichText::new(format!("Тип: {}", item.subtype)).small().color(muted));
                                    } else {
                                        ui.label(RichText::new(format!("Тип: {} • {}", item.media_type, item.category)).small().color(muted));
                                    }
                                    if !item.creator.is_empty() && item.subtype.is_empty() {
                                        ui.label(RichText::new(format!("Автор: {}", item.creator)).small().color(Color32::from_rgb(243, 139, 168)));
                                    }
                                    if !item.rating.is_empty() {
                                        ui.label(RichText::new(format!("Рейтинг: {}", item.rating)).small().color(Color32::from_rgb(249, 226, 175)));
                                    }
                                    if !item.ocr_text.is_empty() {
                                        ui.add_space(6.0);
                                        ui.label(RichText::new("Текст (OCR):").small().strong().color(muted));
                                        ui.label(RichText::new(&item.ocr_text).small().color(Color32::from_rgb(205, 214, 244)));
                                    }
                                });

                                // Compact color-coded Tag Chips card
                                let tags_list: Vec<&str> = item.tags_str.split_whitespace().collect();
                                if !tags_list.is_empty() {
                                    ui.add_space(8.0);
                                    card_frame().show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.label(RichText::new(format!("Теги ({})", tags_list.len())).strong().size(13.5).color(Color32::from_rgb(220, 227, 250)));
                                        ui.add_space(4.0);
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                            for t in tags_list {
                                                let (fg, bg) = if t.starts_with("creator:") {
                                                    (Color32::from_rgb(243, 139, 168), Color32::from_rgb(56, 36, 48))
                                                } else if t.starts_with("cat:") {
                                                    (Color32::from_rgb(166, 227, 161), Color32::from_rgb(35, 52, 44))
                                                } else if t.starts_with("rating:") {
                                                    (Color32::from_rgb(249, 226, 175), Color32::from_rgb(56, 50, 36))
                                                } else {
                                                    (Color32::from_rgb(154, 192, 252), Color32::from_rgb(34, 42, 66))
                                                };
                                                let chip = egui::Button::new(RichText::new(t).small().color(fg))
                                                    .fill(bg)
                                                    .rounding(10.0)
                                                    .stroke(Stroke::new(0.8_f32, Color32::from_rgb(56, 62, 88)));
                                                if ui.add(chip).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                                    viewer_tag_clicked = Some(t.to_string());
                                                }
                                            }
                                        });
                                    });
                                }

                                // File Technical Specs card right after Tags
                                ui.add_space(8.0);
                                card_frame().show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(RichText::new("Характеристики файла").strong().size(13.5).color(Color32::from_rgb(137, 180, 250)));
                                    ui.add_space(4.0);
                                    let meta_opt = self.selected_meta.as_ref().filter(|(id, _)| *id == item.id).map(|(_, m)| m.clone());
                                    let muted = Color32::from_rgb(147, 155, 184);
                                    let val_col = Color32::from_rgb(220, 227, 250);
                                    egui::Grid::new("file_specs_grid").num_columns(2).spacing([10.0, 4.0]).show(ui, |ui| {
                                        if item.media_type == "video" {
                                            if self.mpv.meta.width > 0 && self.mpv.meta.height > 0 {
                                                ui.label(RichText::new("Разрешение").small().color(muted));
                                                ui.label(RichText::new(format!("{}×{}", self.mpv.meta.width, self.mpv.meta.height)).small().strong().color(val_col));
                                                ui.end_row();
                                            }
                                            if let Some(m) = &meta_opt {
                                                if m.file_size > 0 {
                                                    ui.label(RichText::new("Размер").small().color(muted));
                                                    ui.label(RichText::new(format_bytes(m.file_size)).small().strong().color(val_col));
                                                    ui.end_row();
                                                }
                                            }
                                            if self.mpv.meta.fps > 0.0 {
                                                ui.label(RichText::new("Кадров/сек").small().color(muted));
                                                ui.label(RichText::new(format!("{:.2} fps", self.mpv.meta.fps)).small().color(val_col));
                                                ui.end_row();
                                            }
                                            if self.mpv.meta.video_bitrate > 0.0 {
                                                ui.label(RichText::new("Видео-битрейт").small().color(muted));
                                                ui.label(RichText::new(format_bitrate(self.mpv.meta.video_bitrate)).small().color(val_col));
                                                ui.end_row();
                                            }
                                            if self.mpv.meta.audio_bitrate > 0.0 {
                                                ui.label(RichText::new("Аудио-битрейт").small().color(muted));
                                                ui.label(RichText::new(format_bitrate(self.mpv.meta.audio_bitrate)).small().color(val_col));
                                                ui.end_row();
                                            }
                                            if !self.mpv.meta.video_codec.is_empty() || !self.mpv.meta.audio_codec.is_empty() {
                                                ui.label(RichText::new("Кодеки").small().color(muted));
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} / {}",
                                                        if self.mpv.meta.video_codec.is_empty() { "-" } else { &self.mpv.meta.video_codec },
                                                        if self.mpv.meta.audio_codec.is_empty() { "-" } else { &self.mpv.meta.audio_codec }
                                                    ))
                                                    .small()
                                                    .color(val_col),
                                                );
                                                ui.end_row();
                                            }
                                            if !self.mpv.meta.hwdec_current.is_empty() && self.mpv.meta.hwdec_current != "no" {
                                                ui.label(RichText::new("GPU декодер").small().color(muted));
                                                ui.label(RichText::new(&self.mpv.meta.hwdec_current).small().color(Color32::from_rgb(166, 227, 161)));
                                                ui.end_row();
                                            }
                                        } else if let Some(m) = &meta_opt {
                                            if m.width > 0 && m.height > 0 {
                                                ui.label(RichText::new("Разрешение").small().color(muted));
                                                ui.label(RichText::new(format!("{}×{}", m.width, m.height)).small().strong().color(val_col));
                                                ui.end_row();
                                            }
                                            if m.file_size > 0 {
                                                ui.label(RichText::new("Размер").small().color(muted));
                                                ui.label(RichText::new(format_bytes(m.file_size)).small().strong().color(val_col));
                                                ui.end_row();
                                            }
                                        }
                                        if item.view_count > 0 {
                                            ui.label(RichText::new("Просмотров").small().color(muted));
                                            ui.label(RichText::new(format!("{}", item.view_count)).small().color(val_col));
                                            ui.end_row();
                                        }
                                    });

                                    // Audio & Subtitle track selectors
                                    if item.media_type == "video" && self.mpv.audio_tracks.len() > 1 {
                                        ui.add_space(6.0);
                                        let cur_a = self
                                            .mpv
                                            .audio_tracks
                                            .iter()
                                            .find(|t| t.id == self.mpv.current_aid)
                                            .map(|t| t.label.clone())
                                            .unwrap_or_else(|| "Авто".to_string());
                                        let mut chosen_aid: Option<i64> = None;
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("Озвучка:").small().color(muted));
                                            egui::ComboBox::from_id_salt("mpv_audio_track")
                                                .width(145.0)
                                                .selected_text(cur_a)
                                                .show_ui(ui, |ui| {
                                                    for tr in &self.mpv.audio_tracks {
                                                        if ui.selectable_label(tr.id == self.mpv.current_aid, &tr.label).clicked() {
                                                            chosen_aid = Some(tr.id);
                                                        }
                                                    }
                                                });
                                        });
                                        if let Some(aid) = chosen_aid {
                                            self.mpv.set_audio_track(aid);
                                        }
                                    }

                                    if item.media_type == "video" && !self.mpv.sub_tracks.is_empty() {
                                        ui.add_space(4.0);
                                        let cur_s = if self.mpv.current_sid <= 0 {
                                            "Выкл".to_string()
                                        } else {
                                            self.mpv
                                                .sub_tracks
                                                .iter()
                                                .find(|t| t.id == self.mpv.current_sid)
                                                .map(|t| t.label.clone())
                                                .unwrap_or_else(|| "Выкл".to_string())
                                        };
                                        let mut chosen_sid: Option<i64> = None;
                                        ui.horizontal(|ui| {
                                            ui.label(RichText::new("Субтитры:").small().color(muted));
                                            egui::ComboBox::from_id_salt("mpv_sub_track")
                                                .width(135.0)
                                                .selected_text(cur_s)
                                                .show_ui(ui, |ui| {
                                                    if ui.selectable_label(self.mpv.current_sid <= 0, "Выкл").clicked() {
                                                        chosen_sid = Some(0);
                                                    }
                                                    for tr in &self.mpv.sub_tracks {
                                                        if ui.selectable_label(tr.id == self.mpv.current_sid, &tr.label).clicked() {
                                                            chosen_sid = Some(tr.id);
                                                        }
                                                    }
                                                });
                                        });
                                        if let Some(sid) = chosen_sid {
                                            self.mpv.set_sub_track(sid);
                                        }
                                    }
                                });

                                // Series Season & Episode selector
                                if !self.series_episodes.is_empty() {
                                    ui.add_space(12.0);
                                    ui.separator();
                                    ui.label(
                                        RichText::new(format!("{} ({})", item.title, item.subtype))
                                            .strong()
                                            .color(Color32::from_rgb(166, 227, 161)),
                                    );

                                    let mut seasons: Vec<String> = Vec::new();
                                    for ep in &self.series_episodes {
                                        if !seasons.contains(&ep.season) {
                                            seasons.push(ep.season.clone());
                                        }
                                    }
                                    if self.selected_season.is_empty() || !seasons.contains(&self.selected_season) {
                                        self.selected_season = seasons.first().cloned().unwrap_or_default();
                                    }

                                    let mut season_changed = false;
                                    ui.horizontal(|ui| {
                                        ui.label("Сезон:");
                                        egui::ComboBox::from_id_salt("season_select")
                                            .selected_text(&self.selected_season)
                                            .show_ui(ui, |ui| {
                                                for s in &seasons {
                                                    if ui.selectable_value(&mut self.selected_season, s.clone(), s).changed() {
                                                        season_changed = true;
                                                    }
                                                }
                                            });
                                    });

                                    let eps_in_season: Vec<ImageItem> = self
                                        .series_episodes
                                        .iter()
                                        .filter(|e| e.season == self.selected_season)
                                        .cloned()
                                        .collect();

                                    if season_changed {
                                        if let Some(first_ep) = eps_in_season.first() {
                                            jump_to_episode = Some(first_ep.clone());
                                        }
                                    }

                                    if !eps_in_season.is_empty() {
                                        let cur_ep_idx = eps_in_season.iter().position(|e| e.id == item.id).unwrap_or(0);
                                        let cur_ep_lbl = eps_in_season[cur_ep_idx].episode.clone();

                                        ui.horizontal(|ui| {
                                            ui.label("Серия:");
                                            egui::ComboBox::from_id_salt("ep_select")
                                                .selected_text(&cur_ep_lbl)
                                                .show_ui(ui, |ui| {
                                                    for ep in &eps_in_season {
                                                        let selected = ep.id == item.id;
                                                        if ui.selectable_label(selected, &ep.episode).clicked() && !selected {
                                                            jump_to_episode = Some(ep.clone());
                                                        }
                                                    }
                                                });
                                        });

                                        if eps_in_season.len() > 1 {
                                            let mut ep_num = cur_ep_idx + 1;
                                            let max_ep = eps_in_season.len();
                                            let ep_sl = ui.add(egui::Slider::new(&mut ep_num, 1..=max_ep).text("Серия"));
                                            if ep_sl.changed() {
                                                if let Some(target_ep) = eps_in_season.get(ep_num - 1) {
                                                    if target_ep.id != item.id {
                                                        jump_to_episode = Some(target_ep.clone());
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            });
                        });
                }
            }
        }

        if let Some(ep) = jump_to_episode {
            if let Some(sel_idx) = self.selected_idx {
                if let Some(found_idx) = self.results.iter().position(|r| r.id == ep.id) {
                    self.select_item(found_idx, ctx);
                } else {
                    self.results[sel_idx] = ep;
                    self.select_item(sel_idx, ctx);
                }
            }
        }
        if let Some(tag) = viewer_tag_clicked {
            self.apply_tag_click(&tag, &modifiers, ctx);
        }

        // Main Area: either Lightbox or Grid
        let cp_pal = self.current_palette();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(cp_pal.bg_base).inner_margin(
                if self.is_fullscreen && self.selected_idx.is_some() {
                    0.0
                } else {
                    8.0
                },
            ))
            .show(ctx, |ui| {
                if let Some(sel_idx) = self.selected_idx {
                    if let Some(item) = self.results.get(sel_idx).cloned() {
                        let mut close_viewer = false;
                        let mut nav_delta: isize = 0;

                        if !self.is_fullscreen {
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("⬅ К сетке (Esc)").clicked() {
                                    close_viewer = true;
                                }
                                if ui.add_enabled(sel_idx > 0, egui::Button::new("◀ Пред")).clicked() {
                                    nav_delta = -1;
                                }
                                if ui.add_enabled(sel_idx + 1 < self.total_count, egui::Button::new("След ▶")).clicked() {
                                    if sel_idx + 1 >= self.results.len() {
                                        self.load_more(ctx);
                                    }
                                    if sel_idx + 1 < self.results.len() {
                                        nav_delta = 1;
                                    }
                                }
                                let fav_txt = if item.favorite != 0 {
                                    RichText::new("★").color(Color32::from_rgb(249, 226, 175))
                                } else {
                                    RichText::new("☆")
                                };
                                if ui.button(fav_txt).on_hover_text("Избранное").clicked() {
                                    self.toggle_favorite(sel_idx);
                                }
                                if ui.button("⛶ Весь экран (F11)").clicked() {
                                    self.set_fullscreen(ctx, true);
                                }
                                if self.remote_url.is_none() {
                                    if item.media_type == "video" {
                                        if ui.button("↗ Внеш. плеер").clicked() {
                                            self.mpv.set_paused(true);
                                            let _ = Command::new("cmd")
                                                .args(["/C", "start", "", &item.actual_path().to_string_lossy()])
                                                .spawn();
                                        }
                                    } else if picasa_viewer().is_some()
                                        && ui.button("🖼 В Picasa-Rs").clicked()
                                    {
                                        open_with_external_viewer(&item.actual_path());
                                    }
                                    if ui.button("📂 Папка").clicked() {
                                        let _ = Command::new("explorer").arg("/select,").arg(item.actual_path()).spawn();
                                    }
                                    if ui.button("📋 Копировать").clicked() {
                                        copy_image_to_clipboard(&item.preview_path());
                                    }
                                } else if ui.button("🔗 Копировать URL").clicked() {
                                    if let Ok(mut cb) = Clipboard::new() {
                                        let _ = cb.set_text(item.media_source(&self.remote_url));
                                    }
                                }
                                ui.label(RichText::new(&item.rel_path).small().color(Color32::from_rgb(166, 173, 200)));
                            });
                            ui.separator();
                        }

                        // Windowed bottom video bar
                        if item.media_type == "video" && !self.is_fullscreen {
                            egui::TopBottomPanel::bottom("video_controls")
                                .frame(
                                    egui::Frame::none()
                                        .fill(Color32::from_rgb(24, 24, 37))
                                        .inner_margin(egui::Margin::symmetric(12.0, 8.0)),
                                )
                                .show_inside(ui, |ui| {
                                    let w = ui.available_width();
                                    self.draw_video_controls_bar(ui, &item, w);
                                });
                        }

                        let img_avail = ui.available_size();
                        let (rect, resp) = ui.allocate_exact_size(img_avail, egui::Sense::click_and_drag());

                        resp.context_menu(|ui| {
                            self.show_context_menu(ui, sel_idx, &item, ctx);
                        });

                        if resp.hovered() {
                            let scroll_y = ctx.input(|i| i.raw_scroll_delta.y);
                            if scroll_y.abs() > 0.1 {
                                if modifiers.ctrl || modifiers.command {
                                    let factor = if scroll_y > 0.0 { 1.15 } else { 1.0 / 1.15 };
                                    self.zoom = (self.zoom * factor).clamp(0.25, 8.0);
                                    if self.zoom <= 1.02 && self.zoom >= 0.98 {
                                        self.zoom = 1.0;
                                    }
                                    if self.zoom <= 1.0 {
                                        self.pan = Vec2::ZERO;
                                    }
                                } else if self.last_wheel_nav.elapsed() >= Duration::from_millis(120) {
                                    if scroll_y <= -10.0 {
                                        if sel_idx + 1 >= self.results.len() && self.results.len() < self.total_count {
                                            self.load_more(ctx);
                                        }
                                        if sel_idx + 1 < self.results.len() {
                                            nav_delta = 1;
                                            self.last_wheel_nav = Instant::now();
                                        }
                                    } else if scroll_y >= 10.0 && sel_idx > 0 {
                                        nav_delta = -1;
                                        self.last_wheel_nav = Instant::now();
                                    }
                                }
                            }
                        }

                        // Double-click LMB toggles fullscreen without triggering video play/pause
                        let near_fs_bar = self.is_fullscreen
                            && item.media_type == "video"
                            && self.prev_pointer_pos.map_or(false, |p| p.y >= rect.bottom() - 60.0);
                        if !near_fs_bar {
                            if resp.double_clicked() {
                                self.pending_video_click = None;
                                let next = !self.is_fullscreen;
                                self.set_fullscreen(ctx, next);
                            } else if item.media_type == "video" && resp.clicked() {
                                self.pending_video_click = Some((Instant::now(), sel_idx));
                            }
                        }

                        if let Some((clicked_at, clicked_idx)) = self.pending_video_click {
                            let delay = Duration::from_millis(280);
                            if clicked_idx != sel_idx {
                                self.pending_video_click = None;
                            } else if clicked_at.elapsed() >= delay {
                                self.pending_video_click = None;
                                if item.media_type == "video" {
                                    self.mpv.toggle_pause();
                                }
                            } else {
                                ctx.request_repaint_after(delay - clicked_at.elapsed());
                            }
                        }

                        if item.media_type == "video" {
                            if !self.mpv.available {
                                ui.put(
                                    rect,
                                    egui::Label::new(
                                        RichText::new("libmpv-2.dll не найден. Запустите check_deps.bat рядом с LocalBooru.exe")
                                            .color(Color32::from_rgb(243, 139, 168))
                                            .size(16.0),
                                    ),
                                );
                            } else if self.mpv.audio_only {
                                // Clean Audio-Only MP4 card (no infinite video spinner!)
                                let thumb = self.request_thumb(&item);
                                let card_w = (rect.width() * 0.5).clamp(280.0, 460.0);
                                let card_h = 260.0;
                                let card_r = egui::Rect::from_center_size(rect.center(), Vec2::new(card_w, card_h));
                                let p = ui.painter();
                                p.rect_filled(card_r, 12.0, Color32::from_rgb(24, 26, 40));
                                p.rect_stroke(card_r, 12.0, Stroke::new(1.0_f32, Color32::from_rgb(56, 62, 92)));

                                let cov_r = egui::Rect::from_center_size(
                                    egui::pos2(card_r.center().x, card_r.top() + 86.0),
                                    Vec2::new(124.0, 124.0),
                                );
                                p.rect_filled(cov_r, 10.0, Color32::from_rgb(32, 35, 54));
                                if let Some(t) = thumb {
                                    p.with_clip_rect(cov_r).image(
                                        t.id(),
                                        cov_r,
                                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else {
                                    let g = p.layout_no_wrap(
                                        "🎵".to_string(),
                                        egui::FontId::proportional(48.0),
                                        Color32::from_rgb(137, 180, 250),
                                    );
                                    p.galley(cov_r.center() - g.size() * 0.5, g, Color32::WHITE);
                                }

                                let badge_g = p.layout_no_wrap(
                                    "Аудиофайл (MP4 без видеоряда)".to_string(),
                                    egui::FontId::proportional(12.5),
                                    Color32::from_rgb(249, 226, 175),
                                );
                                p.galley(
                                    egui::pos2(card_r.center().x - badge_g.size().x * 0.5, cov_r.bottom() + 14.0),
                                    badge_g,
                                    Color32::WHITE,
                                );

                                let title_g = p.layout_no_wrap(
                                    item.display_title(),
                                    egui::FontId::proportional(14.5),
                                    Color32::from_rgb(235, 240, 255),
                                );
                                let title_clip = egui::Rect::from_min_max(
                                    egui::pos2(card_r.left() + 16.0, cov_r.bottom() + 36.0),
                                    egui::pos2(card_r.right() - 16.0, cov_r.bottom() + 60.0),
                                );
                                p.with_clip_rect(title_clip).galley(
                                    egui::pos2(
                                        (card_r.center().x - title_g.size().x * 0.5).max(title_clip.left()),
                                        title_clip.top(),
                                    ),
                                    title_g,
                                    Color32::WHITE,
                                );

                                let sub_txt = format!(
                                    "{} · {} / {}",
                                    if self.mpv.playing { "▶ Воспроизведение" } else { "⏸ Пауза" },
                                    format_duration(self.mpv.pos_sec),
                                    format_duration(self.mpv.duration_sec.max(item.duration_sec))
                                );
                                let sub_g = p.layout_no_wrap(
                                    sub_txt,
                                    egui::FontId::monospace(12.0),
                                    Color32::from_rgb(156, 164, 194),
                                );
                                p.galley(
                                    egui::pos2(card_r.center().x - sub_g.size().x * 0.5, cov_r.bottom() + 64.0),
                                    sub_g,
                                    Color32::WHITE,
                                );

                                if self.mpv.playing {
                                    ctx.request_repaint();
                                }
                            } else if let Some(gl_state) = self.mpv.gl_state.clone() {
                                if self.mpv.file_loaded && self.mpv.meta.width > 0 && self.mpv.meta.height > 0 {
                                    let vsize = Vec2::new(self.mpv.meta.width as f32, self.mpv.meta.height as f32);
                                    let base_scale = (rect.width() / vsize.x).min(rect.height() / vsize.y);
                                    let draw_size = vsize * base_scale * self.zoom;

                                    let max_pan_x = ((draw_size.x - rect.width()) * 0.5).max(0.0);
                                    let max_pan_y = ((draw_size.y - rect.height()) * 0.5).max(0.0);
                                    if resp.dragged() && (max_pan_x > 0.0 || max_pan_y > 0.0) {
                                        self.pan += resp.drag_delta();
                                    }
                                    self.pan.x = self.pan.x.clamp(-max_pan_x, max_pan_x);
                                    self.pan.y = self.pan.y.clamp(-max_pan_y, max_pan_y);

                                    let img_rect = egui::Rect::from_center_size(rect.center() + self.pan, draw_size);
                                    let cb = egui::PaintCallback {
                                        rect: img_rect,
                                        callback: Arc::new(eframe::egui_glow::CallbackFn::new(move |info, painter| {
                                            let vp = info.viewport_in_pixels();
                                            let cl = info.clip_rect_in_pixels();
                                            let clip_px = [cl.left_px, cl.from_bottom_px, cl.width_px, cl.height_px];
                                            let dst_px = [
                                                vp.left_px,
                                                vp.from_bottom_px,
                                                vp.left_px + vp.width_px,
                                                vp.from_bottom_px + vp.height_px,
                                            ];
                                            if let Ok(mut g) = gl_state.lock() {
                                                g.paint(painter.gl(), vp.width_px, vp.height_px, clip_px, dst_px);
                                            }
                                        })),
                                    };
                                    ui.painter().with_clip_rect(rect).add(cb);
                                }
                                if !self.mpv.has_frame() {
                                    // Show the NEW video's own cached thumbnail cleanly while mpv decodes frame 0 (never stale old video!)
                                    if let Some(t) = self.request_thumb(&item) {
                                        let ts = t.size_vec2();
                                        let sc = (rect.width() / ts.x).min(rect.height() / ts.y);
                                        let img_r = egui::Rect::from_center_size(rect.center(), ts * sc);
                                        ui.painter().with_clip_rect(rect).image(
                                            t.id(),
                                            img_r,
                                            egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                            Color32::from_rgba_unmultiplied(255, 255, 255, 190),
                                        );
                                    }
                                    ui.put(rect, egui::Spinner::new());
                                }
                                else if self.mpv.is_seeking() {
                                    // Сик в разгаре: последний кадр заморожен в FBO,
                                    // поверх — только маленький спиннер, без серой вспышки.
                                    ui.put(rect, egui::Spinner::new());
                                }
                                if self.mpv.playing || !self.mpv.has_frame() || self.mpv.is_seeking() {
                                    ctx.request_repaint();
                                }
                            }
                        } else if !self.full_frames.is_empty() {
                            if self.full_frames.len() > 1 {
                                let (_, delay) = self.full_frames[self.gif_frame_idx];
                                if self.gif_last_tick.elapsed() >= delay {
                                    self.gif_frame_idx = (self.gif_frame_idx + 1) % self.full_frames.len();
                                    self.gif_last_tick = Instant::now();
                                }
                                let (_, next_delay) = self.full_frames[self.gif_frame_idx];
                                ctx.request_repaint_after(next_delay);
                            }
                            let tex = &self.full_frames[self.gif_frame_idx].0;
                            let tsize = tex.size_vec2();
                            let base_scale = (rect.width() / tsize.x).min(rect.height() / tsize.y);
                            let draw_size = tsize * base_scale * self.zoom;

                            let max_pan_x = ((draw_size.x - rect.width()) * 0.5).max(0.0);
                            let max_pan_y = ((draw_size.y - rect.height()) * 0.5).max(0.0);
                            if resp.dragged() && (max_pan_x > 0.0 || max_pan_y > 0.0) {
                                self.pan += resp.drag_delta();
                            }
                            self.pan.x = self.pan.x.clamp(-max_pan_x, max_pan_x);
                            self.pan.y = self.pan.y.clamp(-max_pan_y, max_pan_y);

                            let img_rect = egui::Rect::from_center_size(rect.center() + self.pan, draw_size);
                            let painter = ui.painter().with_clip_rect(rect);
                            painter.image(
                                tex.id(),
                                img_rect,
                                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        } else {
                            ui.put(rect, egui::Spinner::new());
                        }

                        // Fullscreen floating video control bar overlay (1.0s auto-hide, does not move video)
                        if self.is_fullscreen && item.media_type == "video" {
                            let near_bottom = self.prev_pointer_pos.map_or(false, |p| p.y >= rect.bottom() - 64.0);
                            let hide_delay = Duration::from_millis(1000);
                            let elapsed = self.last_mouse_activity.elapsed();
                            let show_controls = !self.mpv.playing || near_bottom || elapsed < hide_delay;
                            if show_controls && self.mpv.playing && !near_bottom {
                                ctx.request_repaint_after(hide_delay.saturating_sub(elapsed));
                            }
                            if show_controls {
                                let bar_w = (rect.width() - 32.0).max(260.0);
                                let inner_w = (bar_w - 24.0).max(200.0);
                                egui::Area::new(egui::Id::new("fs_video_controls_overlay"))
                                    .order(egui::Order::Foreground)
                                    .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -12.0))
                                    .show(ctx, |ui| {
                                        egui::Frame::none()
                                            .fill(Color32::from_rgba_unmultiplied(24, 24, 37, 225))
                                            .rounding(8.0)
                                            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(69, 71, 90)))
                                            .inner_margin(egui::Margin::symmetric(12.0, 8.0))
                                            .show(ui, |ui| {
                                                ui.set_width(inner_w);
                                                ui.set_max_width(inner_w);
                                                self.draw_video_controls_bar(ui, &item, inner_w);
                                            });
                                    });
                            }
                        }

                        // Subtle floating hover edge arrows (prev / next) in viewer
                        if let Some(p) = self.prev_pointer_pos {
                            let near_left = p.x >= rect.left() && p.x <= rect.left() + 72.0 && p.y >= rect.top() + 40.0 && p.y <= rect.bottom() - 68.0;
                            let near_right = p.x <= rect.right() && p.x >= rect.right() - 72.0 && p.y >= rect.top() + 40.0 && p.y <= rect.bottom() - 68.0;
                            if near_left && sel_idx > 0 {
                                let btn_r = egui::Rect::from_center_size(egui::pos2(rect.left() + 30.0, rect.center().y), Vec2::new(40.0, 56.0));
                                egui::Area::new(egui::Id::new("viewer_edge_prev"))
                                    .order(egui::Order::Foreground)
                                    .fixed_pos(btn_r.min)
                                    .show(ctx, |ui| {
                                        let b = egui::Button::new(RichText::new("‹").size(28.0).color(Color32::WHITE))
                                            .fill(Color32::from_rgba_unmultiplied(20, 22, 34, 195))
                                            .rounding(10.0)
                                            .min_size(Vec2::new(40.0, 56.0));
                                        if ui.add(b).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                            nav_delta = -1;
                                        }
                                    });
                            }
                            if near_right && sel_idx + 1 < self.total_count {
                                let btn_r = egui::Rect::from_center_size(egui::pos2(rect.right() - 30.0, rect.center().y), Vec2::new(40.0, 56.0));
                                egui::Area::new(egui::Id::new("viewer_edge_next"))
                                    .order(egui::Order::Foreground)
                                    .fixed_pos(btn_r.min)
                                    .show(ctx, |ui| {
                                        let b = egui::Button::new(RichText::new("›").size(28.0).color(Color32::WHITE))
                                            .fill(Color32::from_rgba_unmultiplied(20, 22, 34, 195))
                                            .rounding(10.0)
                                            .min_size(Vec2::new(40.0, 56.0));
                                        if ui.add(b).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                                            if sel_idx + 1 >= self.results.len() {
                                                self.load_more(ctx);
                                            }
                                            if sel_idx + 1 < self.results.len() {
                                                nav_delta = 1;
                                            }
                                        }
                                    });
                            }
                        }

                        // Brief floating HUD toast in viewer (Pause/Seek/Volume/Zoom feedback)
                        if let Some((ref msg, shown_at)) = self.hud_toast.clone() {
                            let elapsed = shown_at.elapsed().as_secs_f32();
                            if elapsed < 0.95 {
                                let alpha = if elapsed > 0.65 {
                                    ((0.95 - elapsed) / 0.30).clamp(0.0, 1.0)
                                } else {
                                    1.0
                                };
                                let bg_a = (215.0 * alpha) as u8;
                                let fg_a = (255.0 * alpha) as u8;
                                egui::Area::new(egui::Id::new("viewer_hud_toast"))
                                    .order(egui::Order::Foreground)
                                    .interactable(false)
                                    .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 24.0))
                                    .show(ctx, |ui| {
                                        egui::Frame::none()
                                            .fill(Color32::from_rgba_unmultiplied(18, 20, 32, bg_a))
                                            .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(137, 180, 250, (160.0 * alpha) as u8)))
                                            .rounding(14.0)
                                            .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(msg)
                                                        .size(14.0)
                                                        .strong()
                                                        .color(Color32::from_rgba_unmultiplied(235, 240, 255, fg_a)),
                                                );
                                            });
                                    });
                                ctx.request_repaint();
                            } else {
                                self.hud_toast = None;
                            }
                        }

                        if close_viewer {
                            self.save_current_watch_pos();
                            self.selected_idx = None;
                            self.mpv.stop();
                        } else if nav_delta != 0 {
                            let next = (sel_idx as isize + nav_delta).clamp(0, self.results.len() as isize - 1) as usize;
                            self.select_item(next, ctx);
                        }
                        return;
                    }
                }

                // AIMP Central View when browsing Audio section OR Audio mode inside ASMR
                if self.is_audio_player_view() {
                    self.draw_audio_central(ui, ctx);
                    return;
                }

                // Ctrl + Wheel smoothly resizes grid cards
                if ctx.input(|i| i.modifiers.ctrl || i.modifiers.command) {
                    let sy = ctx.input(|i| i.raw_scroll_delta.y);
                    if sy.abs() > 0.1 {
                        let delta = if sy > 0.0 { 16.0 } else { -16.0 };
                        self.grid_card_target = (self.grid_card_target + delta).clamp(145.0, 340.0);
                    }
                }

                // Fluid Edge-to-Edge Thumbnail Grid
                let avail_w = (ui.available_width() - 4.0).max(160.0);
                let gap = 8.0_f32;
                let cols = (((avail_w + gap) / (self.grid_card_target + gap)).floor() as usize).max(2);
                let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor().max(120.0);
                let thumb_h = (card_w * 0.92).clamp(130.0, 310.0);
                let card_h = thumb_h + 32.0;
                let items = self.results.clone();

                let scroll_out = egui::ScrollArea::vertical()
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysVisible)
            .show(ui, |ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(gap, gap);
                    for chunk_start in (0..items.len()).step_by(cols) {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for i in chunk_start..(chunk_start + cols).min(items.len()) {
                                let item = &items[i];
                                let tex = self.request_thumb(item);

                                let (card_rect, resp) = ui.allocate_exact_size(Vec2::new(card_w, card_h), egui::Sense::click());
                                let hovered = resp.hovered();
                                if hovered {
                                    ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                                }
                                if resp.clicked() {
                                    self.select_item(i, ctx);
                                }
                                resp.context_menu(|ui| {
                                    self.show_context_menu(ui, i, item, ctx);
                                });

                                let is_cur_audio = self.audio_mpv.active
                                    && self
                                        .audio_queue_idx
                                        .and_then(|qi| self.audio_queue.get(qi))
                                        .map(|qit| qit.id == item.id)
                                        .unwrap_or(false);
                                let painter = ui.painter();
                                let bg = if is_cur_audio {
                                    Color32::from_rgb(36, 56, 102)
                                } else if hovered {
                                    Color32::from_rgb(31, 34, 52)
                                } else {
                                    Color32::from_rgb(23, 25, 38)
                                };
                                let border = if is_cur_audio || hovered {
                                    Color32::from_rgb(137, 180, 250)
                                } else {
                                    Color32::from_rgb(42, 45, 64)
                                };
                                painter.rect(
                                    card_rect,
                                    8.0,
                                    bg,
                                    Stroke::new(if is_cur_audio { 1.8_f32 } else if hovered { 1.4_f32 } else { 1.0_f32 }, border),
                                );

                                // Thumbnail area
                                let thumb_rect = egui::Rect::from_min_size(
                                    card_rect.min + Vec2::new(4.0, 4.0),
                                    Vec2::new(card_w - 8.0, thumb_h - 4.0),
                                );
                                painter.rect_filled(thumb_rect, 6.0, Color32::from_rgb(15, 16, 25));

                                if let Some(t) = tex {
                                    let ts = t.size_vec2();
                                    // Preserve aspect ratio cleanly centered inside thumb_rect
                                    let sc = (thumb_rect.width() / ts.x).min(thumb_rect.height() / ts.y);
                                    let draw_sz = ts * sc;
                                    let img_r = egui::Rect::from_center_size(thumb_rect.center(), draw_sz);
                                    painter.with_clip_rect(thumb_rect).image(
                                        t.id(),
                                        img_r,
                                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                                        Color32::WHITE,
                                    );
                                } else if item.media_type == "audio" {
                                    let ico = if item.section_group == 4 { "🎧" } else { "🎵" };
                                    let igal = painter.layout_no_wrap(ico.to_string(), egui::FontId::proportional(42.0), Color32::from_rgb(124, 146, 200));
                                    painter.galley(thumb_rect.center() - igal.size() * 0.5, igal, Color32::WHITE);
                                }

                                // Helper to paint crisp translucent corner pills
                                let pill_font = egui::FontId::proportional(11.0);
                                let mono_font = egui::FontId::monospace(10.5);

                                // Top-left: series episode count pill
                                if item.episode_count > 1 {
                                    let txt = format!("{} сер.", item.episode_count);
                                    let gal = painter.layout_no_wrap(txt, pill_font.clone(), Color32::from_rgb(166, 227, 161));
                                    let pr = egui::Rect::from_min_size(
                                        thumb_rect.left_top() + Vec2::new(5.0, 5.0),
                                        gal.size() + Vec2::new(10.0, 4.0),
                                    );
                                    painter.rect_filled(pr, 5.0, Color32::from_rgba_unmultiplied(15, 17, 28, 215));
                                    painter.galley(pr.min + Vec2::new(5.0, 2.0), gal, Color32::WHITE);
                                }

                                // Top-right: Favorite star + rating badge
                                let mut tr_x = thumb_rect.right() - 5.0;
                                let tr_y = thumb_rect.top() + 5.0;
                                if let Some((rlbl, rcol)) = match item.rating.as_str() {
                                    "explicit" => Some(("18+", Color32::from_rgb(243, 139, 168))),
                                    "questionable" => Some(("Q", Color32::from_rgb(249, 226, 175))),
                                    "sensitive" => Some(("S", Color32::from_rgb(203, 166, 247))),
                                    _ => None,
                                } {
                                    let gal = painter.layout_no_wrap(rlbl.to_string(), pill_font.clone(), rcol);
                                    let sz = gal.size() + Vec2::new(8.0, 4.0);
                                    let pr = egui::Rect::from_min_size(egui::pos2(tr_x - sz.x, tr_y), sz);
                                    painter.rect_filled(pr, 5.0, Color32::from_rgba_unmultiplied(15, 17, 28, 210));
                                    painter.galley(pr.min + Vec2::new(4.0, 2.0), gal, Color32::WHITE);
                                    tr_x -= sz.x + 4.0;
                                }
                                if item.favorite != 0 {
                                    let gal = painter.layout_no_wrap("★".to_string(), pill_font.clone(), Color32::from_rgb(249, 226, 175));
                                    let sz = gal.size() + Vec2::new(8.0, 4.0);
                                    let pr = egui::Rect::from_min_size(egui::pos2(tr_x - sz.x, tr_y), sz);
                                    painter.rect_filled(pr, 5.0, Color32::from_rgba_unmultiplied(15, 17, 28, 215));
                                    painter.galley(pr.min + Vec2::new(4.0, 2.0), gal, Color32::WHITE);
                                }

                                // Bottom-right: Video or Audio duration pill
                                if (item.media_type == "video" || item.media_type == "audio") && item.episode_count <= 1 {
                                    let ico = if item.media_type == "audio" { "🎵" } else { "▶" };
                                    let txt = format!("{} {}", ico, format_duration(item.duration_sec));
                                    let gal = painter.layout_no_wrap(txt, mono_font, Color32::from_rgb(235, 240, 255));
                                    let sz = gal.size() + Vec2::new(10.0, 4.0);
                                    let pr = egui::Rect::from_min_size(
                                        egui::pos2(thumb_rect.right() - sz.x - 5.0, thumb_rect.bottom() - sz.y - 5.0),
                                        sz,
                                    );
                                    painter.rect_filled(pr, 5.0, Color32::from_rgba_unmultiplied(15, 17, 28, 215));
                                    painter.galley(pr.min + Vec2::new(5.0, 2.0), gal, Color32::WHITE);
                                }

                                // Single-line clipped caption below thumbnail (include meaningful filename alongside creator!)
                                let nice_name = meaningful_filename(&item.rel_path);
                                let sub = if !item.title.is_empty() {
                                    if item.media_type == "audio" {
                                        if !item.artist.is_empty() {
                                            format!("{} • {}", item.artist, item.title)
                                        } else {
                                            format!("{} ({})", item.title, item.subtype)
                                        }
                                    } else if item.episode_count > 1 {
                                        format!("{} • {}", item.title, item.subtype)
                                    } else if !item.season.is_empty() {
                                        format!("{} • {} {}", item.title, item.season, item.episode)
                                    } else {
                                        format!("{} ({})", item.title, item.subtype)
                                    }
                                } else if !item.creator.is_empty() {
                                    if let Some(ref nm) = nice_name {
                                        format!("{} • {}", item.creator, nm)
                                    } else {
                                        item.creator.clone()
                                    }
                                } else if let Some(ref nm) = nice_name {
                                    nm.clone()
                                } else {
                                    item.category.clone()
                                };
                                if hovered && sub.chars().count() > 24 {
                                    resp.on_hover_text(sub.trim());
                                }
                                let cap_rect = egui::Rect::from_min_max(
                                    egui::pos2(card_rect.left() + 7.0, thumb_rect.bottom() + 4.0),
                                    egui::pos2(card_rect.right() - 7.0, card_rect.bottom() - 4.0),
                                );
                                let cap_col = if hovered {
                                    Color32::from_rgb(235, 240, 255)
                                } else {
                                    Color32::from_rgb(180, 189, 218)
                                };
                                let gal = painter.layout_no_wrap(sub.trim().to_string(), egui::FontId::proportional(12.0), cap_col);
                                painter.with_clip_rect(cap_rect).galley(
                                    egui::pos2(cap_rect.left(), cap_rect.center().y - gal.size().y * 0.5),
                                    gal,
                                    Color32::WHITE,
                                );
                            }
                        });
                    }
                });

                if self.results.len() < self.total_count {
                    let near_bottom = scroll_out.state.offset.y + scroll_out.inner_rect.height() >= scroll_out.content_size.y - 350.0;
                    if near_bottom {
                        self.load_more(ctx);
                    }
                }
            });

        // Global HUD toast outside lightbox (for Audio play, Back/Forward, Favorite, etc.)
        if self.selected_idx.is_none() {
            if let Some((ref msg, shown_at)) = self.hud_toast.clone() {
                let elapsed = shown_at.elapsed().as_secs_f32();
                if elapsed < 1.15 {
                    let alpha = if elapsed > 0.80 {
                        ((1.15 - elapsed) / 0.35).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    egui::Area::new(egui::Id::new("global_hud_toast"))
                        .order(egui::Order::Foreground)
                        .interactable(false)
                        .anchor(egui::Align2::CENTER_TOP, egui::vec2(0.0, 48.0))
                        .show(ctx, |ui| {
                            egui::Frame::none()
                                .fill(Color32::from_rgba_unmultiplied(18, 20, 32, (220.0 * alpha) as u8))
                                .stroke(Stroke::new(1.0_f32, Color32::from_rgba_unmultiplied(137, 180, 250, (170.0 * alpha) as u8)))
                                .rounding(14.0)
                                .inner_margin(egui::Margin::symmetric(14.0, 6.0))
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(msg)
                                            .size(13.5)
                                            .strong()
                                            .color(Color32::from_rgba_unmultiplied(235, 240, 255, (255.0 * alpha) as u8)),
                                    );
                                });
                        });
                    ctx.request_repaint();
                } else {
                    self.hud_toast = None;
                }
            }
        }

        // Delete confirmation modal (Escape bug fixed!)
        if let Some(del_idx) = self.confirm_delete_idx {
            let mut close_modal = false;
            if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
                close_modal = true;
            }
            if let Some(del_item) = self.results.get(del_idx).cloned() {
                egui::Window::new("Подтверждение удаления")
                    .collapsible(false)
                    .resizable(false)
                    .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                    .show(ctx, |ui| {
                        ui.set_min_width(360.0);
                        ui.label("Вы действительно хотите удалить этот файл с диска?");
                        ui.add_space(6.0);
                        ui.label(
                            RichText::new(del_item.actual_path().to_string_lossy().to_string())
                                .small()
                                .color(Color32::from_rgb(166, 173, 200)),
                        );
                        ui.add_space(12.0);
                        ui.horizontal(|ui| {
                            let del_btn = egui::Button::new(
                                RichText::new("🗑 Да, удалить").color(Color32::from_rgb(24, 24, 37)).strong(),
                            )
                            .fill(Color32::from_rgb(243, 139, 168));
                            if ui.add(del_btn).clicked() {
                                self.delete_item(del_idx, ctx);
                                close_modal = true;
                            }
                            if ui.button("Отмена").clicked() {
                                close_modal = true;
                            }
                        });
                    });
            } else {
                close_modal = true;
            }
            if close_modal {
                self.confirm_delete_idx = None;
            }
        }
    }
}

fn probe_duration(ffprobe: &str, full: &Path) -> f64 {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x08000000;
    if let Ok(out) = Command::new(ffprobe)
        .args([
            "-v", "error", "-show_entries", "format=duration",
            "-of", "default=noprint_wrappers=1:nokey=1",
            &full.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    {
        if let Ok(s) = std::str::from_utf8(&out.stdout) {
            return s.trim().parse::<f64>().unwrap_or(0.0);
        }
    }
    0.0
}

fn rescan_local_library() -> (usize, usize) {
    use std::os::windows::process::CommandExt;
    use std::process::Stdio;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let Ok(conn) = Connection::open(db_path()) else {
        return (0, 0);
    };
    let _ = conn.busy_timeout(Duration::from_millis(5000));
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");

    let mut existing: HashMap<(String, String), (i64, String)> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, media_type, rel_path FROM images") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
            for r in rows.flatten() {
                existing.insert((r.1, r.2.to_lowercase()), (r.0, r.2));
            }
        }
    }

    fn walk_dir(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("_duplicates") {
                        continue;
                    }
                }
                walk_dir(&p, out);
            } else {
                out.push(p);
            }
        }
    }

    let img_exts = ["jpg", "jpeg", "png", "gif", "webp", "bmp"];
    let vid_exts = ["mp4", "webm", "mkv", "avi", "mov", "m4v"];
    let aud_exts = ["mp3", "flac", "opus", "wav", "aac", "m4a", "ogg", "3gpp", "amr", "wma", "mkv"];
    let mut seen_ids: HashSet<i64> = HashSet::new();
    let mut to_insert: Vec<(String, &'static str, i64, &'static str, String, i64, i64, PathBuf)> = Vec::new();
    let mut audio_to_insert: Vec<(String, i64, &'static str, &'static str, String, String, String, String, String, String, i64, i64, PathBuf)> = Vec::new();

    for (mtype, base, exts) in [
        ("image", img_base_dir(), &img_exts[..]),
        ("video", vid_base_dir(), &vid_exts[..]),
        ("audio", aud_base_dir(), &aud_exts[..]),
    ] {
        let mut files = Vec::new();
        walk_dir(&base, &mut files);
        for full in files {
            let ext = full.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            if !exts.contains(&ext.as_str()) {
                continue;
            }
            let Ok(rel_p) = full.strip_prefix(&base) else { continue };
            let rel = rel_p.to_string_lossy().to_string();
            let rel_low = rel.to_lowercase();
            if mtype == "audio" && ext == "mkv" && !(rel_low.starts_with("болтология") || rel_low.starts_with("asmr")) {
                continue;
            }
            let key = (mtype.to_string(), rel_low.clone());
            if let Some((id, _)) = existing.get(&key) {
                seen_ids.insert(*id);
                continue;
            }
            let mtime = fs::metadata(&full)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            if mtype == "audio" {
                let parts: Vec<&str> = rel.split('\\').collect();
                let top_low = parts.first().copied().unwrap_or("").to_lowercase();
                let (sec, cat, subtype, extra_tag) = if top_low == "asmr" {
                    if rel_low.contains("\\исходники\\") {
                        (4, "audio_asmr_raw", "Исходники", "asmr исходники")
                    } else {
                        (4, "audio_asmr", "ASMR", "asmr")
                    }
                } else if top_low == "аудиохорни" {
                    if rel_low.contains("\\исходники\\") {
                        (4, "audio_asmr_raw", "Исходники", "asmr аудиохорни исходники")
                    } else {
                        (4, "audio_horny", "Аудиохорни", "asmr аудиохорни")
                    }
                } else if top_low == "музыка" {
                    (6, "audio_music", "Музыка", "музыка")
                } else if top_low == "смешнявки" {
                    (6, "audio_memes", "Смешнявки", "мем")
                } else if top_low == "болтология" {
                    if parts.get(1).map(|s| s.to_lowercase().contains("аудиокниг")).unwrap_or(false) {
                        (6, "audio_books", "Аудиокниги", "аудиокниги")
                    } else {
                        (6, "audio_talk", "Болтология", "болтология")
                    }
                } else if top_low == "звонки" {
                    (6, "audio_calls", "Звонки", "звонки")
                } else if top_low == "звуки разного" {
                    (6, "audio_sfx", "Звуки", "звуки")
                } else if top_low == "не моё" {
                    (6, "audio_other", "Не моё", "")
                } else {
                    (6, "audio_other", "Прочее", "")
                };
                let stem = full.file_stem().and_then(|s| s.to_str()).unwrap_or("").trim().to_string();
                let (mut artist, title) = if let Some((a, t)) = stem.split_once(" - ") {
                    (a.trim().to_string(), t.trim().to_string())
                } else {
                    (String::new(), stem)
                };
                let album = if parts.len() >= 3 && (top_low == "музыка" || top_low == "болтология") {
                    parts[parts.len() - 2].trim().to_string()
                } else {
                    String::new()
                };
                if artist.is_empty() && parts.len() >= 3 && !parts[1].starts_with('!') {
                    artist = parts[1].trim().to_string();
                }
                let creator = artist.to_lowercase().replace(' ', "_");
                let tags_str = format!("аудио {} cat:{}", extra_tag, cat).trim().to_string();
                let sort_rank = if !artist.is_empty() { 0 } else if !album.is_empty() { 1 } else { 3 };
                audio_to_insert.push((rel, sec, cat, subtype, creator, title, artist, album, ext, tags_str, sort_rank, mtime, full));
                continue;
            }
            let (sec, cat) = if mtype == "video" {
                if rel_low.contains("asmr") {
                    (4, "video_asmr")
                } else if rel_low.contains("фильмы и сериалы") {
                    (5, "video_movies")
                } else if rel_low.contains("порно") || rel_low.contains("эротик") {
                    (1, "video_porn")
                } else if rel_low.contains("мем") || rel_low.contains("смешняв") {
                    (2, "video_memes")
                } else if rel_low.contains("гиф") {
                    (2, "video_gifs")
                } else {
                    (3, "video")
                }
            } else if rel_low.contains("порно") || rel_low.contains("эротик") {
                (1, "drawn")
            } else if rel_low.contains("смешняв") {
                (2, "memes")
            } else if rel_low.contains("арты") {
                (3, "art")
            } else {
                (3, "screenshots")
            };
            let parts: Vec<&str> = rel.split('\\').collect();
            let creator = if parts.len() >= 3 {
                let cand = parts[parts.len() - 2].trim();
                let cl = cand.to_lowercase();
                if cl.starts_with('!') || cl.contains("прочее") || cl.contains("unsort") || cl == "смешнявки" {
                    String::new()
                } else {
                    cl.replace(' ', "_")
                }
            } else {
                String::new()
            };
            let sort_rank = if rel_low.contains("!unsort") || rel_low.contains("!other") || rel_low.contains("прочее") {
                4
            } else if !creator.is_empty() {
                0
            } else {
                3
            };
            to_insert.push((rel, mtype, sec, cat, creator, sort_rank, mtime, full));
        }
    }

    // Удаляем запись только если файла действительно нет: если скан не увидел папку,
    // существующие записи не должны пропасть из БД.
    let to_remove: Vec<(i64, String, String)> = existing
        .into_iter()
        .filter(|(_, (id, _))| !seen_ids.contains(id))
        .map(|((mtype, _), (id, rel))| (id, mtype, rel))
        .filter(|(_, mtype, rel)| {
            let base = match mtype.as_str() {
                "video" => vid_base_dir(),
                "audio" => aud_base_dir(),
                _ => img_base_dir(),
            };
            !base.join(rel).exists()
        })
        .collect();

    if to_insert.is_empty() && audio_to_insert.is_empty() && to_remove.is_empty() {
        return (0, 0);
    }

    let ffmpeg = find_ffmpeg_tool("ffmpeg.exe");
    let ffprobe = find_ffmpeg_tool("ffprobe.exe");
    let _ = fs::create_dir_all(vid_thumb_dir());

    // Длительность через ffprobe считаем ДО транзакции: иначе write-lock
    // держится минутами и записи UI (избранное, история) отваливаются по busy.
    let prepared: Vec<(String, &'static str, i64, &'static str, String, i64, i64, PathBuf, f64)> = to_insert
        .into_iter()
        .map(|(rel, mtype, sec, cat, creator, sort_rank, mtime, full)| {
            let dur = if mtype == "video" { probe_duration(&ffprobe, &full) } else { 0.0 };
            (rel, mtype, sec, cat, creator, sort_rank, mtime, full, dur)
        })
        .collect();
    let prepared_audio: Vec<(String, i64, &'static str, &'static str, String, String, String, String, String, String, i64, i64, PathBuf, f64)> = audio_to_insert
        .into_iter()
        .map(|(rel, sec, cat, subtype, creator, title, artist, album, codec, tags_str, sort_rank, mtime, full)| {
            let dur = probe_duration(&ffprobe, &full);
            (rel, sec, cat, subtype, creator, title, artist, album, codec, tags_str, sort_rank, mtime, full, dur)
        })
        .collect();

    let mut added = 0usize;
    if conn.execute_batch("BEGIN IMMEDIATE;").is_err() {
        return (0, 0);
    }
    let mut new_videos: Vec<(i64, PathBuf)> = Vec::new();
    for (rel, mtype, sec, cat, creator, sort_rank, mtime, full, dur) in prepared {
        if conn
            .execute(
                "INSERT INTO images (rel_path, media_type, section_group, category, creator, sort_rank, mtime, duration_sec) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![rel, mtype, sec, cat, creator, sort_rank, mtime, dur],
            )
            .is_ok()
        {
            let new_id = conn.last_insert_rowid();
            let _ = conn.execute(
                "INSERT INTO images_fts(rowid, rel_path, creator, title, tags_str, ocr_text) VALUES (?, ?, ?, '', '', '')",
                rusqlite::params![new_id, rel, creator],
            );
            if mtype == "video" {
                new_videos.push((new_id, full));
            }
            added += 1;
        }
    }
    for (rel, sec, cat, subtype, creator, title, artist, album, codec, tags_str, sort_rank, mtime, _full, dur) in prepared_audio {
        if conn
            .execute(
                "INSERT INTO images (rel_path, media_type, section_group, category, creator, title, subtype, tags_str, sort_rank, mtime, duration_sec, artist, album, audio_codec) VALUES (?, 'audio', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                rusqlite::params![rel, sec, cat, creator, title, subtype, tags_str, sort_rank, mtime, dur, artist, album, codec],
            )
            .is_ok()
        {
            let new_id = conn.last_insert_rowid();
            let _ = conn.execute(
                "INSERT INTO images_fts(rowid, rel_path, creator, title, tags_str, ocr_text) VALUES (?, ?, ?, ?, ?, '')",
                rusqlite::params![new_id, rel, artist, format!("{} {}", title, album).trim(), tags_str],
            );
            added += 1;
        }
    }
    let mut removed = 0usize;
    for (id, _mtype, _rel) in to_remove {
        let _ = conn.execute("DELETE FROM image_tags WHERE image_id = ?", [id]);
        let _ = conn.execute("DELETE FROM images WHERE id = ?", [id]);
        removed += 1;
    }
    if conn.execute_batch("COMMIT;").is_err() {
        let _ = conn.execute_batch("ROLLBACK;");
        return (0, 0);
    }

    // Миниатюры видео генерируем после коммита, чтобы не держать блокировку БД.
    for (new_id, full) in new_videos {
        let thumb_name = format!("auto_{}.jpg", new_id);
        let thumb_path = vid_thumb_dir().join(&thumb_name);
        if thumb_path.exists() {
            continue;
        }
        let _ = Command::new(&ffmpeg)
            .args([
                "-y", "-ss", "00:00:03", "-i", &full.to_string_lossy(),
                "-frames:v", "1", "-vf", "scale=320:-1", "-q:v", "4",
                &thumb_path.to_string_lossy(),
            ])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if thumb_path.exists() {
            let _ = conn.execute("UPDATE images SET thumb_rel = ? WHERE id = ?", rusqlite::params![thumb_name, new_id]);
        }
    }
    (added, removed)
}

fn copy_image_to_clipboard(path: &Path) {
    if let Ok(img) = image::open(path) {
        let rgba = img.to_rgba8();
        let (w, h) = (rgba.width() as usize, rgba.height() as usize);
        if let Ok(mut cb) = Clipboard::new() {
            let _ = cb.set_image(ImageData {
                width: w,
                height: h,
                bytes: Cow::Owned(rgba.into_raw()),
            });
        }
    }
}

fn load_frames(req: &LoadReq, is_local: bool) -> (Vec<(ColorImage, Duration)>, Option<(u32, u32)>) {
    let decode_gif = !req.is_thumb;

    // CRITICAL: Never fs::read() an empty path or raw audio file (.mp3/.flac/.wav) as an image!
    if req.source.is_empty() || (is_local && is_audio_ext(&req.source)) {
        return (Vec::new(), None);
    }

    // CRITICAL: Never fs::read() a raw video file (.mp4/.mkv/.avi) into RAM as an image!
    if is_local && req.is_video && is_video_ext(&req.source) {
        let auto_thumb = vid_thumb_dir().join(format!("auto_{}.jpg", req.item_id));
        if !auto_thumb.exists() {
            use std::os::windows::process::CommandExt;
            use std::process::Stdio;
            let _ = Command::new(find_ffmpeg_tool("ffmpeg.exe"))
                .args([
                    "-y", "-ss", "00:00:03", "-i", &req.source,
                    "-frames:v", "1", "-vf", "scale=320:-1", "-q:v", "4",
                    &auto_thumb.to_string_lossy(),
                ])
                .creation_flags(0x08000000)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Ok(bytes) = fs::read(&auto_thumb) {
            if let Ok(img) = image::load_from_memory(&bytes) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                return (
                    vec![(
                        ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                        Duration::from_millis(100),
                    )],
                    None,
                );
            }
        }
        return (Vec::new(), None);
    }

    // Fast disk thumbnail cache for local images (shared with LocalBooruServer)
    if is_local && req.is_thumb && !req.is_video && !req.is_audio {
        let cache_path = img_thumb_dir().join(format!("{}.jpg", req.item_id));
        if let Ok(bytes) = fs::read(&cache_path) {
            if let Ok(img) = image::load_from_memory(&bytes) {
                let rgba = img.to_rgba8();
                let size = [rgba.width() as usize, rgba.height() as usize];
                return (
                    vec![(
                        ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                        Duration::from_millis(100),
                    )],
                    None,
                );
            }
        }
    }

    let bytes: Vec<u8> = if req.source.starts_with("http://") || req.source.starts_with("https://") {
        let Ok(resp) = ureq::get(&req.source).timeout(Duration::from_secs(15)).call() else {
            return (Vec::new(), None);
        };
        let mut buf = Vec::new();
        if resp.into_reader().read_to_end(&mut buf).is_err() {
            return (Vec::new(), None);
        }
        buf
    } else {
        match fs::read(&req.source) {
            Ok(b) => b,
            Err(_) => return (Vec::new(), None),
        }
    };

    let is_gif = decode_gif && (req.source.to_ascii_lowercase().ends_with(".gif") || bytes.starts_with(b"GIF8"));
    if is_gif {
        if let Ok(decoder) = GifDecoder::new(std::io::Cursor::new(&bytes)) {
            let mut orig_dims = None;
            let mut out: Vec<(ColorImage, Duration)> = Vec::new();
            let mut total_bytes = 0usize;
            // Декодируем лениво: collect_frames() тянул в память ВСЕ кадры GIF
            // (и только потом обрезал до 300), что легко устраивало OOM.
            for f in decoder.into_frames().take(300) {
                let Ok(f) = f else { continue };
                let (num, den) = f.delay().numer_denom_ms();
                let ms = if den == 0 { 80 } else { (num / den).max(20) };
                let dyn_img = image::DynamicImage::ImageRgba8(f.into_buffer());
                if orig_dims.is_none() {
                    orig_dims = Some((dyn_img.width(), dyn_img.height()));
                }
                let resized = if dyn_img.width() > 1280 || dyn_img.height() > 1280 {
                    dyn_img.thumbnail(1280, 1280)
                } else {
                    dyn_img
                };
                let rgba = resized.to_rgba8();
                total_bytes += rgba.as_raw().len();
                if total_bytes > 256 * 1024 * 1024 {
                    break;
                }
                let size = [rgba.width() as usize, rgba.height() as usize];
                out.push((
                    ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                    Duration::from_millis(ms as u64),
                ));
            }
            if !out.is_empty() {
                return (out, orig_dims);
            }
        }
    }

    if let Ok(img) = image::load_from_memory(&bytes) {
        let orig_dims = Some((img.width(), img.height()));
        let resized = if img.width() > req.max_dim || img.height() > req.max_dim {
            if req.is_thumb {
                img.resize(req.max_dim, req.max_dim, FilterType::Triangle)
            } else {
                img.thumbnail(req.max_dim, req.max_dim)
            }
        } else {
            img
        };

        // Write disk thumbnail cache for future instant scrolls
        if is_local && req.is_thumb && !req.is_video && !req.is_audio {
            let cache_path = img_thumb_dir().join(format!("{}.jpg", req.item_id));
            let mut jpg = std::io::Cursor::new(Vec::new());
            if resized.write_to(&mut jpg, image::ImageFormat::Jpeg).is_ok() {
                let _ = fs::write(&cache_path, jpg.into_inner());
            }
        }

        let rgba = resized.to_rgba8();
        let size = [rgba.width() as usize, rgba.height() as usize];
        return (
            vec![(
                ColorImage::from_rgba_unmultiplied(size, rgba.as_raw()),
                Duration::from_millis(100),
            )],
            orig_dims,
        );
    }
    (Vec::new(), None)
}

fn setup_dark_style_and_fonts(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = Color32::from_rgb(24, 25, 38);
    visuals.panel_fill = Color32::from_rgb(20, 21, 32);
    visuals.extreme_bg_color = Color32::from_rgb(15, 16, 25);
    visuals.faint_bg_color = Color32::from_rgb(28, 30, 44);
    visuals.window_rounding = egui::Rounding::same(10.0);
    visuals.menu_rounding = egui::Rounding::same(8.0);
    visuals.window_stroke = Stroke::new(1.0_f32, Color32::from_rgb(54, 58, 79));

    visuals.selection.bg_fill = Color32::from_rgb(45, 76, 136);
    visuals.selection.stroke = Stroke::new(1.0_f32, Color32::from_rgb(137, 180, 250));

    let r = egui::Rounding::same(6.0);
    visuals.widgets.noninteractive.bg_fill = Color32::from_rgb(24, 25, 38);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(43, 46, 64));
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(205, 214, 244));
    visuals.widgets.noninteractive.rounding = r;

    visuals.widgets.inactive.bg_fill = Color32::from_rgb(36, 39, 58);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(33, 35, 52);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(50, 54, 76));
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(205, 214, 244));
    visuals.widgets.inactive.rounding = r;

    visuals.widgets.hovered.bg_fill = Color32::from_rgb(50, 54, 78);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(46, 50, 72);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(116, 152, 214));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.hovered.rounding = r;

    visuals.widgets.active.bg_fill = Color32::from_rgb(65, 92, 148);
    visuals.widgets.active.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(137, 180, 250));
    visuals.widgets.active.fg_stroke = Stroke::new(1.0_f32, Color32::WHITE);
    visuals.widgets.active.rounding = r;

    visuals.widgets.open.bg_fill = Color32::from_rgb(44, 48, 70);
    visuals.widgets.open.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(137, 180, 250));
    visuals.widgets.open.rounding = r;

    ctx.set_visuals(visuals);

    ctx.style_mut(|s| {
        s.spacing.button_padding = Vec2::new(9.0, 4.5);
        s.spacing.item_spacing = Vec2::new(7.0, 6.0);
        s.spacing.scroll = egui::style::ScrollStyle {
            floating: false,
            bar_width: 7.0,
            bar_inner_margin: 4.0,
            bar_outer_margin: 2.0,
            ..Default::default()
        };
    });

    let segoeui = std::env::var_os("WINDIR")
        .map(|w| PathBuf::from(w).join(r"Fonts\segoeui.ttf"))
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows\Fonts\segoeui.ttf"));
    if let Ok(bytes) = fs::read(segoeui) {
        let mut fonts = FontDefinitions::default();
        fonts.font_data.insert("segoeui".to_owned(), FontData::from_owned(bytes));
        fonts
            .families
            .entry(FontFamily::Proportional)
            .or_default()
            .insert(0, "segoeui".to_owned());
        ctx.set_fonts(fonts);
    }
}

fn current_monitor_rect_pts(ctx: &egui::Context) -> (egui::Pos2, Vec2) {
    #[repr(C)]
    struct WinRect {
        left: i32,
        top: i32,
        right: i32,
        bottom: i32,
    }
    #[repr(C)]
    struct MonitorInfo {
        cb_size: u32,
        rc_monitor: WinRect,
        rc_work: WinRect,
        flags: u32,
    }
    #[link(name = "user32")]
    extern "system" {
        fn GetActiveWindow() -> *mut core::ffi::c_void;
        fn MonitorFromWindow(hwnd: *mut core::ffi::c_void, flags: u32) -> *mut core::ffi::c_void;
        fn GetMonitorInfoW(hmonitor: *mut core::ffi::c_void, lpmi: *mut MonitorInfo) -> i32;
    }

    let ppp = ctx.pixels_per_point().max(1.0);
    unsafe {
        let hwnd = GetActiveWindow();
        if !hwnd.is_null() {
            let hmon = MonitorFromWindow(hwnd, 2);
            if !hmon.is_null() {
                let mut mi: MonitorInfo = core::mem::zeroed();
                mi.cb_size = core::mem::size_of::<MonitorInfo>() as u32;
                if GetMonitorInfoW(hmon, &mut mi) != 0 {
                    let pos = egui::pos2(mi.rc_monitor.left as f32 / ppp, mi.rc_monitor.top as f32 / ppp);
                    let size = egui::vec2(
                        (mi.rc_monitor.right - mi.rc_monitor.left) as f32 / ppp,
                        (mi.rc_monitor.bottom - mi.rc_monitor.top) as f32 / ppp,
                    );
                    return (pos, size);
                }
            }
        }
    }
    let mon = ctx.input(|i| i.viewport().monitor_size).unwrap_or(Vec2::new(1920.0, 1080.0));
    (egui::pos2(0.0, 0.0), mon)
}

fn apply_fullscreen(ctx: &egui::Context, fullscreen: bool, was_maximized: bool, restore_rect: Option<egui::Rect>) {
    if fullscreen {
        let (pos, mon) = current_monitor_rect_pts(ctx);
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(mon.x, mon.y + 1.0)));
    } else {
        ctx.send_viewport_cmd(egui::ViewportCommand::Decorations(true));
        if let Some(r) = restore_rect {
            ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(r.min));
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(r.size()));
        }
        if was_maximized {
            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
        } else if restore_rect.is_none() {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1400.0, 880.0)));
        }
    }
}

fn main() -> eframe::Result<()> {
    let saved_win = fs::read_to_string(window_state_path()).unwrap_or_else(|_| "maximized".to_string());
    let saved_win = saved_win.trim();
    let mut viewport = egui::ViewportBuilder::default().with_title("LocalBooru");
    if saved_win == "fullscreen" {
        viewport = viewport
            .with_decorations(false)
            .with_position([0.0, 0.0])
            .with_inner_size([1920.0, 1081.0]);
    } else if saved_win == "maximized" {
        viewport = viewport.with_maximized(true);
    } else {
        viewport = viewport.with_inner_size([1400.0, 880.0]);
    }
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../icon.png")) {
        viewport = viewport.with_icon(Arc::new(icon));
    }
    let options = eframe::NativeOptions {
        viewport,
        persist_window: false,
        ..Default::default()
    };
    eframe::run_native(
        "LocalBooru",
        options,
        Box::new(|cc| Ok(Box::new(LocalBooruApp::new(cc)))),
    )
}
