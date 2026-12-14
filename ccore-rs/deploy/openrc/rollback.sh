#!/bin/sh
# Volta o /etc/init.d/ccore-bot ao que era antes do install.sh e tira o
# ccore-llm. Nao reinicia nada, e nao apaga a chave.
set -eu
backup=/var/backups/ccore-openrc
stamp=$(sudo cat "$backup/last")
sudo cp -p "$backup/ccore-bot.$stamp" /etc/init.d/ccore-bot
sudo rc-service ccore-llm stop 2>/dev/null || true
sudo rm -f /etc/init.d/ccore-llm /etc/conf.d/ccore-llm
sudo rc-service ccore-vision stop 2>/dev/null || true
sudo rc-update del ccore-vision default 2>/dev/null || true
sudo rm -f /etc/init.d/ccore-vision /etc/conf.d/ccore-vision
echo "Restaurado. Para valer: sudo rc-service ccore-bot restart"
echo "As chaves em ~/.config/ccore-llm/api-key e ~/.config/ccore-vision/api-key continuam la; apague se quiser."
