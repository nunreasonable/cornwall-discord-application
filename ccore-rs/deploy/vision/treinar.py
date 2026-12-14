"""Treina o classificador binario (ok x explicito) a partir do modelo base.

Uso (pelo comando `visao treinar`): treinar.py [--epocas N]
- publico: dados/publico/nsfw_dataset_v1.zip (porn+hentai = explicito;
  neutral+drawings+sexy = ok: soft e aceitavel);
- limpos: dados/limpos (avatares reais, ok) e dados/feedback/{ok,explicito}.
GPU com teto de 6 GB (comum.setup). SIGTERM salva o checkpoint e sai; rodar de
novo retoma. No fim grava modelo/ com limiar.json e relatorio.json.
"""
import argparse, hashlib, json, os, random, signal, sys, zipfile
import comum

BASE = os.path.expanduser("~/.local/share/ccore-vision")
BASE_MODEL = os.path.join(BASE, "base/falconsai-nsfw")
ZIP = os.path.join(BASE, "dados/publico/nsfw_dataset_v1.zip")
LIMPOS = os.path.join(BASE, "dados/limpos")
FEEDBACK = os.path.join(BASE, "dados/feedback")
OUT = os.path.join(BASE, "modelo")
CKPT = os.path.join(OUT, "ckpt.pt")
EXPLICIT = {"porn", "hentai"}
LOCAL_WEIGHT = 5  # avatares reais aparecem 5x por epoca

stop = False


def on_term(*_):
    global stop
    stop = True


signal.signal(signal.SIGTERM, on_term)


def split_of(key):
    """80/10/10 estavel pelo hash da chave."""
    h = int(hashlib.sha256(key.encode()).hexdigest(), 16) % 10
    return "teste" if h == 0 else "val" if h == 1 else "treino"


def collect():
    items = {"treino": [], "val": [], "teste": []}  # (fonte, caminho, rotulo, grupo)
    with zipfile.ZipFile(ZIP) as z:
        for name in z.namelist():
            if name.endswith("/"):
                continue
            cls = name.split("/")[-2]
            items[split_of(name)].append(("zip", name, int(cls in EXPLICIT), cls))
    for f in sorted(os.listdir(LIMPOS)):
        parts = f.split("-")
        group = parts[0]
        key = parts[1] if group == "discord" else f  # mesma pessoa no mesmo lado
        items[split_of(key)].append(("arq", os.path.join(LIMPOS, f), 0, group))
    for label, sub in ((0, "ok"), (1, "explicito")):
        d = os.path.join(FEEDBACK, sub)
        if os.path.isdir(d):
            for f in sorted(os.listdir(d)):
                items[split_of(f)].append(("arq", os.path.join(d, f), label, "feedback-" + sub))
    return items


class Data:
    def __init__(self, rows, proc, train):
        self.rows, self.proc, self.train, self.zip = rows, proc, train, None

    def __len__(self):
        return len(self.rows)

    def __getitem__(self, i):
        import torch
        src, path, label, _ = self.rows[i]
        try:
            if src == "zip":
                if self.zip is None:
                    self.zip = zipfile.ZipFile(ZIP)
                data = self.zip.read(path)
            else:
                data = open(path, "rb").read()
            img = comum.open_image(data)
        except Exception:
            from PIL import Image
            img = Image.new("RGB", (224, 224))
        if self.train and random.random() < 0.5:
            img = img.transpose(0)  # espelho horizontal
        px = self.proc(images=img, return_tensors="pt")["pixel_values"][0]
        return px, torch.tensor(label)


def scores(torch, device, model, loader):
    out = []
    model.eval()
    with torch.inference_mode():
        for px, y in loader:
            with torch.autocast("cuda", enabled=device.type == "cuda"):
                logits = model(pixel_values=px.to(device)).logits
            out += torch.softmax(logits.float(), -1)[:, 1].tolist()
    return out


def pick_threshold(rows, ps):
    """Menor limiar com 0 falso positivo nos avatares reais e <=0,5% no ok publico."""
    local = [p for (s, _, y, _), p in zip(rows, ps) if y == 0 and s == "arq"]
    pub = sorted(p for (s, _, y, _), p in zip(rows, ps) if y == 0 and s == "zip")
    t_local = max(local, default=0.0) + 1e-4
    t_pub = pub[int(len(pub) * 0.995)] + 1e-4 if pub else 0.5
    return min(0.999, max(0.5, t_local, t_pub))


def report(rows, ps, t):
    r = {"limiar": round(t, 4)}
    by = {}
    for (_, _, y, g), p in zip(rows, ps):
        d = by.setdefault(g, {"n": 0, "marcados": 0, "explicito": bool(y)})
        d["n"] += 1
        d["marcados"] += p >= t
    r["por_grupo"] = by
    tp = sum(1 for (_, _, y, _), p in zip(rows, ps) if y and p >= t)
    fp = sum(1 for (_, _, y, _), p in zip(rows, ps) if not y and p >= t)
    fn = sum(1 for (_, _, y, _), p in zip(rows, ps) if y and p < t)
    r["precisao"] = round(tp / max(1, tp + fp), 4)
    r["recall"] = round(tp / max(1, tp + fn), 4)
    r["falsos_positivos_avatares_reais"] = sum(
        1 for (s, _, y, _), p in zip(rows, ps) if s == "arq" and not y and p >= t)
    return r


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--epocas", type=int, default=3)
    a = ap.parse_args()
    if comum.device_mode() != "gpu":
        sys.exit("modo cpu: rode 'visao gpu' antes de treinar")
    torch, device = comum.setup("gpu")
    if device.type != "cuda":
        sys.exit("sem GPU")
    from transformers import AutoImageProcessor, AutoModelForImageClassification
    from torch.utils.data import DataLoader

    os.makedirs(OUT, mode=0o700, exist_ok=True)
    proc = AutoImageProcessor.from_pretrained(BASE_MODEL)
    model = AutoModelForImageClassification.from_pretrained(
        BASE_MODEL, id2label={0: "ok", 1: "explicito"}, label2id={"ok": 0, "explicito": 1}).to(device)
    items = collect()
    train_rows = [r for r in items["treino"] for _ in range(LOCAL_WEIGHT if r[0] == "arq" else 1)]
    print({k: len(v) for k, v in items.items()}, "treino com peso:", len(train_rows), flush=True)

    opt = torch.optim.AdamW(model.parameters(), lr=2e-5, weight_decay=0.01)
    scaler = torch.amp.GradScaler()
    start = 0
    if os.path.exists(CKPT):
        ck = torch.load(CKPT, map_location=device, weights_only=True)
        model.load_state_dict(ck["model"])
        opt.load_state_dict(ck["opt"])
        start = ck["epoca"]
        print("retomando da epoca", start, flush=True)

    def loader(rows, train):
        return DataLoader(Data(rows, proc, train), batch_size=32, shuffle=train, num_workers=3,
                          persistent_workers=False)

    for epoch in range(start, a.epocas):
        model.train()
        for step, (px, y) in enumerate(loader(train_rows, True)):
            with torch.autocast("cuda"):
                loss = torch.nn.functional.cross_entropy(model(pixel_values=px.to(device)).logits, y.to(device))
            opt.zero_grad(set_to_none=True)
            scaler.scale(loss).backward()
            scaler.step(opt)
            scaler.update()
            if step % 100 == 0:
                mem = torch.cuda.max_memory_allocated() / 2**30
                print(f"epoca {epoch + 1} passo {step} loss {loss.item():.4f} vram_max {mem:.2f} GB", flush=True)
            if stop:
                break
        if stop:
            print("interrompido: checkpoint da epoca anterior mantido", flush=True)
            return
        torch.save({"model": model.state_dict(), "opt": opt.state_dict(), "epoca": epoch + 1}, CKPT)
        os.chmod(CKPT, 0o600)
        print("checkpoint da epoca", epoch + 1, flush=True)

    t = pick_threshold(items["val"], scores(torch, device, model, loader(items["val"], False)))
    rel = report(items["teste"], scores(torch, device, model, loader(items["teste"], False)), t)
    model.save_pretrained(OUT)
    proc.save_pretrained(OUT)
    json.dump({"explicito": t}, open(os.path.join(OUT, "limiar.json"), "w"))
    json.dump(rel, open(os.path.join(OUT, "relatorio.json"), "w"), indent=1)
    os.remove(CKPT)
    print(json.dumps(rel, indent=1), flush=True)


main()
