"""Junta imagens limpas (rotulo ok) para medir e ajustar o classificador.

Uso: baixar_dados.py CONFIG.jsonc DESTINO [--roblox N]
- avatares (global e do servidor) dos membros dos servidores do bot;
- thumbnails de avatar de usuarios aleatorios do Roblox.
O token sai da config do ccore e nunca e impresso.
"""
import argparse, json, os, random, re, time, urllib.request, urllib.error

UA = {"User-Agent": "DiscordBot (ccore, 1)"}


def get(url, headers=None, tries=4):
    for _ in range(tries):
        req = urllib.request.Request(url, headers={**UA, **(headers or {})})
        try:
            with urllib.request.urlopen(req, timeout=20) as r:
                return r.read()
        except urllib.error.HTTPError as e:
            if e.code == 429:
                wait = float(e.headers.get("Retry-After") or 2)
                time.sleep(min(wait, 30) + 0.3)
                continue
            if e.code in (404, 403):
                return None
            time.sleep(1)
        except Exception:
            time.sleep(1)
    return None


def save(path, data):
    if not data or os.path.exists(path):
        return False
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "wb") as f:
        f.write(data)
    return True


def discord(cfg, dest):
    token = next(cfg[k] for k in ("token", "discordToken", "botToken") if isinstance(cfg.get(k), str))
    auth = {"Authorization": "Bot " + token}
    guilds = json.loads(get("https://discord.com/api/v10/users/@me/guilds", auth))
    n = 0
    for g in guilds:
        after = "0"
        while True:
            raw = get(f"https://discord.com/api/v10/guilds/{g['id']}/members?limit=1000&after={after}", auth)
            members = json.loads(raw or "[]")
            if not members:
                break
            for m in members:
                u = m["user"]
                if u.get("bot"):
                    continue
                urls = []
                if u.get("avatar"):
                    urls.append((f"avatar-{u['avatar']}", f"https://cdn.discordapp.com/avatars/{u['id']}/{u['avatar']}.png?size=256"))
                if m.get("avatar"):
                    urls.append((f"srv-{m['avatar']}", f"https://cdn.discordapp.com/guilds/{g['id']}/users/{u['id']}/avatars/{m['avatar']}.png?size=256"))
                for name, url in urls:
                    path = os.path.join(dest, f"discord-{u['id']}-{name}.png")
                    if not os.path.exists(path):
                        n += save(path, get(url))
            after = members[-1]["user"]["id"]
            if len(members) < 1000:
                break
    print("discord:", n, "imagens novas")


def roblox(dest, want):
    n = 0
    while n < want:
        ids = random.sample(range(1, 9_000_000_000), 100)
        q = ",".join(map(str, ids))
        raw = get(f"https://thumbnails.roblox.com/v1/users/avatar?userIds={q}&size=420x420&format=Png&isCircular=false")
        for item in json.loads(raw or '{"data":[]}').get("data", []):
            if item.get("state") != "Completed" or not item.get("imageUrl"):
                continue
            path = os.path.join(dest, f"roblox-{item['targetId']}.png")
            n += save(path, get(item["imageUrl"]))
            if n >= want:
                break
        time.sleep(1)
    print("roblox:", n, "imagens novas")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("config")
    ap.add_argument("dest")
    ap.add_argument("--roblox", type=int, default=1000)
    a = ap.parse_args()
    cfg = json.loads(re.sub(r"^\s*//.*$", "", open(a.config).read(), flags=re.M))
    os.makedirs(a.dest, mode=0o700, exist_ok=True)
    discord(cfg, a.dest)
    roblox(a.dest, a.roblox)


main()
