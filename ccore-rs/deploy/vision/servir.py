"""Servico de classificacao (ccore-vision): POST /classificar, GET /health.

Uso: servir.py MODELO ARQUIVO_DA_CHAVE [PORTA]
O device vem de ~/.config/ccore-vision/device (gpu|cpu); o comando `visao`
troca o arquivo e reinicia este processo.
"""
import base64, hmac, json, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import comum

MAX_BODY = 12 * 2**20
mode = comum.device_mode()
torch, device = comum.setup(mode)
proc, model, idx, limiar = comum.load(sys.argv[1], torch, device)
key = open(sys.argv[2]).read().strip().encode()
port = int(sys.argv[3]) if len(sys.argv) > 3 else 9932
lock = threading.Lock()
print(f"ccore-vision: device={device} limiar={limiar} porta={port}", flush=True)


class Handler(BaseHTTPRequestHandler):
    def reply(self, code, obj):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def authorized(self):
        got = self.headers.get("Authorization", "").removeprefix("Bearer ").strip().encode()
        return bool(key) and hmac.compare_digest(got, key)

    def do_GET(self):
        if self.path != "/health":
            return self.reply(404, {"erro": "nao existe"})
        self.reply(200, {"status": "ok", "device": device.type.replace("cuda", "gpu")})

    def do_POST(self):
        if self.path != "/classificar":
            return self.reply(404, {"erro": "nao existe"})
        if not self.authorized():
            return self.reply(401, {"erro": "chave invalida"})
        size = int(self.headers.get("Content-Length") or 0)
        if size <= 0 or size > MAX_BODY:
            return self.reply(413, {"erro": "tamanho invalido"})
        try:
            data = base64.b64decode(json.loads(self.rfile.read(size))["imagem"], validate=True)
            img = comum.open_image(data)
        except Exception:
            return self.reply(400, {"erro": "imagem invalida"})
        with lock:
            p = comum.predict(torch, device, proc, model, idx, [img])[0]
        cat = "explicito" if p >= limiar else "ok"
        self.reply(200, {"categoria": cat, "confianca": round(p, 4), "limiar": limiar})

    def log_message(self, fmt, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
