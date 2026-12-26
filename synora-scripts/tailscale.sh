#!/bin/bash
set -euo pipefail

export SYNORA_REPOSITORY=tailscale
scripts=$(dirname "$(realpath "$0")")
upstream=${SYNORA_UPSTREAM:-https://pkgs.tailscale.com/stable}
for distro in debian ubuntu; do
    "$scripts/apt-sync.py" --delete "${upstream%/}/$distro" @auto @auto @auto "${SYNORA_STORAGE:?}/$distro"
done
