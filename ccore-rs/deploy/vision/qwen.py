"""2a passagem: Qwen3-VL-2B (4-bit) transcreve o texto e procura simbolo de odio.

So roda na GPU (comum.setup("gpu")); na CPU a 2a passagem fica para depois.
"""
import json, re

PROMPT = (
    "You check profile pictures of a Discord community. Look at the image and answer only with JSON "
    '{"texto": string, "simbolo": boolean, "qual": string}.\n'
    "texto: copy exactly all readable text in the image (empty string if none). Do not translate.\n"
    "simbolo: true only if the image shows a hate symbol: nazi swastika, nazi flag, SS runes, "
    "black sun (sonnenrad), or similar extremist symbol. Military uniforms, flags of countries, "
    "crosses, religious symbols and game logos are NOT hate symbols.\n"
    "qual: name of the symbol, or empty string."
)
SIZE = 448


def load(model_dir, torch, lora=None):
    from transformers import AutoProcessor, BitsAndBytesConfig, Qwen3VLForConditionalGeneration
    quant = BitsAndBytesConfig(load_in_4bit=True, bnb_4bit_quant_type="nf4",
                               bnb_4bit_compute_dtype=torch.bfloat16)
    model = Qwen3VLForConditionalGeneration.from_pretrained(
        model_dir, quantization_config=quant, dtype=torch.bfloat16, device_map={"": 0})
    if lora:
        from peft import PeftModel
        model = PeftModel.from_pretrained(model, lora)
    proc = AutoProcessor.from_pretrained(model_dir)
    return proc, model.eval()


def messages(img, answer=None):
    msgs = [{"role": "user", "content": [{"type": "image"}, {"type": "text", "text": PROMPT}]}]
    if answer is not None:
        msgs.append({"role": "assistant", "content": [{"type": "text", "text": answer}]})
    return msgs


def prepare(img):
    img = img.convert("RGB")
    img.thumbnail((SIZE, SIZE))
    return img


def parse(text):
    m = re.search(r"\{.*\}", text, re.S)
    try:
        d = json.loads(m.group(0)) if m else {}
    except ValueError:
        d = {}
    return {"texto": str(d.get("texto", "")), "simbolo": bool(d.get("simbolo", False)),
            "qual": str(d.get("qual", ""))}


def analyze(torch, proc, model, img):
    img = prepare(img)
    prompt = proc.apply_chat_template(messages(img), add_generation_prompt=True, tokenize=False)
    batch = proc(text=[prompt], images=[img], return_tensors="pt").to(model.device)
    with torch.inference_mode():
        out = model.generate(**batch, max_new_tokens=160, do_sample=False)
    text = proc.batch_decode(out[:, batch["input_ids"].shape[1]:], skip_special_tokens=True)[0]
    return parse(text)
