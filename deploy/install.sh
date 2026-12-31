#!/usr/bin/env bash
# Installs or updates the monitor on this server. Safe to run again.
# Usage: sudo bash install.sh [config.yaml]     (a given file replaces the installed configuration)
set -euo pipefail
[ "$(id -u)" -eq 0 ] || { echo "ERROR: run this with sudo" >&2; exit 1; }
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
etc=/etc/resource-monitor
config=$etc/config.yaml
secrets=$etc/secrets.env

bin=$here/resource-monitor
[ -f "$bin" ] || bin=$here/../dist/resource-monitor-$(uname -m)
[ -f "$bin" ] || { echo "ERROR: no program for $(uname -m). Run build.sh first." >&2; exit 1; }
example=$here/config.example.yaml
[ -f "$example" ] || example=$here/../config.example.yaml
install -d -m 755 "$etc"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
install -m 755 "$bin" "$work/resource-monitor"

# A wrong file must not replace a working one. It is checked under the name that it will have.
if [ -n "${1:-}" ]; then
  cp "$1" "$work/config.yaml"
  "$work/resource-monitor" check-config -c "$work/config.yaml"
fi

if [ ! -s "$secrets" ]; then
  echo "Telegram bot: talk to @BotFather, send /newbot. Paste the token of the bot (nothing is shown)."
  read -rsp "Token: " token; echo
  [[ "$token" =~ ^[0-9]+:[A-Za-z0-9_-]{30,}$ ]] || { echo "ERROR: this is not a bot token" >&2; exit 1; }
  TELEGRAM_BOT_TOKEN=$token "$work/resource-monitor" check-token
  key=$(head -c 24 /dev/urandom | base64 | tr '+/' '-_')
  (umask 077; printf 'TELEGRAM_BOT_TOKEN=%s\nPING_KEY=%s\n' "$token" "$key" > "$secrets")
fi
if ! grep -q '^API_KEY=' "$secrets"; then   # also for an installation from before the REST API
  [ -z "$(tail -c1 "$secrets")" ] || echo >> "$secrets"   # a file edited by hand may end without a new line
  printf 'API_KEY=%s\n' "$(head -c 24 /dev/urandom | base64 | tr '+/' '-_')" >> "$secrets"
fi

if [ -n "${1:-}" ]; then
  [ ! -f "$config" ] || cp -p "$config" "$config.old"
  install -m 644 "$work/config.yaml" "$config"
elif [ ! -f "$config" ]; then
  echo "Send /start to your bot in Telegram, then press Enter."
  read -r
  echo "(If this bot already serves another server, use the same chat id as there.)"
  "$work/resource-monitor" chat-id || echo "The chat ids could not be read. Type yours if you know it."
  read -rp "Your chat id (the number in the first column): " chat
  [[ "$chat" =~ ^-?[0-9]+$ ]] || { echo "ERROR: this is not a chat id" >&2; exit 1; }
  echo "A bot can answer commands like /status for one server only. Other servers only send alerts."
  read -rp "Should this server answer the commands of this bot? [Y/n] " reply
  commands=true
  [[ ! "$reply" =~ ^[Nn] ]] || commands=false
  sed -e "s/chat_ids: \[123456789\]/chat_ids: [$chat]/" -e "s/commands: true /commands: $commands /" \
      -e "s/^services: .*/services: []/" -e '/^checks:/,$c checks: []' "$example" > "$work/config.yaml"
  install -m 644 "$work/config.yaml" "$config"
fi

"$work/resource-monitor" check-config
install -m 755 "$work/resource-monitor" /usr/local/bin/resource-monitor
install -m 644 "$here/resource-monitor.service" /etc/systemd/system/
systemctl daemon-reload
systemctl enable -q resource-monitor
systemctl restart resource-monitor
sleep 3
systemctl is-active -q resource-monitor || { journalctl -u resource-monitor -n 30 --no-pager; exit 1; }
if ! /usr/local/bin/resource-monitor test-message; then
  echo "The monitor runs, but no message arrived. Check chat_ids in $config and the token in $secrets," >&2
  echo "then: sudo systemctl restart resource-monitor && sudo resource-monitor test-message" >&2
  exit 1
fi
echo "Installed. Settings: $config. Log: journalctl -u resource-monitor"
