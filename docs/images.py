"""Картинки для README из снимков страниц. Сначала: cargo test --lib screens -- --ignored"""
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

HERE = Path(__file__).parent
SHOTS = HERE.parent / "target" / "screens"


def window(name: str, width: int) -> Image.Image:
    """Снимок окна со скруглёнными углами и тонкой рамкой."""
    im = Image.open(SHOTS / f"{name}.ppm").convert("RGB")
    k = 3  # маску рисуем крупнее, чтобы углы были гладкими
    big = Image.new("L", (im.width * k, im.height * k), 0)
    ImageDraw.Draw(big).rounded_rectangle((0, 0, big.width - 1, big.height - 1), 28 * k, fill=255)
    mask = big.resize(im.size, Image.LANCZOS)
    inner = Image.new("L", big.size, 0)
    ImageDraw.Draw(inner).rounded_rectangle((3 * k, 3 * k, big.width - 1 - 3 * k, big.height - 1 - 3 * k), 25 * k, fill=255)
    framed = Image.composite(im, Image.new("RGB", im.size, "#3A4150"), inner.resize(im.size, Image.LANCZOS))
    framed.putalpha(mask)
    return framed.resize((width, round(im.height * width / im.width)), Image.LANCZOS)


def shadow(canvas: Image.Image, im: Image.Image, x: int, y: int) -> None:
    dark = Image.new("RGBA", canvas.size)
    dark.paste((0, 0, 0, 120), (x, y + 18), im.getchannel("A"))
    canvas.alpha_composite(dark.filter(ImageFilter.GaussianBlur(26)))
    canvas.alpha_composite(im, (x, y))


def save(im: Image.Image, name: str) -> None:
    im.save(HERE / f"{name}.png", optimize=True)
    print(name, im.size, (HERE / f"{name}.png").stat().st_size // 1024, "КБ")


def hero() -> None:
    side, mid = 800, 960
    left, right, center = window("main-quiet", side), window("main-turbo", side), window("main-balance", mid)
    edge = 50
    w, h = edge * 2 + side * 2 + mid - 2 * 250, edge * 2 + center.height
    canvas = Image.new("RGBA", (w, h))
    y = edge + (center.height - left.height) // 2
    shadow(canvas, left, edge, y)
    shadow(canvas, right, w - edge - side, y)
    shadow(canvas, center, (w - mid) // 2, edge)
    save(canvas, "hero")


hero()
for page in ("cores", "charts", "test", "rules", "profile", "voltage", "tuned", "tools"):
    save(window(page, 1000), page)
save(window("classic-main", 840), "classic")
save(window("popup", 528), "popup")
