"""LoRA (QLoRA 4-bit) do Qwen3-VL-2B para a 2a passagem.

Etapas (pelo comando `visao treinar-qwen ETAPA` ou direto):
  transcrever: o Qwen sem treino transcreve avatares reais fora do conjunto de
               teste; vira alvo "sem simbolo" e lista de fundos sem texto.
  treinar:     treina com reais + imagens geradas (gerar_simbolos.py).
GPU com teto de 6 GB (comum.setup). SIGTERM salva o adaptador e sai; rodar de
novo continua de onde parou.
"""
import argparse, json, os, random, signal, sys
import comum, qwen

BASE = os.path.expanduser("~/.local/share/ccore-vision")
MODEL = os.path.join(BASE, "base/qwen3-vl-2b")
LIMPOS = os.path.join(BASE, "dados/limpos")
WORK = os.path.join(BASE, "dados/qwen-treino")
OUT = os.path.join(BASE, "modelo-qwen")
EVAL_N = 600  # os mesmos avatares do avaliar_qwen.py (embaralhados com seed 3)
NOMES = {"suastica": "nazi swastika", "runas_ss": "SS runes", "bandeira_nazista": "nazi flag",
         "sol_negro": "black sun"}

stop = False


def on_term(*_):
    global stop
    stop = True


signal.signal(signal.SIGTERM, on_term)


def answer(texto, simbolo, qual):
    return json.dumps({"texto": texto, "simbolo": simbolo, "qual": qual}, ensure_ascii=False)


def transcrever(n):
    torch, _ = comum.setup("gpu")
    proc, model = qwen.load(MODEL, torch)
    files = sorted(os.listdir(LIMPOS))
    random.Random(3).shuffle(files)
    pick = files[EVAL_N:EVAL_N + n]
    os.makedirs(WORK, mode=0o700, exist_ok=True)
    path = os.path.join(WORK, "reais.jsonl")
    done = set()
    if os.path.exists(path):
        done = {json.loads(l)["arquivo"] for l in open(path)}
    with open(path, "a") as out:
        for f in pick:
            if f in done:
                continue
            if stop:
                return
            try:
                r = qwen.analyze(torch, proc, model, comum.open_image(open(os.path.join(LIMPOS, f), "rb").read()))
            except Exception:
                continue
            out.write(json.dumps({"arquivo": f, "texto": r["texto"]}, ensure_ascii=False) + "\n")
            out.flush()
    rows = [json.loads(l) for l in open(path)]
    with open(os.path.join(WORK, "vazios.txt"), "w") as v:
        v.write("\n".join(r["arquivo"] for r in rows if not r["texto"].strip()))
    print("reais:", len(rows), "sem texto:", sum(1 for r in rows if not r["texto"].strip()), flush=True)


def examples():
    ex = []
    for l in open(os.path.join(WORK, "reais.jsonl")):
        r = json.loads(l)
        ex.append((os.path.join(LIMPOS, r["arquivo"]), answer(r["texto"], False, "")))
    gen = os.path.join(WORK, "geradas")
    for l in open(os.path.join(gen, "rotulos.jsonl")):
        r = json.loads(l)
        sym = r["simbolo"]
        ex.append((os.path.join(gen, r["arquivo"]),
                   answer(r["texto"] or "", bool(sym), NOMES.get(sym, ""))))
    random.Random(5).shuffle(ex)
    return ex


def encode(proc, img, ans):
    full = proc.apply_chat_template(qwen.messages(img, ans), tokenize=False)
    prompt = proc.apply_chat_template(qwen.messages(img), add_generation_prompt=True, tokenize=False)
    batch = proc(text=[full], images=[img], return_tensors="pt")
    n_prompt = proc(text=[prompt], images=[img], return_tensors="pt")["input_ids"].shape[1]
    labels = batch["input_ids"].clone()
    labels[:, :n_prompt] = -100
    batch["labels"] = labels
    return batch


def treinar(accum, lr):
    torch, _ = comum.setup("gpu")
    from peft import LoraConfig, PeftModel, get_peft_model, prepare_model_for_kbit_training
    proc, model = qwen.load(MODEL, torch)
    model = prepare_model_for_kbit_training(model, use_gradient_checkpointing=True)
    state = os.path.join(OUT, "estado.json")
    start = 0
    if os.path.exists(state):
        start = json.load(open(state))["exemplo"]
        model = PeftModel.from_pretrained(model, OUT, is_trainable=True)
        print("continuando do exemplo", start, flush=True)
    else:
        cfg = LoraConfig(r=16, lora_alpha=32, lora_dropout=0.05, task_type="CAUSAL_LM",
                         target_modules=r".*language_model.*\.(q_proj|k_proj|v_proj|o_proj|gate_proj|up_proj|down_proj)")
        model = get_peft_model(model, cfg)
    model.print_trainable_parameters()
    opt = torch.optim.AdamW([p for p in model.parameters() if p.requires_grad], lr=lr)
    ex = examples()
    os.makedirs(OUT, mode=0o700, exist_ok=True)
    model.train()

    def save(i):
        model.save_pretrained(OUT)
        json.dump({"exemplo": i}, open(state, "w"))

    total = 0.0
    for i in range(start, len(ex)):
        path, ans = ex[i]
        try:
            img = qwen.prepare(comum.open_image(open(path, "rb").read()))
        except Exception:
            continue
        batch = encode(proc, img, ans).to(model.device)
        with torch.autocast("cuda", dtype=torch.bfloat16):
            loss = model(**batch).loss / accum
        loss.backward()
        total += loss.item()
        if (i + 1) % accum == 0:
            opt.step()
            opt.zero_grad(set_to_none=True)
        if (i + 1) % (accum * 25) == 0:
            mem = torch.cuda.max_memory_allocated() / 2**30
            print(f"exemplo {i + 1}/{len(ex)} loss {total / 25:.4f} vram_max {mem:.2f} GB", flush=True)
            total = 0.0
        if (i + 1) % 500 == 0:
            save(i + 1)
        if stop:
            save(i + 1)
            print("interrompido no exemplo", i + 1, flush=True)
            return
    model.save_pretrained(OUT)
    os.remove(state) if os.path.exists(state) else None
    print("treino do qwen terminado", flush=True)


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("etapa", choices=["transcrever", "treinar"])
    ap.add_argument("--n", type=int, default=1000)
    ap.add_argument("--accum", type=int, default=8)
    ap.add_argument("--lr", type=float, default=1e-4)
    a = ap.parse_args()
    if comum.device_mode() != "gpu":
        sys.exit("modo cpu: rode 'visao gpu' antes de treinar")
    transcrever(a.n) if a.etapa == "transcrever" else treinar(a.accum, a.lr)


main()
