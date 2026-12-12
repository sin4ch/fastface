#!/usr/bin/env bash
set -euo pipefail

if [ "$(id -u)" -ne 0 ]; then
    echo "Please run as root (e.g. sudo ./scripts/install.sh)." >&2
    exit 1
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BUILD_USER="${SUDO_USER:-root}"

run_as_builder() {
    if [ "${BUILD_USER}" != "root" ]; then
        su - "${BUILD_USER}" -c "cd \"${REPO_ROOT}\" && $*"
    else
        (cd "${REPO_ROOT}" && eval "$*")
    fi
}

echo "[1/6] Building Rust daemon and CLI (release)..."
if [ ! -x "${REPO_ROOT}/target/release/fastfaced" ] || [ ! -x "${REPO_ROOT}/target/release/fastface" ]; then
    run_as_builder "cargo build --release"
fi

echo "[2/6] Building and installing C PAM module (pam_fastface.so)..."
make -C "${REPO_ROOT}/pam"
make -C "${REPO_ROOT}/pam" install

echo "[3/6] Downloading & SHA-256 verifying ONNX models..."
bash "${REPO_ROOT}/scripts/download-models.sh" /usr/local/share/fastface/models

echo "[4/6] Installing binaries, config, and TPM2/host-sealed store directory..."
install -m 0755 "${REPO_ROOT}/target/release/fastfaced" /usr/local/bin/fastfaced
install -m 0755 "${REPO_ROOT}/target/release/fastface" /usr/local/bin/fastface
install -d -m 0755 /etc/fastface
if [ ! -f /etc/fastface/config.toml ]; then
    install -m 0644 "${REPO_ROOT}/config/config.toml" /etc/fastface/config.toml
    echo "  Created /etc/fastface/config.toml — edit device_path to match your IR camera."
fi
install -d -m 0700 /var/lib/fastface
install -d -m 0700 /var/lib/fastface/models

if command -v systemd-creds >/dev/null 2>&1 && [ ! -f /var/lib/systemd/credential.secret ]; then
    systemd-creds setup || true
fi

echo "[5/6] Installing systemd service (and SELinux policy if Enforcing)..."
install -m 0644 "${REPO_ROOT}/systemd/fastface-daemon.service" /etc/systemd/system/fastface-daemon.service

if command -v getenforce >/dev/null 2>&1 && [ "$(getenforce)" != "Disabled" ]; then
    if command -v checkmodule >/dev/null 2>&1 && command -v semodule_package >/dev/null 2>&1; then
        make -C "${REPO_ROOT}/selinux" install
        restorecon -v /usr/local/bin/fastfaced /usr/local/bin/fastface \
            /usr/local/share/fastface/models/*.onnx /etc/fastface/config.toml || true
    else
        echo "  NOTE: SELinux is active, but checkmodule/semodule_package were not found."
        echo "  Install policycoreutils-python-utils / checkpolicy and run: sudo make -C selinux install"
    fi
fi

echo "[6/6] Starting fastface-daemon.service..."
systemctl daemon-reload
systemctl enable --now fastface-daemon.service
systemctl restart fastface-daemon.service

for _ in $(seq 1 50); do
    [ -S /run/fastface/auth.sock ] && break
    sleep 0.1
done

if [ ! -S /run/fastface/auth.sock ]; then
    echo "ERROR: /run/fastface/auth.sock did not appear. Check: journalctl -u fastface-daemon.service" >&2
    exit 1
fi

/usr/local/bin/fastface status

cat <<'EOF'

FastFace is installed and running!

Next steps:
  1. Set your IR camera path in /etc/fastface/config.toml (check `ls -l /dev/v4l/by-path/`).
  2. Enroll your face:
       sudo fastface enroll default
  3. Test & benchmark before touching PAM:
       fastface test
       fastface bench
  4. Enable PAM (keep a root terminal open while testing!):
       See README.md for safe PAM lines for sudo, GDM/lockscreen, and polkit.
EOF
