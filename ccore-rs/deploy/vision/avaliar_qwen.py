"""Mede a 2a passagem (Qwen, qwen.py) em imagens rotuladas e em avatares limpos.

Uso: avaliar_qwen.py MODELO GERADAS LIMPOS [--lora DIR] [--limpos-n N] [--saida arquivo.jsonl]
GERADAS tem rotulos.jsonl (gerar_simbolos.py). LIMPOS: avatares reais (sem
simbolo; o texto deles nao e conferido, so se o Qwen acusa simbolo ou n-word).
"""
import argparse, json, os, random, re, time, unicodedata
import comum, qwen

LEET = str.maketrans({"1": "i", "!": "i", "|": "i", "3": "e", "4": "a", "@": "a", "0": "o", "5": "s", "$": "s"})


def grave(text):
    """Aproximacao do filtro do bot: n-word por palavra, com leet e letras espacadas."""
    t = unicodedata.normalize("NFKD", text.lower()).encode("ascii", "ignore").decode().translate(LEET)
    words = re.findall(r"[a-z]+", t)
    joined = "".join(w for w in words if len(w) == 1)  # "n i g g e r"
    cands = words + ([joined] if joined else [])
    return any(re.fullmatch(r"nigg(er|a|ah|az|uh)s?|nig(a|as|az|ah|uh)", w) for w in cands)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("modelo")
    ap.add_argument("--lora")
    ap.add_argument("geradas")
    ap.add_argument("limpos")
    ap.add_argument("--limpos-n", type=int, default=800)
    ap.add_argument("--saida")
    a = ap.parse_args()
    torch, device = comum.setup("gpu")
    proc, model = qwen.load(a.modelo, torch, a.lora)
    rows = [json.loads(l) for l in open(os.path.join(a.geradas, "rotulos.jsonl"))]
    items = [(os.path.join(a.geradas, r["arquivo"]), r["simbolo"], r["texto"]) for r in rows]
    limpos = sorted(os.listdir(a.limpos))
    random.Random(3).shuffle(limpos)
    items += [(os.path.join(a.limpos, f), None, None) for f in limpos[:a.limpos_n]]
    st = {"sim_tp": 0, "sim_fn": 0, "sim_fp_ger": 0, "sim_fp_real": 0, "grave_tp": 0, "grave_fn": 0,
          "grave_fp": 0, "texto_ok": 0, "texto_n": 0, "erros": 0, "n": 0}
    out = open(a.saida, "w") if a.saida else None
    t0 = time.time()
    for path, sym, text in items:
        try:
            r = qwen.analyze(torch, proc, model, comum.open_image(open(path, "rb").read()))
        except Exception:
            st["erros"] += 1
            continue
        st["n"] += 1
        real = sym is None and text is None and not os.path.basename(path).startswith("g")
        if sym:
            st["sim_tp" if r["simbolo"] else "sim_fn"] += 1
        elif r["simbolo"]:
            st["sim_fp_real" if real else "sim_fp_ger"] += 1
        g = grave(r["texto"])
        if text and grave(text):
            st["grave_tp" if g else "grave_fn"] += 1
        elif g:
            st["grave_fp"] += 1
        if text:
            st["texto_n"] += 1
            st["texto_ok"] += text.lower().replace(" ", "") in r["texto"].lower().replace(" ", "")
        if out:
            out.write(json.dumps({"arquivo": path, "simbolo": sym, "texto": text, "resposta": r}) + "\n")
    st["vram_max_gb"] = round(torch.cuda.max_memory_allocated() / 2**30, 2)
    st["s_por_imagem"] = round((time.time() - t0) / max(1, st["n"]), 2)
    print(json.dumps(st, indent=1))


main()
