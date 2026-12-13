#!/usr/bin/env python3
"""Генерация иконок Android-лаунчера из десктопной icon.png в корне репозитория.

Пишет в android/res:
  * mipmap-{mdpi,hdpi,xhdpi,xxhdpi,xxxhdpi}/ic_launcher.png (+ _round) — legacy;
  * drawable/ic_launcher_background.xml — фон адаптивной иконки (цвет из иконки);
  * mipmap-xxxhdpi/ic_launcher_foreground.png — арт в safe-zone (66dp из 108dp);
  * mipmap-anydpi-v26/ic_launcher.xml и ic_launcher_round.xml — adaptive-icon.
Если icon.png нет — прежняя программная LB-иконка 192x192 как фолбэк.
"""
from pathlib import Path

from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent
RES = ROOT / "res"
SRC = ROOT.parent / "icon.png"


def fallback_src() -> Image.Image:
    img = Image.new("RGBA", (192, 192), (24, 24, 37, 255))
    d = ImageDraw.Draw(img)
    d.rounded_rectangle([10, 10, 181, 181], radius=38, fill=(24, 24, 37, 255), outline=(137, 180, 250, 255), width=8)
    # L
    d.rectangle([42, 48, 58, 144], fill=(137, 180, 250, 255))
    d.rectangle([42, 128, 92, 144], fill=(137, 180, 250, 255))
    # B
    d.rectangle([104, 48, 120, 144], fill=(235, 240, 255, 255))
    d.rounded_rectangle([104, 48, 152, 98], radius=18, outline=(235, 240, 255, 255), width=14)
    d.rounded_rectangle([104, 92, 156, 144], radius=18, outline=(235, 240, 255, 255), width=14)
    return img


def sample_bg(src: Image.Image) -> str:
    rgba = src.convert("RGBA")
    w, h = rgba.size
    # Тёмная плашка иконки между рамкой и плитками: берём самую тёмную точку
    # верхней полосы (сама рамка светлее и в выборку попадать не должна).
    candidates = []
    for fy in (0.08, 0.10, 0.12):
        for fx in (0.3, 0.5, 0.7):
            px = rgba.getpixel((int(w * fx), max(1, int(h * fy))))
            if px[3] >= 10:
                candidates.append(px)
    if not candidates:
        return "#181825"
    px = min(candidates, key=lambda p: p[0] + p[1] + p[2])
    return "#{:02X}{:02X}{:02X}".format(px[0], px[1], px[2])


def main() -> None:
    src = Image.open(SRC).convert("RGBA") if SRC.is_file() else fallback_src()
    print(f"icon source: {SRC if SRC.is_file() else 'fallback LB'} {src.size}")

    # Legacy-иконки по плотностям (48/72/96/144/192)
    for name, px in [("mdpi", 48), ("hdpi", 72), ("xhdpi", 96), ("xxhdpi", 144), ("xxxhdpi", 192)]:
        out = RES / f"mipmap-{name}"
        out.mkdir(parents=True, exist_ok=True)
        resized = src.resize((px, px), Image.LANCZOS)
        resized.save(out / "ic_launcher.png")
        resized.save(out / "ic_launcher_round.png")
        # Те же картинки под новым именем: сброс залипшего кэша иконок в HyperOS/MIUI.
        resized.save(out / "ic_launcher_new.png")
        resized.save(out / "ic_launcher_new_round.png")

    # Adaptive: фон цветом, арт — в safe-zone 66dp из 108dp (xxxhdpi: 264 из 432)
    bg_hex = sample_bg(src)
    drawable = RES / "drawable"
    drawable.mkdir(parents=True, exist_ok=True)
    (drawable / "ic_launcher_background.xml").write_text(
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<shape xmlns:android="http://schemas.android.com/apk/res/android" android:shape="rectangle">\n'
        f'    <solid android:color="{bg_hex}" />\n'
        "</shape>\n",
        encoding="utf-8",
    )
    fg = Image.new("RGBA", (432, 432), (0, 0, 0, 0))
    art = src.resize((264, 264), Image.LANCZOS)
    fg.paste(art, ((432 - 264) // 2, (432 - 264) // 2), art)
    fg.save(RES / "mipmap-xxxhdpi" / "ic_launcher_foreground.png")

    anydpi = RES / "mipmap-anydpi-v26"
    anydpi.mkdir(parents=True, exist_ok=True)
    adaptive = (
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<adaptive-icon xmlns:android="http://schemas.android.com/apk/res/android">\n'
        '    <background android:drawable="@drawable/ic_launcher_background" />\n'
        '    <foreground android:drawable="@mipmap/ic_launcher_foreground" />\n'
        "</adaptive-icon>\n"
    )
    (anydpi / "ic_launcher.xml").write_text(adaptive, encoding="utf-8")
    (anydpi / "ic_launcher_round.xml").write_text(adaptive, encoding="utf-8")
    (anydpi / "ic_launcher_new.xml").write_text(adaptive, encoding="utf-8")
    (anydpi / "ic_launcher_new_round.xml").write_text(adaptive, encoding="utf-8")
    print(f"adaptive background: {bg_hex}; icons written to {RES}")


if __name__ == "__main__":
    main()
