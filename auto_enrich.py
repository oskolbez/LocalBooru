#!/usr/bin/env python3
"""Тихая фоновая доиндексация LocalBooru (booru.db).

Заполняет только ПУСТЫЕ поля уже существующих записей (файлы не трогает вообще):
  * tags_str + rating — картинки 18+ (section_group=1) и Артов (category='art')
    без тегов: WD-ViT v3 (wd_vit_v3.onnx / wd_vit_v3_tags.csv рядом со скриптом),
    как раньше: префикс cat:/rating:/creator: + теги с вероятностью >= 0.35,
    строки в image_tags/tags обновляются в той же транзакции;
  * ocr_text — картинки мемов (section_group=2) без OCR-текста: WinRT OCR
    (язык ru-RU -> en-US -> языки профиля Windows);
  * duration_sec/bitrate_kbps/audio_codec — аудио и видео без длительности:
    ffprobe (JSON).

Прогресс для интерфейса — JSON-строки в stdout (flush после каждой):
  {"kind":"progress","stage":"tags|ocr|meta","done":12,"total":45}
  {"kind":"item_error","stage":...,"id":...,"message":...}  (пропущен один файл)
  {"kind":"stage_error","stage":...,"message":...}          (этап не стартовал)
  {"kind":"done","ok":true,"tags_updated":N,"ocr_updated":N,"meta_updated":N}
Обычные предупреждения/трейсбеки идут в stderr и stdout не пачкают.

Для OCR/метаданных, где честный результат — пусто/0 (картинка без текста,
битый файл), пишется строка в служебную таблицу enrich_attempts, иначе каждый
«Обновить» заново гонял бы одни и те же пустые файлы. Успешные записи туда не
пишутся: их и так отсекает проверка пустого поля.

Запуск из приложения — с CREATE_NO_WINDOW, поэтому окно консоли не появляется.
"""
import argparse
import asyncio
import csv
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import time
import traceback
from contextlib import contextmanager
from pathlib import Path

BASE_DIR = Path(__file__).resolve().parent


def _env_dir(names, fallback):
    for name in names:
        value = (os.environ.get(name) or "").strip()
        if value:
            return Path(value)
    return fallback


IMG_BASE_DIR = _env_dir(
    ("LOCALBOORU_IMAGES_DIR", "LOCALBOORU_IMG_DIR"), Path.home() / "Pictures"
)
VID_BASE_DIR = _env_dir(
    ("LOCALBOORU_VIDEOS_DIR", "LOCALBOORU_VIDEO_DIR", "LOCALBOORU_VID_DIR"),
    Path.home() / "Videos",
)
AUD_BASE_DIR = _env_dir(
    ("LOCALBOORU_AUDIO_DIR", "LOCALBOORU_AUD_DIR"), Path.home() / "Music"
)
MODEL_PATH = Path(
    (os.environ.get("LOCALBOORU_WD_MODEL") or "").strip() or BASE_DIR / "wd_vit_v3.onnx"
)
TAGS_CSV_PATH = Path(
    (os.environ.get("LOCALBOORU_WD_TAGS_CSV") or "").strip()
    or BASE_DIR / "wd_vit_v3_tags.csv"
)
GENERAL_THRESHOLD = 0.35  # порог WD14 для general-тегов (как в исходном пайплайне)
FFPROBE_TIMEOUT_SEC = 60


def emit(obj):
    try:
        print(json.dumps(obj, ensure_ascii=False), flush=True)
    except BrokenPipeError:
        pass


def progress(stage, done, total):
    emit({"kind": "progress", "stage": stage, "done": done, "total": total})


def item_error(stage, image_id, exc):
    emit({"kind": "item_error", "stage": stage, "id": image_id, "message": str(exc)[:300]})


def connect(db_path):
    # isolation_level=None: транзакциями управляем вручную (BEGIN IMMEDIATE),
    # иначе sqlite3 сам начнёт транзакцию и BEGIN упадёт.
    conn = sqlite3.connect(str(db_path), timeout=30.0, isolation_level=None)
    conn.row_factory = sqlite3.Row
    conn.execute("PRAGMA busy_timeout = 5000")
    try:
        conn.execute("PRAGMA journal_mode = WAL")
    except sqlite3.Error:
        pass
    conn.execute("PRAGMA synchronous = NORMAL")
    return conn


@contextmanager
def write_txn(conn):
    conn.execute("BEGIN IMMEDIATE")
    try:
        yield
    except BaseException:
        try:
            conn.execute("ROLLBACK")
        except sqlite3.Error:
            pass
        raise
    conn.execute("COMMIT")


def attempts_table_exists(conn):
    try:
        row = conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='enrich_attempts'"
        ).fetchone()
    except sqlite3.Error:
        return False
    return row is not None


def attempts_clause(conn, stage):
    if attempts_table_exists(conn):
        return (
            "AND NOT EXISTS (SELECT 1 FROM enrich_attempts a "
            f"WHERE a.image_id = images.id AND a.stage = '{stage}')"
        )
    return ""


def record_attempt(conn, image_id, stage):
    """Отметить «уже смотрели, результат пустой», чтобы не повторять каждый раз."""
    conn.execute(
        "CREATE TABLE IF NOT EXISTS enrich_attempts ("
        "image_id INTEGER NOT NULL, stage TEXT NOT NULL, attempted_at INTEGER NOT NULL, "
        "PRIMARY KEY (image_id, stage)) WITHOUT ROWID"
    )
    conn.execute(
        "INSERT OR REPLACE INTO enrich_attempts(image_id, stage, attempted_at) VALUES (?, ?, ?)",
        (image_id, stage, int(time.time())),
    )


def fts_replace(conn, image_id, rel_path, creator, title, old_tags, old_ocr, new_tags, new_ocr):
    """Синхронизация внешнего FTS5 (content='images'): delete старой строки + insert новой."""
    conn.execute(
        "INSERT INTO images_fts(images_fts, rowid, rel_path, creator, title, tags_str, ocr_text) "
        "VALUES ('delete', ?, ?, ?, ?, ?, ?)",
        (image_id, rel_path, creator, title, old_tags, old_ocr),
    )
    conn.execute(
        "INSERT INTO images_fts(rowid, rel_path, creator, title, tags_str, ocr_text) "
        "VALUES (?, ?, ?, ?, ?, ?)",
        (image_id, rel_path, creator, title, new_tags, new_ocr),
    )


def limit_clause(limit):
    return f"LIMIT {int(limit)}" if limit and int(limit) > 0 else ""


# --------------------------------------------------------------------------- #
# Теги WD-ViT v3
# --------------------------------------------------------------------------- #
def load_wd_labels():
    with open(TAGS_CSV_PATH, newline="", encoding="utf-8") as f:
        rows = list(csv.DictReader(f))
    names = [r["name"] for r in rows]
    cats = [r["category"] for r in rows]
    general_idx = [i for i, c in enumerate(cats) if c == "0"]
    rating_idx = [i for i, c in enumerate(cats) if c == "9"]
    rating_names = [names[i] for i in rating_idx]
    return names, general_idx, rating_idx, rating_names


def load_wd_session(ort):
    if not MODEL_PATH.is_file():
        raise RuntimeError(f"модель не найдена: {MODEL_PATH}")
    last_exc = None
    for providers in (["DmlExecutionProvider", "CPUExecutionProvider"], ["CPUExecutionProvider"]):
        try:
            return ort.InferenceSession(str(MODEL_PATH), providers=providers)
        except Exception as exc:  # DirectML недоступен — пробуем чистый CPU
            last_exc = exc
    raise RuntimeError(f"не удалось загрузить {MODEL_PATH.name}: {last_exc}")


def predict_wd(session, np, image_mod, path):
    """Модель ждёт NHWC float 0..255 (нормировка внутри), вход 448x448.
    Препроцессинг (проверено по уже размеченным картинкам): паддинг белым
    до квадрата с сохранением пропорций, затем resize 448."""
    from PIL import ImageOps

    with image_mod.open(path) as im:
        im = ImageOps.exif_transpose(im).convert("RGB")
        if max(im.size) > 1024:  # большой оригинал не гоняем целиком в паддинг
            im.thumbnail((1024, 1024), image_mod.BICUBIC)
        w, h = im.size
        m = max(w, h)
        square = image_mod.new("RGB", (m, m), (255, 255, 255))
        square.paste(im, ((m - w) // 2, (m - h) // 2))
        square = square.resize((448, 448), image_mod.BICUBIC)
        arr = np.asarray(square, dtype=np.float32)[None, :, :, :]
    input_name = session.get_inputs()[0].name
    return session.run(None, {input_name: np.ascontiguousarray(arr)})[0][0]


def apply_tags_update(conn, image_id, tokens, tags_str, rating):
    """Вернёт True, если запись обновлена (поле было пустым), False — пропуск."""
    with write_txn(conn):
        cur = conn.execute(
            "SELECT rel_path, creator, title, tags_str, ocr_text FROM images WHERE id = ?",
            (image_id,),
        ).fetchone()
        if cur is None or (cur["tags_str"] or "").strip():
            return False
        conn.execute(
            "UPDATE images SET tags_str = ?, rating = ? WHERE id = ?",
            (tags_str, rating, image_id),
        )
        conn.execute("DELETE FROM image_tags WHERE image_id = ?", (image_id,))
        for token, kind in tokens:
            conn.execute(
                "INSERT INTO tags(name, kind, cnt) VALUES (?, ?, 1) "
                "ON CONFLICT(name) DO UPDATE SET cnt = cnt + 1",
                (token, kind),
            )
            tag_id = conn.execute("SELECT id FROM tags WHERE name = ?", (token,)).fetchone()[0]
            conn.execute(
                "INSERT OR IGNORE INTO image_tags(image_id, tag_id) VALUES (?, ?)",
                (image_id, tag_id),
            )
        fts_replace(
            conn, image_id, cur["rel_path"], cur["creator"], cur["title"],
            cur["tags_str"] or "", cur["ocr_text"] or "", tags_str, cur["ocr_text"] or "",
        )
        return True


def stage_tags(conn, dry_run, limit):
    sql = (
        "SELECT id, rel_path, section_group, category, creator FROM images "
        "WHERE media_type = 'image' AND (tags_str IS NULL OR TRIM(tags_str) = '') "
        "AND (section_group = 1 OR category = 'art') "
        f"ORDER BY id {limit_clause(limit)}"
    )
    rows = conn.execute(sql).fetchall()
    total = len(rows)
    progress("tags", 0, total)
    if total == 0:
        return 0

    import numpy as np
    import onnxruntime as ort
    from PIL import Image

    names, general_idx, rating_idx, rating_names = load_wd_labels()
    session = load_wd_session(ort)

    updated = 0
    for done, row in enumerate(rows, start=1):
        try:
            path = IMG_BASE_DIR / row["rel_path"]
            if not path.is_file():
                raise FileNotFoundError(f"нет файла: {path}")
            out = predict_wd(session, np, Image, path)
            rating = rating_names[int(np.argmax([float(out[i]) for i in rating_idx]))]
            general = [(names[i], float(out[i])) for i in general_idx if float(out[i]) >= GENERAL_THRESHOLD]
            general.sort(key=lambda x: -x[1])

            category = (row["category"] or "").strip() or ("drawn" if row["section_group"] == 1 else "art")
            tokens = [(f"cat:{category}", "cat"), (f"rating:{rating}", "rating")]
            creator = (row["creator"] or "").strip()
            if creator:
                tokens.append((f"creator:{creator.replace(' ', '_')}", "creator"))
            tokens.extend((name, "tag") for name, _prob in general)
            tags_str = " ".join(tok for tok, _kind in tokens)

            if dry_run or apply_tags_update(conn, row["id"], tokens, tags_str, rating):
                updated += 1
        except Exception as exc:
            item_error("tags", row["id"], exc)
        progress("tags", done, total)
    return updated


# --------------------------------------------------------------------------- #
# OCR (WinRT)
# --------------------------------------------------------------------------- #
async def _ocr_all(items):
    """items: [(id, Path)] -> {id: (text|None, error|None)}"""
    from winrt.windows.globalization import Language
    from winrt.windows.graphics.imaging import BitmapDecoder
    from winrt.windows.media.ocr import OcrEngine
    from winrt.windows.storage.streams import DataWriter, InMemoryRandomAccessStream

    engine = None
    for tag in ("ru-RU", "ru", "en-US"):
        try:
            engine = OcrEngine.try_create_from_language(Language(tag))
        except Exception:
            engine = None
        if engine is not None:
            break
    if engine is None:
        engine = OcrEngine.try_create_from_user_profile_languages()
    if engine is None:
        raise RuntimeError("WinRT OCR engine недоступен (нет языка распознавания)")

    results = {}
    for image_id, path in items:
        try:
            stream = InMemoryRandomAccessStream()
            writer = DataWriter(stream)
            writer.write_bytes(path.read_bytes())
            await writer.store_async()
            writer.detach_stream()
            stream.seek(0)
            decoder = await BitmapDecoder.create_async(stream)
            bitmap = await decoder.get_software_bitmap_async()
            res = await engine.recognize_async(bitmap)
            results[image_id] = (" ".join(res.text.split()), None)
        except Exception as exc:
            results[image_id] = (None, exc)
    return results


def apply_ocr_update(conn, image_id, text):
    with write_txn(conn):
        cur = conn.execute(
            "SELECT rel_path, creator, title, tags_str, ocr_text FROM images WHERE id = ?",
            (image_id,),
        ).fetchone()
        if cur is None or (cur["ocr_text"] or "").strip():
            return False
        conn.execute("UPDATE images SET ocr_text = ? WHERE id = ?", (text, image_id))
        fts_replace(
            conn, image_id, cur["rel_path"], cur["creator"], cur["title"],
            cur["tags_str"] or "", cur["ocr_text"] or "", cur["tags_str"] or "", text,
        )
        return True


def stage_ocr(conn, dry_run, limit):
    sql = (
        "SELECT id, rel_path FROM images "
        "WHERE media_type = 'image' AND section_group = 2 "
        "AND (ocr_text IS NULL OR TRIM(ocr_text) = '') "
        f"{attempts_clause(conn, 'ocr')} ORDER BY id {limit_clause(limit)}"
    )
    rows = conn.execute(sql).fetchall()
    total = len(rows)
    progress("ocr", 0, total)
    if total == 0:
        return 0

    items = []
    for row in rows:
        path = IMG_BASE_DIR / row["rel_path"]
        items.append((row["id"], path))
    results = asyncio.run(_ocr_all(items))

    updated = 0
    for done, row in enumerate(rows, start=1):
        image_id = row["id"]
        text, err = results.get(image_id, (None, RuntimeError("нет результата OCR")))
        try:
            if err is not None:
                raise err
            if text:
                if dry_run or apply_ocr_update(conn, image_id, text):
                    updated += 1
            elif not dry_run:
                # Текста нет — запоминаем попытку, чтобы не гонять каждый «Обновить».
                with write_txn(conn):
                    record_attempt(conn, image_id, "ocr")
        except Exception as exc:
            item_error("ocr", image_id, exc)
        progress("ocr", done, total)
    return updated


# --------------------------------------------------------------------------- #
# Метаданные ffprobe
# --------------------------------------------------------------------------- #
def find_ffprobe():
    for env_name in ("LOCALBOORU_FFPROBE", "FFPROBE"):
        value = (os.environ.get(env_name) or "").strip()
        if value:
            return value
    ffmpeg_dir = (os.environ.get("LOCALBOORU_FFMPEG_DIR") or "").strip()
    if ffmpeg_dir:
        for cand in (
            Path(ffmpeg_dir) / "ffprobe.exe",
            Path(ffmpeg_dir) / "bin" / "ffprobe.exe",
        ):
            if cand.is_file():
                return str(cand)
    found = shutil.which("ffprobe")
    if found:
        return found
    local = os.environ.get("LOCALAPPDATA")
    if local:
        for cand in sorted(Path(local, "ffmpeg").glob("*/bin/ffprobe.exe")):
            if cand.is_file():
                return str(cand)
    return "ffprobe"


def probe_media(ffprobe, path):
    creationflags = 0x08000000 if os.name == "nt" else 0  # CREATE_NO_WINDOW
    proc = subprocess.run(
        [
            ffprobe, "-v", "error",
            "-show_entries", "format=duration,bit_rate",
            "-show_entries", "stream=codec_type,codec_name,bit_rate,duration",
            "-of", "json", str(path),
        ],
        capture_output=True, text=True, timeout=FFPROBE_TIMEOUT_SEC,
        creationflags=creationflags,
    )
    if proc.returncode != 0:
        raise RuntimeError((proc.stderr or "ffprobe failed").strip()[:300])
    return json.loads(proc.stdout)


def _to_float(value):
    try:
        return float(value)
    except (TypeError, ValueError):
        return 0.0


def _to_int(value):
    try:
        return int(round(float(value)))
    except (TypeError, ValueError):
        return 0


def stage_meta(conn, dry_run, limit):
    sql = (
        "SELECT id, rel_path, media_type, bitrate_kbps, audio_codec FROM images "
        "WHERE media_type IN ('audio', 'video') "
        "AND (duration_sec IS NULL OR duration_sec = 0) "
        f"{attempts_clause(conn, 'meta')} ORDER BY id {limit_clause(limit)}"
    )
    rows = conn.execute(sql).fetchall()
    total = len(rows)
    progress("meta", 0, total)
    if total == 0:
        return 0

    ffprobe = find_ffprobe()
    updated = 0
    for done, row in enumerate(rows, start=1):
        image_id = row["id"]
        try:
            base = AUD_BASE_DIR if row["media_type"] == "audio" else VID_BASE_DIR
            path = base / row["rel_path"]
            if not path.is_file():
                raise FileNotFoundError(f"нет файла: {path}")
            data = probe_media(ffprobe, path)
            fmt = data.get("format") or {}
            streams = data.get("streams") or []
            audio_stream = next((s for s in streams if s.get("codec_type") == "audio"), None)
            video_stream = next((s for s in streams if s.get("codec_type") == "video"), None)
            # audio_codec/bitrate — как их показывает интерфейс: аудиопоток;
            # если его нет (немое видео), берём видеопоток.
            main_stream = audio_stream or video_stream or (streams[0] if streams else None)

            duration = _to_float(fmt.get("duration"))
            if duration <= 0 and main_stream is not None:
                duration = _to_float(main_stream.get("duration"))
            codec = ""
            bitrate_kbps = 0
            if main_stream is not None:
                codec = (main_stream.get("codec_name") or "").strip()
                bitrate_kbps = _to_int(main_stream.get("bit_rate")) // 1000
            if bitrate_kbps <= 0:
                bitrate_kbps = _to_int(fmt.get("bit_rate")) // 1000

            if duration > 0:
                if dry_run:
                    updated += 1
                else:
                    with write_txn(conn):
                        cur = conn.execute(
                            "SELECT duration_sec FROM images WHERE id = ?", (image_id,)
                        ).fetchone()
                        if cur is not None and not cur["duration_sec"]:
                            conn.execute(
                                "UPDATE images SET duration_sec = ?, "
                                "bitrate_kbps = CASE WHEN ? > 0 THEN ? ELSE bitrate_kbps END, "
                                "audio_codec = CASE WHEN ? <> '' THEN ? ELSE audio_codec END "
                                "WHERE id = ?",
                                (duration, bitrate_kbps, bitrate_kbps, codec, codec, image_id),
                            )
                            updated += 1
            elif not dry_run:
                # ffprobe отработал, длительности нет (битый файл) — не повторяем каждый раз.
                with write_txn(conn):
                    record_attempt(conn, image_id, "meta")
        except Exception as exc:
            item_error("meta", image_id, exc)
        progress("meta", done, total)
    return updated


# --------------------------------------------------------------------------- #
def main(argv=None):
    parser = argparse.ArgumentParser(description="Фоновая доиндексация LocalBooru")
    parser.add_argument(
        "--db",
        default=(os.environ.get("LOCALBOORU_DB") or "").strip() or str(BASE_DIR / "booru.db"),
    )
    parser.add_argument("--images-dir", default=None, help="корень картинок (иначе LOCALBOORU_IMAGES_DIR или %%USERPROFILE%%\\Pictures)")
    parser.add_argument("--videos-dir", default=None, help="корень видео (иначе LOCALBOORU_VIDEOS_DIR или %%USERPROFILE%%\\Videos)")
    parser.add_argument("--audio-dir", default=None, help="корень аудио (иначе LOCALBOORU_AUDIO_DIR или %%USERPROFILE%%\\Music)")
    parser.add_argument("--stages", default="tags,ocr,meta", help="tags,ocr,meta через запятую")
    parser.add_argument("--limit-tags", type=int, default=0)
    parser.add_argument("--limit-ocr", type=int, default=0)
    parser.add_argument("--limit-meta", type=int, default=0)
    parser.add_argument("--dry-run", action="store_true", help="ничего не писать в БД")
    args = parser.parse_args(argv)

    global IMG_BASE_DIR, VID_BASE_DIR, AUD_BASE_DIR
    if args.images_dir:
        IMG_BASE_DIR = Path(args.images_dir)
    if args.videos_dir:
        VID_BASE_DIR = Path(args.videos_dir)
    if args.audio_dir:
        AUD_BASE_DIR = Path(args.audio_dir)

    stages = [s.strip() for s in args.stages.split(",") if s.strip()]
    unknown = [s for s in stages if s not in ("tags", "ocr", "meta")]
    if unknown:
        emit({"kind": "error", "message": f"неизвестные этапы: {', '.join(unknown)}"})
        return 1

    try:
        conn = connect(args.db)
    except Exception as exc:
        emit({"kind": "error", "message": f"не открыть БД {args.db}: {exc}"})
        return 1

    runners = {
        "tags": lambda: stage_tags(conn, args.dry_run, args.limit_tags),
        "ocr": lambda: stage_ocr(conn, args.dry_run, args.limit_ocr),
        "meta": lambda: stage_meta(conn, args.dry_run, args.limit_meta),
    }
    summary = {"tags_updated": 0, "ocr_updated": 0, "meta_updated": 0}
    ok = True
    try:
        for stage in stages:
            try:
                summary[f"{stage}_updated"] = int(runners[stage]())
            except Exception as exc:
                ok = False
                emit({"kind": "stage_error", "stage": stage, "message": str(exc)[:500]})
                traceback.print_exc(file=sys.stderr)
    finally:
        conn.close()

    emit({"kind": "done", "ok": ok, "dry_run": bool(args.dry_run), **summary})
    return 0 if ok else 2


if __name__ == "__main__":
    sys.exit(main())
