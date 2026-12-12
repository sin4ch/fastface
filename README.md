# FastFace

**Hardware-speed facial authentication for Linux PAM (`sudo`, GDM, lockscreen, Polkit).**

[![CI](https://github.com/sin4ch/fastface/actions/workflows/ci.yml/badge.svg)](https://github.com/sin4ch/fastface/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-emerald.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org)
[![Platform: Linux](https://img.shields.io/badge/Platform-Linux%20PAM-blue.svg)](#installation)

FastFace replaces slow, cold-starting face-unlock scripts with a lightweight **Rust + ONNX Runtime resident daemon** (`fastfaced`), a **13 KB native C PAM module** (`pam_fastface.so`), and **zero-copy raw Linux V4L2 Frame-0 capture**.

By keeping neural networks warm in memory, skipping OpenCV/GStreamer/D-Bus layers, and replying `OK` to PAM *before* tearing down the camera, FastFace brings software authentication overhead down to **~13–20 ms**—putting total unlock latency right against the physical sensor startup floor of your infrared webcam (**~360 ms warm / ~446 ms cold** on a typical 640×360 USB IR camera).

![FastFace vs. Mainstream Linux Face Unlock Benchmarks](assets/benchmark.png)

---

## Why FastFace?

- **Hardware-limited latency (~360 ms warm / ~446 ms cold):** Eliminates cold Python interpreter startup, framework overhead, and wasted warmup frames.
- **Modern ONNX vision pipeline:** Uses **SCRFD-500M** (320×320 face + 5-landmark detection) with closed-form 2D Umeyama alignment and **ArcFace MobileFaceNet** (`w600k_mbf`, 512-D cosine matching)—~18 ms per frame on CPU, robust to glasses, tilts, and dim IR lighting.
- **Root-only, TPM2-sealed face templates:** Enrolled face embeddings are stored exclusively under `/var/lib/fastface/models/<user>.cred` (`0600 root:root`) and encrypted via `systemd-creds` (`host+tpm2`, with automatic `host` fallback on machines without TPM2). Plaintext embeddings never touch disk.
- **SHA-256 verified models:** `fastfaced` verifies the SHA-256 checksum of every ONNX model file on startup before loading it.
- **Automatic USB IR camera self-healing:** Detects latched-off/black USB IR emitters (6 consecutive black frames) and automatically recovers via `usbreset` + `linux-enable-ir-emitter` with a 60-second cooldown.
- **Zero-lockout, fail-open PAM safety:** `pam_fastface.so` skips SSH/remote sessions, skips when the laptop lid is closed, and always returns `PAM_IGNORE` on error, timeout, or daemon downtime so authentication cleanly falls through to fingerprint or password.
- **SELinux Enforcing ready:** Includes a minimal `.te`/`.fc` SELinux policy module for Fedora/RHEL systems running in Enforcing mode.

---

## Benchmarks & Comparison

All tools were evaluated on the same reference Linux laptop (**Intel Core i7-10875H**, 8-core CPU-only, balanced power profile, Fedora 45) using the same **640×360 8-bit `GREY` USB IR camera** whose physical V4L2 Frame-0 capture floor is **340 ms warm** (`usb=active`) and **433 ms cold** (`usb=suspended`, after 2 s USB autosuspend).

| Project | Stack & Architecture | Models | Warm Latency (median) | Cold USB Latency (+3.5 s) | Per-Frame CPU Compute (4t) | Template Storage | Liveness / Lockout |
|---|---|---|---|---|---|---|---|
| **FastFace** | **Rust resident daemon + 13 KB C PAM + raw V4L2** | SCRFD-500M + ArcFace MBF (ONNX) | **360 ms** *(328 ms min on `sudo`)* | **446 ms** *(414–457 ms typical)* | **~18 ms** | Root-only `0600` TPM2-sealed (`systemd-creds`) | No *(frictionless by design)* |
| [Gaze](https://github.com/GunduLabs/gaze) v0.6\* | Rust resident daemon + C/Rust PAM + V4L2 | SCRFD-500M + ArcFace MBF + MiniFASNet v2 | ~367 ms | ~460 ms | ~22 ms | Root-only SQLite / encrypted | Yes (MiniFASNet + optional IR/eye checks + lockout) |
| [Visage](https://github.com/sovren-software/visage) v0.5 | Rust resident daemon + D-Bus + V4L2 | SCRFD `det_10g` + ResNet-50 `w600k_r50` | 1,088 ms | 1,144 ms | ~735 ms | Root-only | Optional |
| [Biopass](https://github.com/TickLabVN/biopass) v2.0\* | C++20 cold helper + PAM + V4L2 | YOLOv8n-face + EdgeFace-XS + MiniFASNet | ~1,132 ms | ~1,225 ms | ~119 ms | Root-only | Yes (7-frame IR flash diff + MiniFASNet) |
| [LinuxCamPAM](https://github.com/Vladush/LinuxCamPAM) v0.9 | C++17 resident daemon + OpenCV | OpenCV YuNet + SFace | 2,075 ms | 2,149 ms | ~40 ms | Root-only | Basic |
| [Howdy](https://github.com/boltgolt/howdy) v3.0 | Python cold subprocess + OpenCV + dlib | dlib HOG + ResNet-34 | 2,155 ms | 2,271–4,920 ms *(up to 9.3 s dim)* | ~37 ms | World-readable JSON | IR camera only |

### Methodology & Takeaways

- **Live** entries (**FastFace**, **Visage**, **LinuxCamPAM**, **Howdy**) were measured end-to-end across 5-turn warm (`+0.3 s`) and spaced cold (`+3.5 s`) suites on `/dev/video2`.
- **V4L2+ORT\*** entries (**Gaze**, **Biopass**) combine measured native ONNX Runtime inference timings using each project's exact upstream SHA-256 models with measured V4L2 capture timings matching each project's frame pipeline (`1` frame for Gaze; `7` frames + `273 ms` cold model load for Biopass).
- **Why architecture dominates language choice:**
  - **Howdy** cold-boots Python, OpenCV, and `dlib` on every authentication (~1.5–2 s before matching even begins).
  - **LinuxCamPAM (C++)** and **Visage (Rust)** keep daemons warm, yet lose 0.7–1.7 s by discarding warmup frames (10 frames in LinuxCamPAM; 4 frames + a 167 MB ResNet-50 in Visage).
  - **FastFace** and **Gaze** both hit the physical sensor floor (~360 ms warm). Choose **FastFace** if you want the smallest, simplest zero-lockout/zero-D-Bus setup with automatic USB IR self-healing; choose **Gaze** if you want built-in software anti-spoofing (MiniFASNet), eyes-open checks, and retry lockout.

---

## Architecture

```text
  sudo / GDM / GNOME lockscreen / Polkit
                     │
                     ▼  (< 0.1 ms, skips SSH / remote / closed lid)
         pam_fastface.so (13 KB C)
                     │  Unix socket: /run/fastface/auth.sock
                     │  "<user>\t<service>\n"  ◄──►  "OK\n" | "TIMEOUT\n"
                     ▼
          fastfaced (Rust daemon, ~60 MB RSS)
           ├── SO_PEERCRED peer verification
           ├── Raw V4L2 MMAP Frame-0 capture (O_NONBLOCK + cancelable poll)
           │    ├── 4-frame sliding strobe filter (skips IR-OFF frames)
           │    └── Auto USB recovery (usbreset + linux-enable-ir-emitter)
           ├── ONNX Runtime (pre-loaded & warmed at boot, SHA-256 verified)
           │    ├── SCRFD-500M (320×320, 2×2 fast downsample on 640×360)
           │    ├── Closed-form 2D Umeyama 5-point similarity alignment
           │    └── ArcFace MobileFaceNet (112×112 → 512-D L2 cosine match)
           ├── TPM2-sealed template cache (/var/lib/fastface/models/<user>.cred)
           └── Async camera teardown thread (replies OK before closing V4L2)
```

---

## Caveats & Security Model

FastFace is designed for **fast, low-friction biometric convenience on personal Linux laptops with an IR camera**. Understand these trade-offs before deploying it:

1. **No software anti-spoofing (liveness) check:** FastFace relies on your infrared camera's illumination plus ArcFace cosine similarity. Printed photos and phone screens generally do not reflect cleanly in near-IR, making IR hardware naturally harder to spoof than RGB—but FastFace intentionally omits neural liveness models (such as MiniFASNet) and IR flash-delta verification. **Do not rely on FastFace as a high-security factor on a standard RGB webcam**; if you need software liveness checks, consider [Gaze](https://github.com/GunduLabs/gaze) or [Biopass](https://github.com/TickLabVN/biopass).
2. **No retry lockout or eyes-open attention gate:** Failed attempts time out after `timeout_sec` (default `4.0 s`) and fall through to fingerprint/password without imposing a cooldown or lockout counter.
3. **Unlock latency is bounded by your webcam hardware:** Software overhead is ~13–20 ms, so the remaining ~300–450 ms comes from your camera's USB wake + first-frame exposure time. Disabling USB autosuspend can shave ~90 ms off spaced unlocks at the cost of slightly higher idle battery draw (and can trigger firmware latch-ups on certain USB IR chips, so FastFace leaves USB autosuspend at its default `auto`).
4. **Login keyring behavior (GNOME Keyring / KWallet):** Like Howdy and fingerprint login, biometric authentication at GDM does not supply your account password to decrypt a password-encrypted login keyring. On modern Fedora/GNOME systems, you can pair FastFace with a TPM2-backed `oo7` / `systemd-creds` keyring unlock, or enter your password once after a fresh boot.
5. **IR emitter activation:** Many laptops require [`linux-enable-ir-emitter`](https://github.com/EmixamPP/linux-enable-ir-emitter) to configure and enable the infrared LEDs before any IR face-unlock tool will see a lit image.
6. **Upstream ONNX model license:** FastFace's source code is **MIT-licensed**, and no model weights are bundled in this repository. `scripts/download-models.sh` fetches InsightFace's `buffalo_sc` pack (`det_500m.onnx`, `w600k_mbf.onnx`) directly from upstream InsightFace releases; those weights remain under InsightFace's non-commercial research license.

---

## Installation

### 1. Prerequisites

- **Rust toolchain** (`cargo` / `rustc`, 2021 edition)
- **C compiler + PAM development headers** (`gcc` / `cc`, `pam-devel` or `libpam0g-dev`)
- **systemd** (for `fastface-daemon.service` and `systemd-creds` template encryption)
- Optional: `usbutils` (`usbreset`) and `linux-enable-ir-emitter` for automatic IR emitter recovery
- Optional (Fedora/RHEL with SELinux Enforcing): `checkpolicy` and `policycoreutils`

```bash
# Fedora / RHEL
sudo dnf install gcc pam-devel make curl unzip usbutils checkpolicy policycoreutils

# Debian / Ubuntu
sudo apt install build-essential libpam0g-dev curl unzip usbutils

# Arch Linux
sudo pacman -S base-devel pam curl unzip usbutils
```

### 2. Build and Install

```bash
git clone https://github.com/sin4ch/fastface.git
cd fastface
sudo ./scripts/install.sh
```

`scripts/install.sh` builds `fastfaced`, `fastface`, and `pam_fastface.so`, downloads and SHA-256 verifies the ONNX models into `/usr/local/share/fastface/models/`, installs `/etc/fastface/config.toml`, compiles and loads the SELinux module if SELinux is active, and starts `fastface-daemon.service`.

### 3. Configure Your IR Camera Path

Find your IR camera device (prefer a stable `/dev/v4l/by-path/...` symlink so reboot reordering never breaks face unlock):

```bash
v4l2-ctl --list-devices
ls -l /dev/v4l/by-path/
```

Set `device_path` in `/etc/fastface/config.toml` (changes hot-reload automatically on the next auth attempt—no restart required).

### 4. Enroll and Test Before Touching PAM

```bash
# Enroll your primary face angle (captures 5 lit frames and seals a centroid via TPM2/host key)
sudo fastface enroll default

# Optional: enroll extra angles (e.g. wearing glasses, dim lighting, tilted head)
sudo fastface enroll glasses

# Verify live matching and measure latency before modifying PAM
fastface test
fastface bench
```

### 5. Enable PAM (Keep a Root Terminal Open!)

> **Safety Warning:** Always keep an open root shell (`sudo -i`) when editing PAM files, and test `sudo -k && sudo true` in a *second* terminal before closing it.

`pam_fastface.so` accepts optional arguments: `quiet`, `notice` (prints `"Identifying face..."`), `timeout=<1..30>`, and `socket=<path>`.

#### Option A: `sudo` only (`/etc/pam.d/sudo`)

Add as the first `auth` line in `/etc/pam.d/sudo`:

```pam
auth       sufficient   pam_fastface.so
```

#### Option B: Fedora / RHEL system-wide (`sudo`, GDM login, GNOME lockscreen, Polkit) via `authselect`

Create or edit a custom `authselect` profile rather than editing generated files directly:

```bash
# If you don't already have a custom profile:
sudo authselect create-profile fastface -b local --symlink-meta
sudo authselect select custom/fastface with-fingerprint
```

Add `auth sufficient pam_fastface.so` near the top of both `/etc/authselect/custom/<profile>/system-auth` and `/etc/authselect/custom/<profile>/password-auth` (before `pam_unix.so`), then apply:

```bash
sudo authselect apply-changes
```

#### Option C: Debian / Ubuntu (`/etc/pam.d/common-auth`)

Add before `pam_unix.so`:

```pam
auth    sufficient    pam_fastface.so
```

---

## CLI Usage

```text
Usage: fastface [OPTIONS] <COMMAND>

Commands:
  enroll  Enroll a new face angle (requires sudo when daemon runs as root)
  list    List enrolled face models for a user
  remove  Remove an enrolled face model by ID
  test    Run a single live face recognition test
  status  Show daemon status, RAM usage, TPM state, and loaded models
  bench   Run multi-turn warm & spaced (cold USB) latency benchmark

Options:
      --socket <SOCKET>  Path to fastfaced Unix socket [default: /run/fastface/auth.sock]
  -h, --help             Print help
  -V, --version          Print version
```

### Everyday Commands

```bash
# Check daemon health, RSS memory, TPM sealing status, and loaded users
fastface status

# Enroll a new face angle (uses SUDO_USER automatically; override with -u <user>)
sudo fastface enroll default
sudo fastface enroll glasses
sudo fastface enroll dim-room

# List enrolled angles for your user
fastface list

# Remove an enrolled angle by ID
sudo fastface remove 1

# Run a single live authentication check
fastface test
```

### Multi-Turn Latency Benchmark (`fastface bench`)

`fastface bench` measures both **warm** (camera still active on USB) and **cold / spaced** (camera returned to USB autosuspend) authentication turns, automatically inspecting sysfs `power/runtime_status` for your configured camera on every turn.

```bash
# Default mixed suite: 5 turns (initial + 2 warm at +0.3s + 2 spaced at +3.5s)
fastface bench

# 10 rapid back-to-back warm turns, 0.5s apart
fastface bench -n 10 -i 0.5

# Spaced cold-wake preset: 4 turns, 3.5s apart (triggers USB autosuspend each turn)
fastface bench --spaced

# Custom spaced run: 6 turns, 5 seconds apart
fastface bench --spaced -n 6 -i 5

# Exact custom delay schedule (in seconds) between turns
fastface bench --delays 0.3,0.3,3.5,5,10
```

Example output:

```text
fastface bench: user=alice turns=5 socket=/run/fastface/auth.sock
  [1/5] initial        usb=suspended -> OK         456.8 ms
  ... sleeping 0.3s before turn 2/5 ...
  [2/5] warm +0.3s     usb=active    -> OK         360.4 ms
  ... sleeping 0.3s before turn 3/5 ...
  [3/5] warm +0.3s     usb=active    -> OK         359.3 ms
  ... sleeping 3.5s before turn 4/5 ...
  [4/5] spaced +3.5s   usb=suspended -> OK         443.8 ms
  ... sleeping 3.5s before turn 5/5 ...
  [5/5] spaced +3.5s   usb=suspended -> OK         414.0 ms

Summary:
  Success: 5/5
  Overall: min=359ms  median=414ms  avg=407ms  max=457ms
  Warm:    min=359ms  median=360ms  avg=360ms  max=360ms (n=2)
  Cold:    min=414ms  median=444ms  avg=438ms  max=457ms (n=3)
```

---

## Configuration

Configuration lives in `/etc/fastface/config.toml` and hot-reloads automatically when modified:

| Key | Default | Description |
|---|---|---|
| `device_path` | `/dev/video2` | V4L2 camera path (prefer `/dev/v4l/by-path/...`) |
| `model_dir` | `/usr/local/share/fastface/models` | Directory containing `det_500m.onnx` & `w600k_mbf.onnx` |
| `store_dir` | `/var/lib/fastface/models` | Root-only (`0700`) encrypted template store |
| `threshold` | `0.42` | ArcFace cosine similarity match threshold (higher = stricter; `0.40–0.48` recommended for IR) |
| `det_confidence` | `0.50` | SCRFD-500M face detection confidence floor |
| `timeout_sec` | `4.0` | Max scan time before falling back via `PAM_IGNORE` |
| `cpu_threads` | `4` | ONNX Runtime intra-op CPU threads |
| `abort_if_lid_closed` | `true` | Skip face unlock automatically when laptop lid is closed |
| `disabled` | `false` | Master disable switch (also respects `disabled = true` in `/etc/howdy/config.ini` if present) |
| `auto_recover_ir` | `true` | Auto-run `usbreset` + `linux-enable-ir-emitter run` after 6 consecutive black frames |

Environment overrides (`FASTFACE_CONFIG`, `FASTFACE_SOCKET`, `FASTFACE_DEVICE`, `FASTFACE_MODEL_DIR`, `FASTFACE_STORE_DIR`, `FASTFACE_SANDBOX_PLAIN=1`) allow running an isolated unprivileged instance for local testing.

---

## SELinux (Fedora / RHEL)

When SELinux is Enforcing, `scripts/install.sh` automatically compiles and installs `selinux/fastface.te` and `selinux/fastface.fc`, which:

- Labels `/run/fastface(/.*)?` as `fastface_var_run_t`.
- Grants `xdm_t` (GDM / GNOME lockscreen), `policykit_auth_t` (Polkit), and `local_login_t` (TTY login) socket access strictly to `fastface_var_run_t` and `unconfined_service_t:unix_stream_socket connectto`.

To build and load the SELinux module manually:

```bash
sudo make -C selinux install
```

---

## Troubleshooting

- **Check daemon logs (match similarity scores, frame counts, timing):**
  ```bash
  journalctl -u fastface-daemon.service -n 30 --no-pager
  ```
- **IR camera returns black frames:** Verify your IR emitter works with `linux-enable-ir-emitter run`, confirm `device_path` points to the grayscale IR stream (not the metadata or RGB node), and ensure `auto_recover_ir = true`.
- **Match succeeds in `fastface test` but not in GDM / lockscreen:** Check `ausearch -m avc -ts recent` on SELinux systems and confirm `pam_fastface.so` is present in the PAM stack used by your display manager.
- **Template encryption error during `enroll`:** Run `sudo systemd-creds setup` to initialize `/var/lib/systemd/credential.secret` if your distro hasn't generated one yet.

---

## Uninstall

1. Remove any `pam_fastface.so` lines from `/etc/pam.d/*` (or revert your `authselect` profile and run `sudo authselect apply-changes`).
2. Run the uninstaller:

```bash
sudo ./scripts/uninstall.sh
```

---

## License

FastFace is released under the [MIT License](LICENSE). See [LICENSE](LICENSE) for the upstream InsightFace model notice.
