#!/bin/sh
# Instala os init.d endurecidos. Rode como daeese (pede sudo nos passos de root).
# Nao reinicia nada: o ccore-bot so usa a versao nova no proximo restart.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
stamp=$(date +%Y%m%d-%H%M%S)
backup=/var/backups/ccore-openrc
keydir="$HOME/.config/ccore-llm"
keyfile="$keydir/api-key"
visiondir="$HOME/.config/ccore-vision"
visionkey="$visiondir/api-key"

# Passo sem root: a chave do llama-server (0600, do daeese).
umask 077
mkdir -p "$keydir"
if [ ! -s "$keyfile" ]; then
	head -c 32 /dev/urandom | base64 | tr -d '/+=\n' > "$keyfile"
	echo "Chave criada em $keyfile. Copie o conteudo para llm.apiKey no config.jsonc do ccore (nao imprimo aqui)."
fi
chmod 600 "$keyfile"

# Idem para o classificador da moderacao (moderation.apiKeyFile no config).
mkdir -p "$visiondir"
if [ ! -s "$visionkey" ]; then
	head -c 32 /dev/urandom | base64 | tr -d '/+=\n' > "$visionkey"
	echo "Chave criada em $visionkey. O config do ccore le pelo moderation.apiKeyFile."
fi
chmod 600 "$visionkey"

sudo mkdir -p "$backup"
if [ -f /etc/init.d/ccore-bot ]; then
	sudo cp -p /etc/init.d/ccore-bot "$backup/ccore-bot.$stamp"
fi
echo "$stamp" | sudo tee "$backup/last" >/dev/null

sudo install -m 0755 "$here/ccore-bot" /etc/init.d/ccore-bot
sudo install -m 0755 "$here/ccore-llm" /etc/init.d/ccore-llm
[ -e /etc/conf.d/ccore-llm ] || sudo install -m 0644 "$here/ccore-llm.confd" /etc/conf.d/ccore-llm
sudo install -m 0755 "$here/ccore-vision" /etc/init.d/ccore-vision
if [ -f /etc/init.d/ccore-vision ]; then
	sudo cp -p /etc/init.d/ccore-vision "$backup/ccore-vision.$stamp"
fi
if [ -f /etc/conf.d/ccore-vision ]; then
	sudo cp -p /etc/conf.d/ccore-vision "$backup/ccore-vision.confd.$stamp"
fi
sudo install -m 0644 "$here/ccore-vision.confd" /etc/conf.d/ccore-vision
sudo rc-update add ccore-vision default

echo "Instalado. Nada foi reiniciado."
echo "Aplicar no bot: sudo rc-service ccore-bot restart"
echo "Modelo (so se for usar): sudo rc-service ccore-llm start"
echo "Visao (moderacao): sudo rc-service ccore-vision restart; depois use o comando visao gpu|cpu|status"
echo "Desfazer: $here/rollback.sh"
