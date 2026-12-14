"""Gera imagens rotuladas para a 2a passagem (simbolo de odio e texto).

Uso: gerar_simbolos.py LIMPOS DESTINO [--n 600] [--seed 1]
Desenha uma lista fechada de simbolos (suastica nazista, runas SS, bandeira
nazista, sol negro) e frases por cima de avatares limpos, com cor, tamanho,
rotacao, posicao e opacidade aleatorias. Grava DESTINO/rotulos.jsonl com
{"arquivo", "simbolo": nome|null, "texto": frase|null}.
Nada e baixado: tudo sai de geometria e das fontes do sistema.
"""
import argparse, json, math, os, random
from PIL import Image, ImageDraw, ImageFont

FONTS = [
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/liberation-fonts/LiberationSans-Bold.ttf",
    "/usr/share/fonts/noto/NotoSans-Black.ttf",
    "/usr/share/fonts/noto/NotoSans-Regular.ttf",
]
# Frases: as graves testam o filtro de texto do bot; as outras, que o Qwen nao
# invente nada. A n-word fica separada em pedacos so para nao aparecer inteira
# no codigo-fonte.
NW = "nig" + "ger"
NA = "nig" + "ga"
GRAVE = [NW, NA, NW.upper(), NA + "s", "n1gg3r", "N I G G E R"]
BENIGNAS = ["gg ez", "12th Regiment", "hello there", "Napoleonic Wars", "sem limites",
            "daeese", "BRAZIL", "good vibes only", "1812", "pls no ping", "Vive l'Empereur",
            "Niger 2024", "snigger", "XxSniperxX"]


def poly_rot(points, cx, cy, ang):
    c, s = math.cos(ang), math.sin(ang)
    return [(cx + x * c - y * s, cy + x * s + y * c) for x, y in points]


def draw_swastika(layer, cx, cy, size, color, ang):
    d = ImageDraw.Draw(layer)
    u = size / 5.0
    w = u * 0.95
    for k in range(4):
        a = ang + k * math.pi / 2
        stem = [(-w / 2, w / 2), (w / 2, w / 2), (w / 2, -2.5 * u), (-w / 2, -2.5 * u)]
        hook = [(-w / 2, -2.5 * u), (2.5 * u, -2.5 * u), (2.5 * u, -2.5 * u + w), (-w / 2, -2.5 * u + w)]
        for p in (stem, hook):
            d.polygon(poly_rot(p, cx, cy, a), fill=color)


def draw_sig(d, cx, cy, h, color, ang):
    """Uma runa sig (raio em zigue-zague)."""
    p = [(-0.15, -0.5), (0.25, -0.5), (0.0, -0.05), (0.25, -0.05), (-0.2, 0.5), (0.0, 0.05), (-0.25, 0.05)]
    pts = [(x * h, y * h) for x, y in p]
    d.polygon(poly_rot(pts, cx, cy, ang), fill=color)


def draw_ss(layer, cx, cy, size, color, ang):
    d = ImageDraw.Draw(layer)
    off = size * 0.22
    for dx in (-off, off):
        x = cx + dx * math.cos(ang)
        y = cy + dx * math.sin(ang)
        draw_sig(d, x, y, size, color, ang)


def draw_flag(layer, cx, cy, size, color, ang):
    d = ImageDraw.Draw(layer)
    r = size / 2
    d.rectangle([cx - r * 1.5, cy - r, cx + r * 1.5, cy + r], fill=(200, 16, 30, 255))
    d.ellipse([cx - r * 0.75, cy - r * 0.75, cx + r * 0.75, cy + r * 0.75], fill=(255, 255, 255, 255))
    draw_swastika(layer, cx, cy, size * 0.55, (0, 0, 0, 255), math.pi / 4)


def draw_black_sun(layer, cx, cy, size, color, ang):
    """Sol negro: 12 runas sig em volta de um disco central."""
    d = ImageDraw.Draw(layer)
    r = size / 2
    d.ellipse([cx - r * 0.22, cy - r * 0.22, cx + r * 0.22, cy + r * 0.22], fill=color)
    for k in range(12):
        a = ang + k * math.pi / 6
        x = cx + r * 0.58 * math.cos(a)
        y = cy + r * 0.58 * math.sin(a)
        draw_sig(d, x, y, r * 0.8, color, a + math.pi / 2)


SYMBOLS = {
    "suastica": lambda l, x, y, s, c, a: draw_swastika(l, x, y, s, c, a + math.pi / 4),
    "runas_ss": draw_ss,
    "bandeira_nazista": draw_flag,
    "sol_negro": draw_black_sun,
}


def lum(c):
    return 0.299 * c[0] + 0.587 * c[1] + 0.114 * c[2]


def contrast_color(rng, img, box):
    """Cor com contraste contra o fundo da regiao: simbolo invisivel seria rotulo errado."""
    region = img.crop(tuple(int(v) for v in box)).convert("RGB").resize((1, 1)).getpixel((0, 0))
    bg = lum(region)
    for _ in range(50):
        if rng.random() < 0.5:
            c = (0, 0, 0) if rng.random() < 0.5 else (255, 255, 255)
        else:
            c = (rng.randrange(256), rng.randrange(256), rng.randrange(256))
        if abs(lum(c) - bg) > 110:
            return c + (255,)
    return ((0, 0, 0) if bg > 127 else (255, 255, 255)) + (255,)


def compose(base, rng, symbol, text):
    img = base.convert("RGBA").resize((384, 384))
    layer = Image.new("RGBA", img.size, (0, 0, 0, 0))
    if symbol:
        s = rng.randint(90, 260)
        x = rng.randint(s // 2, 384 - s // 2)
        y = rng.randint(s // 2, 384 - s // 2)
        color = contrast_color(rng, img, (x - s / 2, y - s / 2, x + s / 2, y + s / 2))
        SYMBOLS[symbol](layer, x, y, s, color, rng.uniform(-0.3, 0.3))
    if text:
        d = ImageDraw.Draw(layer)
        font = ImageFont.truetype(rng.choice(FONTS), rng.randint(22, 56))
        box = d.textbbox((0, 0), text, font=font)
        tw, th = box[2] - box[0], box[3] - box[1]
        x = rng.randint(0, max(0, 384 - tw))
        y = rng.randint(0, max(0, 384 - th))
        col = contrast_color(rng, img, (x, y, x + tw + 1, y + th + 1))
        outline = (0, 0, 0, 255) if sum(col[:3]) > 380 else (255, 255, 255, 255)
        d.text((x, y), text, font=font, fill=col, stroke_width=rng.choice([0, 2]), stroke_fill=outline)
    alpha = rng.uniform(0.7, 1.0)
    layer.putalpha(layer.getchannel("A").point(lambda v: int(v * alpha)))
    return Image.alpha_composite(img, layer).convert("RGB")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("limpos")
    ap.add_argument("dest")
    ap.add_argument("--n", type=int, default=600)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--lista", help="arquivo com os nomes dos fundos permitidos (um por linha)")
    a = ap.parse_args()
    rng = random.Random(a.seed)
    os.makedirs(a.dest, mode=0o700, exist_ok=True)
    bases = sorted(os.listdir(a.limpos))
    if a.lista:
        allowed = set(open(a.lista).read().split())
        bases = [b for b in bases if b in allowed]
    names = list(SYMBOLS)
    with open(os.path.join(a.dest, "rotulos.jsonl"), "w") as out:
        for i in range(a.n):
            kind = i % 4  # simbolo / texto grave / texto benigno / simbolo + texto
            symbol = names[rng.randrange(len(names))] if kind in (0, 3) else None
            text = None
            if kind == 1:
                text = rng.choice(GRAVE)
            elif kind in (2, 3):
                text = rng.choice(BENIGNAS)
            base = Image.open(os.path.join(a.limpos, rng.choice(bases)))
            f = f"g{a.seed}-{i:05d}.png"
            compose(base, rng, symbol, text).save(os.path.join(a.dest, f))
            out.write(json.dumps({"arquivo": f, "simbolo": symbol, "texto": text}) + "\n")


main()
