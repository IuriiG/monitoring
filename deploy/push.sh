#!/usr/bin/env bash
# Installs or updates the monitor on another server over SSH.
# Usage: bash deploy/push.sh user@host [config.yaml]
# The user needs sudo there. The first installation asks for the bot token and chat id.
set -euo pipefail
target=${1:?usage: push.sh user@host [config.yaml]}
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
arch=$(ssh "$target" uname -m)
bin=$root/dist/resource-monitor-$arch
[[ $arch =~ ^(x86_64|aarch64)$ && -f $bin ]] || { echo "ERROR: no program for '$arch'. Run build.sh first." >&2; exit 1; }
dir=$(ssh "$target" mktemp -d)
[[ $dir =~ ^/tmp/[A-Za-z0-9._]+$ ]] || { echo "ERROR: unexpected folder on $target" >&2; exit 1; }
trap 'ssh "$target" "rm -rf $dir"' EXIT
scp -q "$bin" "$target:$dir/resource-monitor"
scp -q "$root/deploy/install.sh" "$root/deploy/resource-monitor.service" "$root/config.example.yaml" "$target:$dir/"
argument=""
if [ -n "${2:-}" ]; then
  scp -q "$2" "$target:$dir/new.${2##*.}"
  argument=$dir/new.${2##*.}
fi
ssh -t "$target" "sudo bash $dir/install.sh $argument"
