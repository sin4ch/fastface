#!/usr/bin/env bash
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Please run as root (e.g. sudo ./scripts/uninstall.sh)." >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

echo "Stopping and removing fastface-daemon.service..."
systemctl disable --now fastface-daemon.service 2>/dev/null || true
rm -f /etc/systemd/system/fastface-daemon.service
systemctl daemon-reload

echo "Removing PAM module, binaries, models, and SELinux policy..."
make -C "${REPO_ROOT}/pam" uninstall || true
rm -f /usr/local/bin/fastfaced /usr/local/bin/fastface
rm -rf /usr/local/share/fastface /etc/fastface /var/lib/fastface

if command -v semodule >/dev/null 2>&1; then
    semodule -r fastface 2>/dev/null || true
fi

cat <<'EOF'
FastFace has been removed.
Important: Remove any `pam_fastface.so` lines you added to `/etc/pam.d/*`
or your authselect profile (e.g. `sudo authselect apply-changes`) so PAM
does not attempt to load the removed module.
EOF
