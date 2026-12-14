"""Partes comuns: device (gpu|cpu) com teto de VRAM, carga do modelo e predicao."""
import io, json, os

DEVICE_FILE = os.path.expanduser("~/.config/ccore-vision/device")
VRAM_GB = 6.0


def device_mode():
    try:
        return open(DEVICE_FILE).read().strip() or "cpu"
    except OSError:
        return "cpu"


def setup(mode):
    """Chamar antes de importar o torch: na CPU a GPU nem e aberta."""
    if mode != "gpu":
        os.environ["CUDA_VISIBLE_DEVICES"] = ""
    import torch
    torch.set_num_threads(4)
    if mode == "gpu" and torch.cuda.is_available():
        total = torch.cuda.get_device_properties(0).total_memory
        torch.cuda.set_per_process_memory_fraction(min(1.0, VRAM_GB * 2**30 / total), 0)
        return torch, torch.device("cuda")
    return torch, torch.device("cpu")


def load(model_dir, torch, device):
    from transformers import AutoImageProcessor, AutoModelForImageClassification
    proc = AutoImageProcessor.from_pretrained(model_dir)
    model = AutoModelForImageClassification.from_pretrained(model_dir).to(device).eval()
    labels = {int(k): v for k, v in model.config.id2label.items()}
    idx = next(i for i, v in labels.items() if v in ("nsfw", "explicito"))
    limiar = 0.5
    try:
        limiar = float(json.load(open(os.path.join(model_dir, "limiar.json")))["explicito"])
    except (OSError, KeyError, ValueError):
        pass
    return proc, model, idx, limiar


def open_image(data):
    from PIL import Image
    Image.MAX_IMAGE_PIXELS = 4096 * 4096
    img = Image.open(io.BytesIO(data))
    img.seek(0)
    return img.convert("RGB")


def predict(torch, device, proc, model, idx, images):
    """Probabilidade de explicito para cada imagem."""
    with torch.inference_mode():
        batch = proc(images=images, return_tensors="pt").to(device)
        with torch.autocast(device.type, enabled=device.type == "cuda"):
            logits = model(**batch).logits
        return torch.softmax(logits.float(), -1)[:, idx].tolist()
