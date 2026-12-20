#!/usr/bin/env python3
"""Draw an app's Windows installer art from its own name, tagline and icon.

Usage:
    python3 make-installer-art.py path/to/src-tauri [--tagline "Short line"]

Reads productName, bundle.shortDescription and icons/icon.png from the app's
tauri.conf.json folder and writes two 24-bit BMPs that Tauri's NSIS
installer takes:

    installer/sidebar.bmp  164x314  welcome and finish pages
    installer/header.bmp   150x57   top of every other page (and the uninstaller)

Commit both files; CI doesn't run this script. Needs Pillow.
"""

import argparse
import json
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

# Colors from styling/codex-dark/theme.css, so the installer matches the apps.
SIDEBAR_BG = (23, 23, 23)  # --surface-sidebar
PAGE_BG = (32, 32, 32)  # --surface-main, same as MUI_BGCOLOR in installer.nsh
EDGE = (44, 44, 44)  # --border-subtle
TEXT = (237, 237, 237)  # --text-primary
MUTED = (154, 154, 154)  # --text-muted

# Drawn at 3x and scaled down, so text and icon edges stay smooth.
SCALE = 3

FONT_DIRS = [
    "/usr/share/fonts/opentype/inter",
    "/Library/Fonts",
    str(Path.home() / "Library/Fonts"),
    "C:/Windows/Fonts",
]


def font(weight: str, size: int) -> ImageFont.FreeTypeFont:
    names = {
        "semibold": ["Inter-SemiBold.otf", "Inter-SemiBold.ttf", "segoeuib.ttf", "DejaVuSans-Bold.ttf"],
        "regular": ["Inter-Regular.otf", "Inter-Regular.ttf", "segoeui.ttf", "DejaVuSans.ttf"],
    }[weight]
    for name in names:
        for folder in FONT_DIRS + ["/usr/share/fonts/truetype/dejavu"]:
            path = Path(folder) / name
            if path.exists():
                return ImageFont.truetype(str(path), size * SCALE)
    return ImageFont.load_default(size * SCALE)


def wrap(draw: ImageDraw.ImageDraw, text: str, fnt, width: int, max_lines: int) -> list[str]:
    lines: list[str] = []
    line = ""
    for word in text.split():
        trial = f"{line} {word}".strip()
        if draw.textlength(trial, font=fnt) <= width or not line:
            line = trial
        else:
            lines.append(line)
            line = word
    if line:
        lines.append(line)
    if len(lines) > max_lines:
        lines = lines[:max_lines]
        last = lines[-1]
        while last and draw.textlength(last + "…", font=fnt) > width:
            last = last[:-1].rstrip()
        lines[-1] = last + "…"
    return lines


def icon_at(icon: Image.Image, size: int) -> Image.Image:
    return icon.resize((size * SCALE, size * SCALE), Image.LANCZOS)


def save_bmp(img: Image.Image, size: tuple[int, int], path: Path) -> None:
    img.resize(size, Image.LANCZOS).convert("RGB").save(path, format="BMP")


def sidebar(name: str, tagline: str, icon: Image.Image) -> Image.Image:
    w, h = 164 * SCALE, 314 * SCALE
    img = Image.new("RGBA", (w, h), SIDEBAR_BG)
    draw = ImageDraw.Draw(img)
    # Hairline on the right edge where the sidebar meets the page.
    draw.rectangle([w - SCALE, 0, w, h], fill=EDGE)

    size = 88
    x = (w - size * SCALE) // 2
    y = 62 * SCALE
    img.alpha_composite(icon_at(icon, size), (x, y))

    title_font = font("semibold", 15)
    y += size * SCALE + 18 * SCALE
    title = wrap(draw, name, title_font, w - 24 * SCALE, 2)
    for line in title:
        lw = draw.textlength(line, font=title_font)
        draw.text(((w - lw) / 2, y), line, font=title_font, fill=TEXT)
        y += 20 * SCALE

    body_font = font("regular", 10)
    y += 8 * SCALE
    for line in wrap(draw, tagline, body_font, w - 28 * SCALE, 5):
        lw = draw.textlength(line, font=body_font)
        draw.text(((w - lw) / 2, y), line, font=body_font, fill=MUTED)
        y += 14 * SCALE
    return img


def header(icon: Image.Image) -> Image.Image:
    w, h = 150 * SCALE, 57 * SCALE
    img = Image.new("RGBA", (w, h), PAGE_BG)
    size = 40
    # installer.nsh puts the header image on the right, so the icon sits at
    # the right end with the same margin as its top and bottom.
    x = w - (size + 10) * SCALE
    y = (h - size * SCALE) // 2
    img.alpha_composite(icon_at(icon, size), (x, y))
    return img


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("tauri_dir", type=Path, help="folder that holds tauri.conf.json")
    parser.add_argument("--tagline", help="line under the name (default: bundle.shortDescription)")
    parser.add_argument("--name", help="name on the sidebar (default: productName)")
    args = parser.parse_args()

    conf = json.loads((args.tauri_dir / "tauri.conf.json").read_text(encoding="utf-8"))
    name = args.name or conf["productName"]
    tagline = args.tagline or conf.get("bundle", {}).get("shortDescription", "")
    icon_path = args.tauri_dir / "icons" / "icon.png"
    if not icon_path.exists():
        print(f"missing {icon_path}", file=sys.stderr)
        return 1
    icon = Image.open(icon_path).convert("RGBA")

    out = args.tauri_dir / "installer"
    out.mkdir(exist_ok=True)
    save_bmp(sidebar(name, tagline, icon), (164, 314), out / "sidebar.bmp")
    save_bmp(header(icon), (150, 57), out / "header.bmp")
    print(f"wrote {out / 'sidebar.bmp'} and {out / 'header.bmp'}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
