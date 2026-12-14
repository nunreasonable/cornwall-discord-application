"""Mede o modelo nas imagens limpas: quantas passariam do limiar (falso positivo).

Uso: avaliar.py MODELO PASTA [PASTA...]
"""
import os, sys
import comum

torch, device = comum.setup("gpu" if comum.device_mode() == "gpu" else "cpu")
proc, model, idx, limiar = comum.load(sys.argv[1], torch, device)
scores = []
for pasta in sys.argv[2:]:
    files = sorted(os.listdir(pasta))
    for i in range(0, len(files), 32):
        imgs, names = [], []
        for f in files[i:i + 32]:
            try:
                imgs.append(comum.open_image(open(os.path.join(pasta, f), "rb").read()))
                names.append(f)
            except Exception:
                pass
        if imgs:
            scores += zip(comum.predict(torch, device, proc, model, idx, imgs), names)
scores.sort(reverse=True)
print(f"device={device} imagens={len(scores)} limiar_atual={limiar}")
for t in (0.5, 0.7, 0.8, 0.9, 0.95, 0.98, 0.99):
    by = {}
    for p, n in scores:
        if p >= t:
            by[n.split("-")[0]] = by.get(n.split("-")[0], 0) + 1
    print(f"  >= {t}: {sum(by.values())} falsos positivos {by}")
print("maiores:")
for p, n in scores[:15]:
    print(f"  {p:.3f} {n}")
