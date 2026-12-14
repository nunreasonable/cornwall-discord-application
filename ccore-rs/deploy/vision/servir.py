"""Servico de moderacao (ccore-vision): POST /classificar, POST /analisar, GET /health.

Uso: servir.py MODELO ARQUIVO_DA_CHAVE [PORTA]
O device vem de ~/.config/ccore-vision/device (gpu|cpu); o comando `visao`
troca o arquivo e reinicia este processo.
/analisar (2a passagem, Qwen + LoRA): so no modo gpu; na cpu responde 503 e o
bot tenta de novo depois. Sem base/qwen3-vl-2b ou atual-qwen ao lado do
MODELO, responde 404.
"""
import base64, hmac, json, os, sys, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import comum

MAX_BODY = 12 * 2**20
mode = comum.device_mode()
torch, device = comum.setup(mode)
proc, model, idx, limiar = comum.load(sys.argv[1], torch, device)
key = open(sys.argv[2]).read().strip().encode()
port = int(sys.argv[3]) if len(sys.argv) > 3 else 9932
lock = threading.Lock()
home = os.path.dirname(os.path.abspath(sys.argv[1]))
qwen_base = os.path.join(home, "base/qwen3-vl-2b")
qwen_lora = os.path.join(home, "atual-qwen")
qwen_ok = os.path.isfile(os.path.join(qwen_base, "config.json")) and os.path.isdir(qwen_lora)
qwen_model = None
if qwen_ok and device.type == "cuda":
    import qwen
    qwen_proc, qwen_model = qwen.load(qwen_base, torch, qwen_lora)
qwen_lock = threading.Lock()
print(f"ccore-vision: device={device} limiar={limiar} porta={port} qwen={qwen_model is not None}", flush=True)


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
        self.reply(200, {"status": "ok", "device": device.type.replace("cuda", "gpu"),
                         "qwen": qwen_model is not None})

    def do_POST(self):
        if self.path not in ("/classificar", "/analisar"):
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
        if self.path == "/analisar":
            if not qwen_ok:
                return self.reply(404, {"erro": "2a passagem nao instalada"})
            if qwen_model is None:
                return self.reply(503, {"erro": "cpu"})
            with qwen_lock:
                r = qwen.analyze(torch, qwen_proc, qwen_model, img)
            return self.reply(200, r)
        with lock:
            p = comum.predict(torch, device, proc, model, idx, [img])[0]
        cat = "explicito" if p >= limiar else "ok"
        self.reply(200, {"categoria": cat, "confianca": round(p, 4), "limiar": limiar})

    def log_message(self, fmt, *args):
        pass


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
