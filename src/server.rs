#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use image::imageops::FilterType;
use rusqlite::{params_from_iter, Connection, OpenFlags};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use tiny_http::{Header, Method, Request, Response, Server, StatusCode};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const INDEX_HTML: &str = include_str!("../web/index.html");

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

#[derive(Serialize, Clone)]
struct TagDto {
    name: String,
    kind: String,
    cnt: i64,
}

#[derive(Serialize, Clone)]
struct ItemDto {
    id: i64,
    rel_path: String,
    media_type: String,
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
    favorite: i64,
    episode_count: i64,
    artist: String,
    album: String,
    bitrate_kbps: i64,
    audio_codec: String,
    view_count: i64,
}

#[derive(Serialize)]
struct SearchResp {
    total: usize,
    items: Vec<ItemDto>,
}

#[derive(Serialize)]
struct FileMetaDto {
    file_size: u64,
    width: u32,
    height: u32,
    pos_sec: f64,
    duration_sec: f64,
}

struct SharedState {
    tags: Vec<TagDto>,
    exact_tag_set: HashSet<String>,
    ffmpeg_exe: String,
    write_lock: Mutex<()>,
}

fn find_tool(exe_name: &str) -> String {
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

fn open_db_ro() -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(3000));
    Ok(conn)
}

fn open_db_rw() -> rusqlite::Result<Connection> {
    let conn = Connection::open(db_path())?;
    let _ = conn.busy_timeout(std::time::Duration::from_millis(5000));
    let _ = conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;");
    Ok(conn)
}

fn url_decode(s: &str) -> String {
    let mut out = Vec::with_capacity(s.len());
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(val) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16) {
                out.push(val);
                i += 3;
                continue;
            }
        } else if b[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(url: &str) -> (&str, HashMap<String, String>) {
    if let Some((path, qs)) = url.split_once('?') {
        let mut map = HashMap::new();
        for pair in qs.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                map.insert(url_decode(k), url_decode(v));
            }
        }
        (path, map)
    } else {
        (url, HashMap::new())
    }
}

fn base_dir_for(media_type: &str) -> PathBuf {
    match media_type {
        "video" => vid_base_dir(),
        "audio" => aud_base_dir(),
        _ => img_base_dir(),
    }
}

/// Joins a DB-provided relative path onto a trusted base dir and rejects anything
/// that escapes it: absolute paths, drive/UNC prefixes, `..` components and
/// symlinks/junctions resolving outside the base.
fn safe_join(base: impl AsRef<Path>, rel: &str) -> Option<PathBuf> {
    if rel.is_empty() {
        return None;
    }
    let rel_path = Path::new(rel);
    if rel_path.is_absolute() {
        return None;
    }
    if rel_path
        .components()
        .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
    {
        return None;
    }
    let base_canon = base.as_ref().canonicalize().ok()?;
    let full_canon = base_canon.join(rel_path).canonicalize().ok()?;
    if full_canon.starts_with(&base_canon) {
        Some(full_canon)
    } else {
        None
    }
}

fn lock_write(shared: &SharedState) -> MutexGuard<'_, ()> {
    shared
        .write_lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn add_header_str<W: std::io::Write + std::io::Read>(resp: &mut Response<W>, name: &str, value: &str) {
    if let Ok(h) = Header::from_bytes(name, value) {
        resp.add_header(h);
    }
}

fn headers(pairs: &[(&str, &str)]) -> Vec<Header> {
    pairs
        .iter()
        .filter_map(|(name, value)| Header::from_bytes(*name, *value).ok())
        .collect()
}

fn mime_for_path(p: &Path) -> &'static str {
    match p.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase().as_str() {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "opus" => "audio/opus",
        "ogg" => "audio/ogg",
        "wav" => "audio/wav",
        "aac" => "audio/aac",
        "m4a" => "audio/mp4",
        "3gpp" => "audio/3gpp",
        "amr" => "audio/amr",
        "wma" => "audio/x-ms-wma",
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "application/octet-stream",
    }
}

fn json_resp<T: Serialize>(val: &T) -> Response<Cursor<Vec<u8>>> {
    let body = serde_json::to_vec(val).unwrap_or_else(|_| b"{}".to_vec());
    let mut resp = Response::from_data(body);
    add_header_str(&mut resp, "Content-Type", "application/json; charset=utf-8");
    add_header_str(&mut resp, "Access-Control-Allow-Origin", "*");
    resp
}

fn row_to_item(row: &rusqlite::Row<'_>) -> rusqlite::Result<ItemDto> {
    Ok(ItemDto {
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

fn handle_search(params_map: &HashMap<String, String>, shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let conn = match open_db_ro() {
        Ok(c) => c,
        Err(_) => return Response::empty(500).with_data(Cursor::new(Vec::new()), Some(0)),
    };

    let section: i64 = params_map.get("section").and_then(|s| s.parse().ok()).unwrap_or(3);
    let media = params_map.get("media").map(|s| s.as_str()).unwrap_or("all");
    let subtype = params_map.get("subtype").map(|s| s.trim()).unwrap_or("");
    let artist = params_map.get("artist").map(|s| s.trim()).unwrap_or("");
    let album = params_map.get("album").map(|s| s.trim()).unwrap_or("");
    let sort = params_map.get("sort").map(|s| s.as_str()).unwrap_or("default");
    let group_series = params_map.get("group_series").map(|s| s == "1" || s == "true").unwrap_or(false);
    let q = params_map.get("q").map(|s| s.trim()).unwrap_or("");
    let offset: i64 = params_map.get("offset").and_then(|s| s.parse().ok()).unwrap_or(0).max(0);
    let limit: i64 = params_map.get("limit").and_then(|s| s.parse().ok()).unwrap_or(60).clamp(1, 200);

    let mut where_clauses: Vec<String> = Vec::new();
    let mut sql_params: Vec<rusqlite::types::Value> = Vec::new();

    if (1..=6).contains(&section) {
        where_clauses.push("section_group = ?".to_string());
        sql_params.push(section.into());
    }
    if media == "image" {
        where_clauses.push("media_type = 'image'".to_string());
    } else if media == "video" {
        where_clauses.push("media_type = 'video'".to_string());
    } else if media == "audio" {
        where_clauses.push("media_type = 'audio'".to_string());
    }
    if !subtype.is_empty() {
        where_clauses.push("subtype = ?".to_string());
        sql_params.push(subtype.to_string().into());
    }
    if !artist.is_empty() {
        if artist == "Без автора" {
            where_clauses.push("artist = ''".to_string());
        } else {
            where_clauses.push("artist = ?".to_string());
            sql_params.push(artist.to_string().into());
        }
    }
    if !album.is_empty() {
        where_clauses.push("album = ?".to_string());
        sql_params.push(album.to_string().into());
    }
    if sort == "favorites" {
        where_clauses.push("favorite = 1".to_string());
    }
    // On mobile client, hide raw WAV duplicates ("Исходники" or WAV tracks that already have a FLAC version)
    // so mobile plays fast FLAC while Desktop LocalBooru keeps showing all WAV sources.
    if subtype != "Исходники" {
        where_clauses.push(
            "NOT (media_type = 'audio' AND (LOWER(rel_path) LIKE '%.wav' OR LOWER(audio_codec) LIKE 'pcm%') AND (category = 'audio_asmr_raw' OR EXISTS (SELECT 1 FROM images i2 WHERE i2.media_type = 'audio' AND (LOWER(i2.rel_path) LIKE '%.flac' OR LOWER(i2.audio_codec) = 'flac') AND LOWER(i2.title) = LOWER(images.title) AND LOWER(i2.artist) = LOWER(images.artist))))".to_string()
        );
    }

    for tok in q.split_whitespace() {
        if let Some(neg) = tok.strip_prefix('-') {
            if !neg.is_empty() {
                if shared.exact_tag_set.contains(neg) {
                    where_clauses.push(
                        "NOT EXISTS (SELECT 1 FROM image_tags it JOIN tags tg ON tg.id = it.tag_id WHERE it.image_id = images.id AND tg.name = ?)".to_string(),
                    );
                    sql_params.push(neg.to_string().into());
                } else {
                    let like = format!("%{}%", neg.to_lowercase());
                    where_clauses.push("(LOWER(ocr_text) NOT LIKE ? AND LOWER(rel_path) NOT LIKE ?)".to_string());
                    sql_params.push(like.clone().into());
                    sql_params.push(like.into());
                }
            }
        } else if shared.exact_tag_set.contains(tok) {
            where_clauses.push(
                "EXISTS (SELECT 1 FROM image_tags it JOIN tags tg ON tg.id = it.tag_id WHERE it.image_id = images.id AND tg.name = ?)".to_string(),
            );
            sql_params.push(tok.to_string().into());
        } else {
            let raw = tok.strip_prefix("text:").unwrap_or(tok).to_lowercase();
            if !raw.is_empty() {
                if let Some(fts_q) = fts_query_for_token(&raw) {
                    where_clauses.push(
                        "images.id IN (SELECT rowid FROM images_fts WHERE images_fts MATCH ?)".to_string(),
                    );
                    sql_params.push(fts_q.into());
                } else {
                    let like = format!("%{}%", raw);
                    where_clauses.push("(LOWER(ocr_text) LIKE ? OR LOWER(rel_path) LIKE ? OR LOWER(tags_str) LIKE ?)".to_string());
                    sql_params.push(like.clone().into());
                    sql_params.push(like.clone().into());
                    sql_params.push(like.into());
                }
            }
        }
    }

    let where_sql = if where_clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_clauses.join(" AND "))
    };

    let order_sql = match sort {
        "random" => "ORDER BY RANDOM()",
        "duration" => "ORDER BY duration_sec DESC, id ASC",
        "newest" => "ORDER BY mtime DESC, id DESC",
        "unviewed" => "ORDER BY view_count ASC, sort_rank ASC, id ASC",
        "favorites" => "ORDER BY sort_rank ASC, creator ASC, id DESC",
        _ if section == 6 || (section == 4 && media == "audio") => {
            "ORDER BY sort_rank ASC, CASE WHEN artist GLOB '[A-Za-z]*' THEN 0 WHEN artist GLOB '[А-Яа-яЁё]*' THEN 1 ELSE 2 END, LOWER(artist) ASC, LOWER(album) ASC, rel_path ASC"
        }
        _ => "ORDER BY sort_rank ASC, creator ASC, id ASC",
    };

    if group_series && section == 5 {
        let count_sql = format!(
            "SELECT COUNT(*) FROM (SELECT 1 FROM images {} GROUP BY CASE WHEN title != '' AND season != '' THEN title || '|' || subtype ELSE CAST(id AS TEXT) END)",
            where_sql
        );
        let total: usize = conn
            .query_row(&count_sql, params_from_iter(sql_params.iter()), |r| r.get::<_, i64>(0))
            .unwrap_or(0)
            .max(0) as usize;

        let query_sql = format!(
            "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, COUNT(*) AS ep_cnt, artist, album, bitrate_kbps, audio_codec, view_count \
             FROM images {} \
             GROUP BY CASE WHEN title != '' AND season != '' THEN title || '|' || subtype ELSE CAST(id AS TEXT) END \
             {} LIMIT ? OFFSET ?",
            where_sql, order_sql
        );
        sql_params.push(limit.into());
        sql_params.push(offset.into());
        let mut items = Vec::new();
        if let Ok(mut stmt) = conn.prepare(&query_sql) {
            if let Ok(rows) = stmt.query_map(params_from_iter(sql_params.iter()), row_to_item) {
                for r in rows.flatten() {
                    items.push(r);
                }
            }
        }
        return json_resp(&SearchResp { total, items });
    }

    let count_sql = format!("SELECT COUNT(*) FROM images {}", where_sql);
    let total: usize = conn
        .query_row(&count_sql, params_from_iter(sql_params.iter()), |r| r.get::<_, i64>(0))
        .unwrap_or(0)
        .max(0) as usize;

    let query_sql = format!(
        "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count \
         FROM images {} {} LIMIT ? OFFSET ?",
        where_sql, order_sql
    );
    sql_params.push(limit.into());
    sql_params.push(offset.into());

    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&query_sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(sql_params.iter()), row_to_item) {
            for r in rows.flatten() {
                items.push(r);
            }
        }
    }
    json_resp(&SearchResp { total, items })
}

fn handle_series(params_map: &HashMap<String, String>) -> Response<Cursor<Vec<u8>>> {
    let title = params_map.get("title").map(|s| s.as_str()).unwrap_or("");
    let subtype = params_map.get("subtype").map(|s| s.as_str()).unwrap_or("");
    if title.is_empty() {
        return json_resp(&Vec::<ItemDto>::new());
    }
    let conn = match open_db_ro() {
        Ok(c) => c,
        Err(_) => return json_resp(&Vec::<ItemDto>::new()),
    };
    let mut items = Vec::new();
    if subtype.is_empty() {
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count \
             FROM images WHERE title = ? ORDER BY season ASC, episode ASC, rel_path ASC",
        ) {
            if let Ok(rows) = stmt.query_map([title], row_to_item) {
                for r in rows.flatten() {
                    items.push(r);
                }
            }
        }
    } else if let Ok(mut stmt) = conn.prepare(
        "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count \
         FROM images WHERE title = ? AND subtype = ? ORDER BY season ASC, episode ASC, rel_path ASC",
    ) {
        if let Ok(rows) = stmt.query_map([title, subtype], row_to_item) {
            for r in rows.flatten() {
                items.push(r);
            }
        }
    }
    json_resp(&items)
}

#[derive(Serialize)]
struct FacetCountDto {
    name: String,
    cnt: i64,
}

#[derive(Serialize)]
struct AlbumFacetDto {
    album: String,
    artist: String,
    cnt: i64,
    thumb_id: i64,
}

#[derive(Serialize)]
struct AudioFacetsResp {
    subtypes: Vec<FacetCountDto>,
    artists: Vec<FacetCountDto>,
    albums: Vec<AlbumFacetDto>,
}

fn handle_audio_facets(params_map: &HashMap<String, String>) -> Response<Cursor<Vec<u8>>> {
    let section: i64 = params_map.get("section").and_then(|s| s.parse().ok()).unwrap_or(6);
    let subtype = params_map.get("subtype").map(|s| s.trim()).unwrap_or("");
    let Ok(conn) = open_db_ro() else {
        return json_resp(&AudioFacetsResp { subtypes: vec![], artists: vec![], albums: vec![] });
    };

    if section == 4 {
        // ASMR Audio grouped by author (excluding raw WAV duplicates)
        let mut authors = Vec::new();
        let sql = "SELECT CASE WHEN artist != '' THEN artist ELSE 'Без автора' END AS grp, \
                          MAX(subtype), COUNT(id), \
                          COALESCE(MAX(CASE WHEN thumb_rel != '' THEN id END), 0) \
                   FROM images \
                   WHERE section_group = 4 AND media_type = 'audio' \
                     AND NOT ((LOWER(rel_path) LIKE '%.wav' OR LOWER(audio_codec) LIKE 'pcm%') \
                              AND (category = 'audio_asmr_raw' OR EXISTS (SELECT 1 FROM images i2 WHERE i2.media_type = 'audio' AND (LOWER(i2.rel_path) LIKE '%.flac' OR LOWER(i2.audio_codec) = 'flac') AND LOWER(i2.title) = LOWER(images.title) AND LOWER(i2.artist) = LOWER(images.artist)))) \
                   GROUP BY grp ORDER BY COUNT(id) DESC LIMIT 250";
        if let Ok(mut stmt) = conn.prepare(sql) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok(AlbumFacetDto {
                    album: r.get(0)?,
                    artist: r.get(1)?,
                    cnt: r.get(2)?,
                    thumb_id: r.get(3)?,
                })
            }) {
                for r in rows.flatten() {
                    authors.push(r);
                }
            }
        }
        return json_resp(&AudioFacetsResp { subtypes: vec![], artists: vec![], albums: authors });
    }

    let mut subtypes = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT subtype, COUNT(id) FROM images WHERE section_group = 6 AND subtype != '' GROUP BY subtype ORDER BY COUNT(id) DESC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok(FacetCountDto { name: r.get(0)?, cnt: r.get(1)? })) {
            for r in rows.flatten() {
                subtypes.push(r);
            }
        }
    }

    let mut artists = Vec::new();
    let (a_sql, a_params): (&str, Vec<rusqlite::types::Value>) = if subtype.is_empty() {
        (
            "SELECT artist, COUNT(id) FROM images WHERE section_group = 6 AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 200",
            vec![],
        )
    } else {
        (
            "SELECT artist, COUNT(id) FROM images WHERE section_group = 6 AND subtype = ? AND artist != '' GROUP BY artist ORDER BY COUNT(id) DESC LIMIT 200",
            vec![subtype.to_string().into()],
        )
    };
    if let Ok(mut stmt) = conn.prepare(a_sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(a_params.iter()), |r| {
            Ok(FacetCountDto { name: r.get(0)?, cnt: r.get(1)? })
        }) {
            for r in rows.flatten() {
                artists.push(r);
            }
        }
    }

    let mut albums = Vec::new();
    let (al_sql, al_params): (&str, Vec<rusqlite::types::Value>) = if subtype.is_empty() {
        (
            "SELECT album, MAX(artist), COUNT(id), COALESCE(MAX(CASE WHEN thumb_rel != '' THEN id END), 0) \
             FROM images WHERE section_group = 6 AND album != '' GROUP BY album ORDER BY COUNT(id) DESC LIMIT 250",
            vec![],
        )
    } else {
        (
            "SELECT album, MAX(artist), COUNT(id), COALESCE(MAX(CASE WHEN thumb_rel != '' THEN id END), 0) \
             FROM images WHERE section_group = 6 AND subtype = ? AND album != '' GROUP BY album ORDER BY COUNT(id) DESC LIMIT 250",
            vec![subtype.to_string().into()],
        )
    };
    if let Ok(mut stmt) = conn.prepare(al_sql) {
        if let Ok(rows) = stmt.query_map(params_from_iter(al_params.iter()), |r| {
            Ok(AlbumFacetDto {
                album: r.get(0)?,
                artist: r.get(1)?,
                cnt: r.get(2)?,
                thumb_id: r.get(3)?,
            })
        }) {
            for r in rows.flatten() {
                albums.push(r);
            }
        }
    }

    json_resp(&AudioFacetsResp { subtypes, artists, albums })
}

fn handle_continue() -> Response<Cursor<Vec<u8>>> {
    let Ok(conn) = open_db_ro() else {
        return json_resp(&Vec::<ItemDto>::new());
    };
    let mut items = Vec::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT i.id, i.rel_path, i.media_type, i.section_group, i.thumb_rel, i.duration_sec, i.category, i.creator, i.rating, i.title, i.subtype, i.season, i.episode, i.ocr_text, i.tags_str, i.favorite, 1, i.artist, i.album, i.bitrate_kbps, i.audio_codec, i.view_count \
         FROM watch_history wh JOIN images i ON i.id = wh.image_id \
         WHERE wh.pos_sec > 3 AND i.section_group = 5 ORDER BY wh.updated_at DESC LIMIT 20",
    ) {
        if let Ok(rows) = stmt.query_map([], row_to_item) {
            for r in rows.flatten() {
                items.push(r);
            }
        }
    }
    json_resp(&items)
}

fn handle_view_inc(id: i64, shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let _g = lock_write(shared);
    if let Ok(conn) = open_db_rw() {
        let _ = conn.execute("UPDATE images SET view_count = view_count + 1 WHERE id = ?", [id]);
    }
    json_resp(&serde_json::json!({"ok": true}))
}

fn lookup_item_path(id: i64) -> Option<(String, String, String)> {
    let conn = open_db_ro().ok()?;
    conn.query_row(
        "SELECT rel_path, media_type, thumb_rel FROM images WHERE id = ?",
        [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .ok()
}

fn probe_media_info(full: &Path) -> (u32, u32, f64) {
    let ffprobe = find_tool("ffprobe.exe");
    let out = Command::new(&ffprobe)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height:format=duration",
            "-of",
            "default=noprint_wrappers=1",
            &full.to_string_lossy(),
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let mut w: u32 = 0;
    let mut h: u32 = 0;
    let mut dur: f64 = 0.0;
    if let Ok(o) = out {
        if o.status.success() {
            if let Ok(s) = std::str::from_utf8(&o.stdout) {
                for line in s.lines() {
                    if let Some(v) = line.strip_prefix("width=") {
                        if let Ok(n) = v.trim().parse::<u32>() { w = n; }
                    } else if let Some(v) = line.strip_prefix("height=") {
                        if let Ok(n) = v.trim().parse::<u32>() { h = n; }
                    } else if let Some(v) = line.strip_prefix("duration=") {
                        if let Ok(d) = v.trim().parse::<f64>() {
                            if d.is_finite() && d > 0.0 { dur = d; }
                        }
                    }
                }
            }
        }
    }
    (w, h, dur)
}

fn handle_meta(id: i64, shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let Some((rel_path, media_type, _)) = lookup_item_path(id) else {
        return Response::empty(404).with_data(Cursor::new(Vec::new()), Some(0));
    };
    let base = base_dir_for(&media_type);
    let Some(full) = safe_join(base, &rel_path) else {
        return Response::empty(404).with_data(Cursor::new(Vec::new()), Some(0));
    };
    let file_size = fs::metadata(&full).map(|m| m.len()).unwrap_or(0);
    let (mut width, mut height) = if media_type == "image" {
        image::image_dimensions(&full).unwrap_or((0, 0))
    } else {
        (0, 0)
    };
    let (pos_sec, mut duration_sec) = open_db_ro()
        .ok()
        .map(|c| {
            let p = c
                .query_row("SELECT pos_sec FROM watch_history WHERE image_id = ?", [id], |r| r.get::<_, f64>(0))
                .unwrap_or(0.0);
            let d = c
                .query_row("SELECT duration_sec FROM images WHERE id = ?", [id], |r| r.get::<_, f64>(0))
                .unwrap_or(0.0);
            (p, d)
        })
        .unwrap_or((0.0, 0.0));

    if media_type == "video" || (media_type == "audio" && duration_sec <= 0.0) {
        let (pw, ph, pdur) = probe_media_info(&full);
        if pw > 0 && ph > 0 {
            width = pw;
            height = ph;
        }
        if duration_sec <= 0.0 && pdur > 0.0 {
            duration_sec = pdur;
            let _g = lock_write(shared);
            if let Ok(conn) = open_db_rw() {
                let _ = conn.execute(
                    "UPDATE images SET duration_sec = ? WHERE id = ?",
                    rusqlite::params![pdur, id],
                );
            }
        }
    }

    json_resp(&FileMetaDto {
        file_size,
        width,
        height,
        pos_sec,
        duration_sec,
    })
}

fn handle_item(id: i64) -> Response<Cursor<Vec<u8>>> {
    let Ok(conn) = open_db_ro() else {
        return Response::empty(500).with_data(Cursor::new(Vec::new()), Some(0));
    };
    let item = conn
        .query_row(
            "SELECT id, rel_path, media_type, section_group, thumb_rel, duration_sec, category, creator, rating, title, subtype, season, episode, ocr_text, tags_str, favorite, 1, artist, album, bitrate_kbps, audio_codec, view_count FROM images WHERE id = ?",
            [id],
            row_to_item,
        )
        .ok();
    match item {
        Some(it) => json_resp(&it),
        None => Response::empty(404).with_data(Cursor::new(Vec::new()), Some(0)),
    }
}

fn handle_favorite_toggle(id: i64, shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let _g = lock_write(shared);
    let Ok(conn) = open_db_rw() else {
        return json_resp(&serde_json::json!({"ok": false}));
    };
    let cur: i64 = conn
        .query_row("SELECT favorite FROM images WHERE id = ?", [id], |r| r.get(0))
        .unwrap_or(0);
    let next = if cur == 0 { 1 } else { 0 };
    let _ = conn.execute("UPDATE images SET favorite = ? WHERE id = ?", rusqlite::params![next, id]);
    json_resp(&serde_json::json!({"ok": true, "favorite": next}))
}

fn handle_history_set(id: i64, params: &HashMap<String, String>, shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let pos: f64 = params.get("pos").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0).max(0.0);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
    let _g = lock_write(shared);
    if let Ok(conn) = open_db_rw() {
        let _ = conn.execute(
            "INSERT INTO watch_history(image_id, pos_sec, updated_at) VALUES(?, ?, ?) \
             ON CONFLICT(image_id) DO UPDATE SET pos_sec = excluded.pos_sec, updated_at = excluded.updated_at",
            rusqlite::params![id, pos, now],
        );
    }
    json_resp(&serde_json::json!({"ok": true, "pos_sec": pos}))
}

fn run_rescan_db(shared: &SharedState) -> (usize, usize) {
    let _g = lock_write(shared);
    let Ok(conn) = open_db_rw() else {
        return (0, 0);
    };

    let mut existing: HashMap<(String, String), i64> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, media_type, rel_path FROM images") {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
            for r in rows.flatten() {
                existing.insert((r.1, r.2.to_lowercase()), r.0);
            }
        }
    }

    let img_exts = ["jpg", "jpeg", "png", "gif", "webp", "bmp"];
    let vid_exts = ["mp4", "webm", "mkv", "avi", "mov", "m4v"];
    let aud_exts = ["mp3", "flac", "opus", "wav", "aac", "m4a", "ogg", "3gpp", "amr", "wma", "mkv"];
    let mut seen_ids: HashSet<i64> = HashSet::new();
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

    let mut added = 0usize;
    if conn.execute_batch("BEGIN IMMEDIATE;").is_err() {
        return (0, 0);
    }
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
            if let Some(&id) = existing.get(&key) {
                seen_ids.insert(id);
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
                if conn
                    .execute(
                        "INSERT INTO images (rel_path, media_type, section_group, category, creator, title, subtype, tags_str, sort_rank, mtime, artist, album, audio_codec) VALUES (?, 'audio', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                        rusqlite::params![rel, sec, cat, creator, title, subtype, tags_str, sort_rank, mtime, artist, album, ext],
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
            // Try to infer creator from immediate parent folder if it's a subfolder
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
            if conn
                .execute(
                    "INSERT INTO images (rel_path, media_type, section_group, category, creator, sort_rank, mtime) VALUES (?, ?, ?, ?, ?, ?, ?)",
                    rusqlite::params![rel, mtype, sec, cat, creator, sort_rank, mtime],
                )
                .is_ok()
            {
                let new_id = conn.last_insert_rowid();
                let _ = conn.execute(
                    "INSERT INTO images_fts(rowid, rel_path, creator, title, tags_str, ocr_text) VALUES (?, ?, ?, '', '', '')",
                    rusqlite::params![new_id, rel, creator],
                );
                added += 1;
            }
        }
    }

    let mut removed = 0usize;
    for ((mtype, rel_low), id) in &existing {
        if seen_ids.contains(id) {
            continue;
        }
        // Не удаляем запись, если файл на месте: скан мог не увидеть папку.
        if base_dir_for(mtype).join(rel_low).exists() {
            continue;
        }
        let _ = conn.execute("DELETE FROM image_tags WHERE image_id = ?", [id]);
        let _ = conn.execute("DELETE FROM images WHERE id = ?", [id]);
        removed += 1;
    }
    if conn.execute_batch("COMMIT;").is_err() {
        let _ = conn.execute_batch("ROLLBACK;");
        return (0, 0);
    }
    (added, removed)
}

fn handle_rescan(shared: &SharedState) -> Response<Cursor<Vec<u8>>> {
    let (added, removed) = run_rescan_db(shared);
    json_resp(&serde_json::json!({"ok": true, "added": added, "removed": removed}))
}

fn serve_thumb(req: Request, id: i64, shared: &SharedState) {
    let Some((rel_path, media_type, thumb_rel)) = lookup_item_path(id) else {
        let _ = req.respond(Response::empty(404));
        return;
    };

    if media_type == "audio" {
        if let Some(p) = safe_join(aud_thumb_dir(), &thumb_rel) {
            if let Ok(bytes) = fs::read(&p) {
                let mut resp = Response::from_data(bytes);
                add_header_str(&mut resp, "Content-Type", "image/jpeg");
                add_header_str(&mut resp, "Cache-Control", "public, max-age=86400");
                let _ = req.respond(resp);
                return;
            }
        }
        let _ = req.respond(Response::empty(404));
        return;
    }

    if media_type == "video" {
        if let Some(p) = safe_join(vid_thumb_dir(), &thumb_rel) {
            if let Ok(bytes) = fs::read(&p) {
                let mut resp = Response::from_data(bytes);
                add_header_str(&mut resp, "Content-Type", "image/jpeg");
                add_header_str(&mut resp, "Cache-Control", "public, max-age=86400");
                let _ = req.respond(resp);
                return;
            }
        }
        // Generate on-the-fly if video thumbnail was missing
        let Some(full) = safe_join(vid_base_dir(), &rel_path) else {
            let _ = req.respond(Response::empty(404));
            return;
        };
        let auto_path = vid_thumb_dir().join(format!("auto_{}.jpg", id));
        if !auto_path.exists() && full.exists() {
            let _ = Command::new(&shared.ffmpeg_exe)
                .args([
                    "-y",
                    "-ss",
                    "00:00:03",
                    "-i",
                    &full.to_string_lossy(),
                    "-frames:v",
                    "1",
                    "-vf",
                    "scale=320:-1",
                    "-q:v",
                    "4",
                    &auto_path.to_string_lossy(),
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
        if let Ok(bytes) = fs::read(&auto_path) {
            let mut resp = Response::from_data(bytes);
            add_header_str(&mut resp, "Content-Type", "image/jpeg");
            add_header_str(&mut resp, "Cache-Control", "public, max-age=86400");
            let _ = req.respond(resp);
            return;
        }
        let _ = req.respond(Response::empty(404));
        return;
    }

    let cache_path = img_thumb_dir().join(format!("{}.jpg", id));
    if let Ok(bytes) = fs::read(&cache_path) {
        let mut resp = Response::from_data(bytes);
        add_header_str(&mut resp, "Content-Type", "image/jpeg");
        add_header_str(&mut resp, "Cache-Control", "public, max-age=86400");
        let _ = req.respond(resp);
        return;
    }

    let Some(full) = safe_join(img_base_dir(), &rel_path) else {
        let _ = req.respond(Response::empty(404));
        return;
    };
    if let Ok(img) = image::open(&full) {
        let resized = img.resize(240, 240, FilterType::Triangle);
        let mut out = Cursor::new(Vec::new());
        if resized.write_to(&mut out, image::ImageFormat::Jpeg).is_ok() {
            let bytes = out.into_inner();
            let _ = fs::write(&cache_path, &bytes);
            let mut resp = Response::from_data(bytes);
            add_header_str(&mut resp, "Content-Type", "image/jpeg");
            add_header_str(&mut resp, "Cache-Control", "public, max-age=86400");
            let _ = req.respond(resp);
            return;
        }
    }

    let _ = req.respond(Response::empty(404));
}

fn parse_range(hdr: &str, total: u64) -> Option<(u64, u64)> {
    if total == 0 {
        return None;
    }
    let spec = hdr.strip_prefix("bytes=")?;
    let (s_str, e_str) = spec.split_once('-')?;
    if s_str.is_empty() {
        let suffix: u64 = e_str.parse().ok()?;
        let start = total.saturating_sub(suffix);
        Some((start, total.saturating_sub(1)))
    } else {
        let start: u64 = s_str.parse().ok()?;
        let end: u64 = if e_str.is_empty() {
            total.saturating_sub(1)
        } else {
            e_str.parse::<u64>().ok()?.min(total.saturating_sub(1))
        };
        if start <= end && start < total {
            Some((start, end))
        } else {
            None
        }
    }
}

fn serve_media(req: Request, id: i64) {
    let Some((rel_path, media_type, _)) = lookup_item_path(id) else {
        let _ = req.respond(Response::empty(404));
        return;
    };
    let base = base_dir_for(&media_type);
    let Some(full) = safe_join(base, &rel_path) else {
        let _ = req.respond(Response::empty(404));
        return;
    };
    let mut file = match File::open(&full) {
        Ok(f) => f,
        Err(_) => {
            let _ = req.respond(Response::empty(404));
            return;
        }
    };
    let total = match file.metadata() {
        Ok(m) => m.len(),
        Err(_) => {
            let _ = req.respond(Response::empty(500));
            return;
        }
    };
    let mime = mime_for_path(&full);

    let range_hdr = req
        .headers()
        .iter()
        .find(|h| h.field.equiv("Range"))
        .map(|h| h.value.as_str().to_string());

    if let Some(rh) = range_hdr {
        if let Some((start, end)) = parse_range(&rh, total) {
            let len = end - start + 1;
            if file.seek(SeekFrom::Start(start)).is_ok() {
                let reader = file.take(len);
                let content_range = format!("bytes {}-{}/{}", start, end, total);
                let resp = Response::new(
                    StatusCode(206),
                    headers(&[
                        ("Content-Type", mime),
                        ("Accept-Ranges", "bytes"),
                        ("Content-Range", &content_range),
                        ("Access-Control-Allow-Origin", "*"),
                    ]),
                    reader,
                    Some(len as usize),
                    None,
                );
                let _ = req.respond(resp);
                return;
            }
        }
    }

    let resp = Response::new(
        StatusCode(200),
        headers(&[
            ("Content-Type", mime),
            ("Accept-Ranges", "bytes"),
            ("Access-Control-Allow-Origin", "*"),
        ]),
        file,
        Some(total as usize),
        None,
    );
    let _ = req.respond(resp);
}

fn serve_transcode(req: Request, id: i64, params: &HashMap<String, String>, shared: &SharedState) {
    let Some((rel_path, media_type, _)) = lookup_item_path(id) else {
        let _ = req.respond(Response::empty(404));
        return;
    };
    // audioonly=1 — только звук из видео (фоновое воспроизведение в клиенте:
    // на выключенном экране видео не декодируем и не грузим).
    let audio_only_req = params.get("audioonly").map(|s| s == "1").unwrap_or(false);
    if media_type == "audio" || audio_only_req {
        let Some(full) = safe_join(base_dir_for(&media_type), &rel_path) else {
            let _ = req.respond(Response::empty(404));
            return;
        };
        if !full.exists() {
            let _ = req.respond(Response::empty(404));
            return;
        }
        let ss: f64 = params.get("ss").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0).max(0.0);
        let bitrate = match params.get("b").map(|s| s.as_str()).unwrap_or("192") {
            "96" => "96k",
            "128" => "128k",
            "256" => "256k",
            _ => "192k",
        };
        let mut args: Vec<String> = Vec::new();
        if ss >= 0.5 {
            args.push("-ss".into());
            args.push(format!("{:.2}", ss));
        }
        args.extend([
            "-i".into(),
            full.to_string_lossy().to_string(),
            "-vn".into(),
            "-c:a".into(),
            "libmp3lame".into(),
            "-b:a".into(),
            bitrate.into(),
            "-f".into(),
            "mp3".into(),
            "-loglevel".into(),
            "quiet".into(),
            "pipe:1".into(),
        ]);
        let mut child = match Command::new(&shared.ffmpeg_exe)
            .args(&args)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => {
                let _ = req.respond(Response::empty(500));
                return;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = req.respond(Response::empty(500));
            return;
        };
        let resp = Response::new(
            StatusCode(200),
            headers(&[
                ("Content-Type", "audio/mpeg"),
                ("Access-Control-Allow-Origin", "*"),
            ]),
            stdout,
            None,
            None,
        );
        let _ = req.respond(resp);
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    if media_type != "video" {
        serve_media(req, id);
        return;
    }
    let Some(full) = safe_join(vid_base_dir(), &rel_path) else {
        let _ = req.respond(Response::empty(404));
        return;
    };
    if !full.exists() {
        let _ = req.respond(Response::empty(404));
        return;
    }
    let ss: f64 = params.get("ss").and_then(|s| s.parse::<f64>().ok()).unwrap_or(0.0).max(0.0);
    let q = params.get("q").map(|s| s.as_str()).unwrap_or("720");
    let (scale_h, maxrate, bufsize, cq) = match q {
        "480" => (480, "1200k", "2400k", "28"),
        "1080" => (1080, "5000k", "10000k", "23"),
        _ => (720, "2500k", "5000k", "25"),
    };

    let mut args: Vec<String> = Vec::new();
    if ss >= 0.5 {
        args.push("-ss".into());
        args.push(format!("{:.2}", ss));
    }
    let vf = format!("scale=trunc(oh*a/2)*2:min({}\\,ih),setsar=1", scale_h);
    args.extend([
        "-i".into(),
        full.to_string_lossy().to_string(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
        "-vf".into(),
        vf,
        "-c:v".into(),
        "h264_nvenc".into(),
        "-preset".into(),
        "p1".into(),
        "-rc".into(),
        "vbr".into(),
        "-cq".into(),
        cq.into(),
        "-maxrate".into(),
        maxrate.into(),
        "-bufsize".into(),
        bufsize.into(),
        "-g".into(),
        "48".into(),
        "-pix_fmt".into(),
        "yuv420p".into(),
        "-c:a".into(),
        "aac".into(),
        "-ac".into(),
        "2".into(),
        "-b:a".into(),
        "128k".into(),
        "-movflags".into(),
        "frag_keyframe+empty_moov+default_base_moof".into(),
        "-f".into(),
        "mp4".into(),
        "-loglevel".into(),
        "quiet".into(),
        "pipe:1".into(),
    ]);

    let mut child = match Command::new(&shared.ffmpeg_exe)
        .args(&args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => {
            let _ = req.respond(Response::empty(500));
            return;
        }
    };

    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = req.respond(Response::empty(500));
        return;
    };

    let resp = Response::new(
        StatusCode(200),
        headers(&[
            ("Content-Type", "video/mp4"),
            ("Access-Control-Allow-Origin", "*"),
        ]),
        stdout,
        None,
        None,
    );
    let _ = req.respond(resp);
    let _ = child.kill();
    let _ = child.wait();
}

fn handle_request(req: Request, shared: &SharedState) {
    if *req.method() == Method::Options {
        let mut resp = Response::empty(204);
        add_header_str(&mut resp, "Access-Control-Allow-Origin", "*");
        add_header_str(&mut resp, "Access-Control-Allow-Methods", "GET, POST, OPTIONS");
        let _ = req.respond(resp);
        return;
    }

    let url = req.url().to_string();
    let (path, params) = parse_query(&url);

    if path == "/" || path == "/index.html" {
        let mut resp = Response::from_string(INDEX_HTML);
        add_header_str(&mut resp, "Content-Type", "text/html; charset=utf-8");
        let _ = req.respond(resp);
    } else if path == "/manifest.json" {
        let manifest = r##"{
  "name": "LocalBooru",
  "short_name": "LocalBooru",
  "description": "Личная медиатека: изображения, видео, кино, ASMR и аудио",
  "start_url": "/",
  "display": "standalone",
  "orientation": "any",
  "background_color": "#131315",
  "theme_color": "#181825",
  "icons": [
    { "src": "/icon.svg", "sizes": "any", "type": "image/svg+xml", "purpose": "any maskable" }
  ]
}"##;
        let mut resp = Response::from_string(manifest);
        add_header_str(&mut resp, "Content-Type", "application/manifest+json; charset=utf-8");
        let _ = req.respond(resp);
    } else if path == "/sw.js" {
        let sw = r#"self.addEventListener('install', e => self.skipWaiting());
self.addEventListener('activate', e => e.waitUntil(self.clients.claim()));
self.addEventListener('fetch', e => {
  if (e.request.method !== 'GET') return;
  e.respondWith(fetch(e.request));
});"#;
        let mut resp = Response::from_string(sw);
        add_header_str(&mut resp, "Content-Type", "application/javascript; charset=utf-8");
        let _ = req.respond(resp);
    } else if path == "/icon.svg" {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512">
  <rect width="512" height="512" rx="108" fill="#181825"/>
  <rect x="34" y="34" width="444" height="444" rx="84" fill="none" stroke="#89b4fa" stroke-width="14"/>
  <text x="256" y="310" font-family="Segoe UI, Arial, sans-serif" font-size="220" font-weight="700" text-anchor="middle" fill="#89b4fa">LB</text>
</svg>"##;
        let mut resp = Response::from_string(svg);
        add_header_str(&mut resp, "Content-Type", "image/svg+xml; charset=utf-8");
        let _ = req.respond(resp);
    } else if path == "/api/health" {
        let _ = req.respond(json_resp(&serde_json::json!({"ok": true})));
    } else if path == "/api/tags" {
        let _ = req.respond(json_resp(&shared.tags));
    } else if path == "/api/search" {
        let _ = req.respond(handle_search(&params, shared));
    } else if path == "/api/series" {
        let _ = req.respond(handle_series(&params));
    } else if path == "/api/audio_facets" {
        let _ = req.respond(handle_audio_facets(&params));
    } else if path == "/api/continue" {
        let _ = req.respond(handle_continue());
    } else if path == "/api/rescan" {
        let _ = req.respond(handle_rescan(shared));
    } else if let Some(id_str) = path.strip_prefix("/api/view/") {
        if let Ok(id) = id_str.parse::<i64>() {
            let _ = req.respond(handle_view_inc(id, shared));
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/api/item/") {
        if let Ok(id) = id_str.parse::<i64>() {
            let _ = req.respond(handle_item(id));
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/api/meta/") {
        if let Ok(id) = id_str.parse::<i64>() {
            let _ = req.respond(handle_meta(id, shared));
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/api/favorite/") {
        if let Ok(id) = id_str.parse::<i64>() {
            let _ = req.respond(handle_favorite_toggle(id, shared));
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/api/history/") {
        if let Ok(id) = id_str.parse::<i64>() {
            let _ = req.respond(handle_history_set(id, &params, shared));
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/thumb/") {
        if let Ok(id) = id_str.parse::<i64>() {
            serve_thumb(req, id, shared);
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/media/") {
        if let Ok(id) = id_str.parse::<i64>() {
            serve_media(req, id);
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else if let Some(id_str) = path.strip_prefix("/transcode/") {
        if let Ok(id) = id_str.parse::<i64>() {
            serve_transcode(req, id, &params, shared);
        } else {
            let _ = req.respond(Response::empty(400));
        }
    } else {
        let _ = req.respond(Response::empty(404));
    }
}

/// Адрес бинда по умолчанию: только Tailscale-IP этого ПК.
/// Сервер без аутентификации нельзя светить в LAN (0.0.0.0) — медиатеку
/// тогда видит любой в домашней сети. Доступ остаётся у устройств tailnet
/// и у браузера на этом же ПК по адресу http://100.x.x.x:8787.
fn detect_local_bind() -> String {
    for exe in ["tailscale", r"C:\Program Files\Tailscale\tailscale.exe"] {
        if let Ok(out) = Command::new(exe).args(["ip", "-4"]).output() {
            if out.status.success() {
                if let Ok(s) = String::from_utf8(out.stdout) {
                    for line in s.lines() {
                        let ip = line.trim();
                        // Берём IP только если он реально поднят на интерфейсе:
                        // tailscale ip может вернуть адрес раньше готовности туннеля.
                        if ip.parse::<std::net::Ipv4Addr>().is_ok()
                            && std::net::UdpSocket::bind((ip, 0)).is_ok()
                        {
                            return format!("{}:8787", ip);
                        }
                    }
                }
            }
        }
    }
    eprintln!(
        "LocalBooruServer: Tailscale IP не найден — слушаю только 127.0.0.1:8787 \
         (поднимите Tailscale и перезапустите сервер, иначе телефон не подключится)."
    );
    "127.0.0.1:8787".to_string()
}

fn main() {
    let _ = fs::create_dir_all(img_thumb_dir());
    let _ = fs::create_dir_all(vid_thumb_dir());
    let _ = fs::create_dir_all(aud_thumb_dir());

    let bind_addr = std::env::args()
        .skip_while(|a| a != "--bind")
        .nth(1)
        .or_else(|| {
            std::env::var("LOCALBOORU_BIND")
                .ok()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        })
        .unwrap_or_else(detect_local_bind);

    let mut tags = Vec::new();
    let mut exact_tag_set = HashSet::new();
    match open_db_ro() {
        Ok(conn) => {
            if let Ok(mut stmt) = conn.prepare("SELECT name, kind, cnt FROM tags ORDER BY cnt DESC") {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok(TagDto {
                        name: row.get(0)?,
                        kind: row.get(1)?,
                        cnt: row.get(2)?,
                    })
                }) {
                    for r in rows.flatten() {
                        exact_tag_set.insert(r.name.clone());
                        tags.push(r);
                    }
                }
            }
        }
        Err(e) => eprintln!("Не удалось открыть базу {}: {}", db_path().display(), e),
    }

    let shared = Arc::new(SharedState {
        tags,
        exact_tag_set,
        ffmpeg_exe: find_tool("ffmpeg.exe"),
        write_lock: Mutex::new(()),
    });

    // Background auto-rescan every 5 minutes so newly added files appear automatically
    {
        let st_bg = shared.clone();
        thread::spawn(move || {
            loop {
                thread::sleep(std::time::Duration::from_secs(300));
                let _ = run_rescan_db(&st_bg);
            }
        });
    }

    let server = match Server::http(&bind_addr) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            eprintln!("Не удалось запустить HTTP-сервер на {}: {}", bind_addr, e);
            std::process::exit(1);
        }
    };

    let mut handles = Vec::new();
    for _ in 0..16 {
        let srv = server.clone();
        let st = shared.clone();
        handles.push(thread::spawn(move || {
            for req in srv.incoming_requests() {
                // Один плохой запрос не должен убивать воркер-поток.
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle_request(req, &st)));
            }
        }));
    }
    for h in handles {
        let _ = h.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_decode_handles_escapes_plus_and_broken_input() {
        assert_eq!(url_decode("hello+world"), "hello world");
        assert_eq!(url_decode("%D0%BF%D1%80%D0%B8%D0%B2%D0%B5%D1%82"), "привет");
        assert_eq!(url_decode("100%25"), "100%");
        assert_eq!(url_decode("%zz%2"), "%zz%2");
        assert_eq!(url_decode(""), "");
    }

    #[test]
    fn parse_query_splits_path_and_params() {
        let (path, map) = parse_query("/api/search?q=hello+world&offset=10&empty=");
        assert_eq!(path, "/api/search");
        assert_eq!(map.get("q").map(String::as_str), Some("hello world"));
        assert_eq!(map.get("offset").map(String::as_str), Some("10"));
        assert_eq!(map.get("empty").map(String::as_str), Some(""));

        let (path, map) = parse_query("/no/query");
        assert_eq!(path, "/no/query");
        assert!(map.is_empty());
    }

    #[test]
    fn fts_query_rejects_short_and_sanitizes_special_chars() {
        assert_eq!(fts_query_for_token("a"), None);
        assert_eq!(fts_query_for_token("!"), None);
        assert_eq!(fts_query_for_token("ab"), Some("\"ab\"*".to_string()));
        assert_eq!(fts_query_for_token("he\"llo"), Some("\"hello\"*".to_string()));
        assert_eq!(fts_query_for_token("тест"), Some("\"тест\"*".to_string()));
    }

    #[test]
    fn parse_range_handles_closed_open_suffix_and_invalid() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 99)));
        assert_eq!(parse_range("bytes=500-", 1000), Some((500, 999)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 999)));
        assert_eq!(parse_range("bytes=200-100", 1000), None);
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("items=0-10", 1000), None);
        assert_eq!(parse_range("bytes=abc", 1000), None);
        assert_eq!(parse_range("bytes=0-", 0), None);
    }

    #[test]
    fn safe_join_blocks_path_traversal() {
        let base = std::env::temp_dir().join(format!(
            "localbooru_safe_join_{}_{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = fs::create_dir_all(base.join("sub"));
        fs::write(base.join("sub").join("ok.txt"), b"x").unwrap();
        let base_str = base.to_string_lossy().to_string();

        assert!(safe_join(&base_str, "sub\\ok.txt").is_some());
        assert!(safe_join(&base_str, "..\\outside.txt").is_none());
        assert!(safe_join(&base_str, "sub\\..\\..\\outside.txt").is_none());
        assert!(safe_join(&base_str, r"C:\Windows\win.ini").is_none());
        assert!(safe_join(&base_str, "sub\\missing.txt").is_none());
        assert!(safe_join(&base_str, "").is_none());

        let _ = fs::remove_dir_all(&base);
    }
}
