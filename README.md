# FastFace

[![License: MIT](https://img.shields.io/badge/License-MIT-emerald.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org)
[![Platform: Linux](https://img.shields.io/badge/Platform-Linux%20PAM-blue.svg)](#installation)

FastFace provides fast facial authentication for Linux PAM (the Linux login authentication system) across `sudo`, GDM, lockscreens, and Polkit.
It combines a resident Rust daemon (a background program) named `fastfaced` with a 13 KB C PAM module named `pam_fastface.so`.
The daemon keeps face recognition models warm in memory and captures frames through raw V4L2 (the Linux video capture interface) without OpenCV, GStreamer, or D-Bus.
Software processing adds 13 to 20 ms per unlock on a typical laptop CPU.
Total unlock time sits near the physical startup limit of an infrared webcam, at 360 ms warm and 446 ms after idle USB sleep.

![FastFace vs. Mainstream Linux Face Unlock Benchmarks](assets/benchmark.png)

## Features

FastFace removes the main delays that slow down Linux face unlock tools:

- Keeps ONNX Runtime (an engine that runs neural network files) sessions loaded in memory at all times.
- Captures the first lit frame from V4L2 instead of discarding warmup frames.
- Runs SCRFD-500M for face detection and ArcFace MobileFaceNet (`w600k_mbf`) for matching at about 18 ms per frame on CPU.
- Replies `OK` to PAM before a background thread closes the camera device.
- Stores enrolled face embeddings (numeric face signatures) in root-only `0600` files at `/var/lib/fastface/models/<user>.cred`. The daemon encrypts each file with `systemd-creds` through TPM2 (the security chip on the motherboard) and the host secret.
- Computes the SHA-256 hash of each ONNX model file on startup and stops if a file does not match.
- Resets frozen USB infrared cameras through `usbreset` and `linux-enable-ir-emitter` after six black frames in a row.
- Skips SSH sessions, remote services, and closed laptop lids, and returns `PAM_IGNORE` on any error or timeout so fingerprint or password login still works.
- Includes a minimal policy for SELinux (a Linux access control system) in Enforcing mode on Fedora and RHEL.

## Benchmarks and comparison

All tools in the table below ran on the same Linux laptop.
The test system used an 8-core Intel Core i7-10875H CPU, balanced power mode, Fedora 45, and a 640x360 8-bit `GREY` USB infrared camera.
That camera has a physical V4L2 Frame-0 floor of 340 ms when USB is active.
After USB autosuspend (a power mode that puts idle USB devices to sleep after 2 seconds), the hardware floor rises to 433 ms.

| Project | Architecture | Models | Warm median | Cold USB (+3.5 s) | Per-frame CPU (4 threads) | Template storage | Liveness and lockout |
|---|---|---|---|---|---|---|---|
| FastFace | Rust daemon, 13 KB C PAM, raw V4L2 | SCRFD-500M, ArcFace MBF | 360 ms (328 ms min on `sudo`) | 446 ms (414 to 457 ms typical) | 18 ms | Root-only `0600`, TPM2-sealed (`systemd-creds`) | No |
| [Gaze](https://github.com/GunduLabs/gaze) v0.6\* | Rust daemon, native PAM, V4L2 | SCRFD-500M, ArcFace MBF, MiniFASNet v2 | ~367 ms | ~460 ms | 22 ms | Root-only encrypted store | Yes (MiniFASNet, optional IR and eye rules, lockout) |
| [Visage](https://github.com/sovren-software/visage) v0.5 | Rust daemon, D-Bus, V4L2 | SCRFD `det_10g`, ResNet-50 `w600k_r50` | 1,088 ms | 1,144 ms | 735 ms | Root-only | Optional |
| [Biopass](https://github.com/TickLabVN/biopass) v2.0\* | C++20 cold helper, PAM, V4L2 | YOLOv8n-face, EdgeFace-XS, MiniFASNet | ~1,132 ms | ~1,225 ms | 119 ms | Root-only | Yes (7-frame IR flash difference and MiniFASNet) |
| [LinuxCamPAM](https://github.com/Vladush/LinuxCamPAM) v0.9 | C++17 daemon, OpenCV | OpenCV YuNet, SFace | 2,075 ms | 2,149 ms | 40 ms | Root-only | Basic |
| [Howdy](https://github.com/boltgolt/howdy) v3.0 | Python cold subprocess, OpenCV, dlib | dlib HOG, ResNet-34 | 2,155 ms | 2,271 to 4,920 ms (up to 9.3 s dim) | 37 ms | World-readable JSON | IR camera only |

Live numbers for FastFace, Visage, LinuxCamPAM, and Howdy come from end-to-end 5-turn warm (+0.3 s) and spaced cold (+3.5 s) runs on `/dev/video2`.
Marked entries (\*) for Gaze and Biopass combine measured ONNX Runtime inference on their upstream SHA-256 models with measured V4L2 capture times.
Those capture times match the frame pipeline of each project: 1 frame for Gaze, and 7 frames plus 273 ms cold model load for Biopass.

Architecture explains almost all of the speed gap between these tools.
Howdy starts a new Python process and loads dlib on every unlock, which adds 1.5 to 2 seconds before matching starts.
LinuxCamPAM keeps a C++ daemon warm, but it drops 10 warmup frames and loses about 1.7 seconds.
Visage keeps a Rust daemon warm, but it drops 4 warmup frames.
It also runs a 167 MB ResNet-50 model that takes 735 ms per frame on CPU.
FastFace and Gaze both sit near the 340 ms camera floor.
Pick FastFace if you want a small daemon with no D-Bus layer, no retry lockout, and automatic USB infrared recovery.
Pick Gaze if you want built-in software liveness, eyes-open rules, and retry lockout.

## Architecture

Each PAM prompt calls `pam_fastface.so`, which opens `/run/fastface/auth.sock` in under 0.1 ms and sends `<user>\t<service>\n`.
The daemon reads the caller UID through `SO_PEERCRED` (a Linux kernel mechanism that identifies the local socket peer).
It then captures Frame 0 from V4L2, runs detection and matching, and writes `OK\n` or `TIMEOUT\n`.
When a match succeeds, the daemon sends `OK\n` first and hands camera teardown to a separate thread so the unlock finishes immediately.

```text
  sudo / GDM / GNOME lockscreen / Polkit
                     │
                     ▼  (< 0.1 ms, skips SSH, remote hosts, and closed lid)
         pam_fastface.so (13 KB C)
                     │  Unix socket: /run/fastface/auth.sock
                     │  "<user>\t<service>\n"  <-->  "OK\n" | "TIMEOUT\n"
                     ▼
          fastfaced (Rust daemon, ~60 MB RSS)
           ├── SO_PEERCRED caller validation
           ├── Raw V4L2 MMAP Frame-0 capture (O_NONBLOCK + cancelable poll)
           │    ├── 4-frame sliding strobe filter (skips IR-OFF frames)
           │    └── Auto USB recovery (usbreset + linux-enable-ir-emitter)
           ├── ONNX Runtime (pre-loaded and warmed at boot, SHA-256 checked)
           │    ├── SCRFD-500M (320x320, 2x2 fast downsample on 640x360)
           │    ├── Closed-form 2D Umeyama 5-point similarity alignment
           │    └── ArcFace MobileFaceNet (112x112 -> 512-D cosine match)
           ├── TPM2-sealed template cache (/var/lib/fastface/models/<user>.cred)
           └── Async camera teardown thread (replies OK before closing V4L2)
```

## Security model and caveats

FastFace trades strict anti-spoofing gates for speed and low friction on personal Linux laptops with an infrared camera.
Read these six caveats before you install FastFace:

- No software anti-spoofing: FastFace relies on infrared hardware illumination and cosine similarity (a score that measures how close two faces are). Do not treat FastFace as high-security login on a standard RGB webcam. If you need neural liveness, use [Gaze](https://github.com/GunduLabs/gaze) or [Biopass](https://github.com/TickLabVN/biopass).
- No retry lockout or eyes-open gate: Failed scans stop after `timeout_sec` (4.0 seconds by default). Control then passes to fingerprint or password without a lockout timer.
- Camera hardware floor: Software adds 13 to 20 ms, so your webcam controls the remaining 300 to 450 ms of delay. Keeping USB autosuspend enabled saves battery and prevents emitter lockups on some USB cameras, at a cost of about 90 ms on spaced unlocks.
- Login keyring unlock: Biometric login at GDM does not supply your account password to a password-locked keyring. Pair FastFace with a TPM2-backed `oo7` or `systemd-creds` keyring setup, or type your password once after boot.
- Infrared emitter setup: Many laptops need [`linux-enable-ir-emitter`](https://github.com/EmixamPP/linux-enable-ir-emitter) before the infrared LEDs turn on during capture.
- Upstream model license: FastFace code uses the MIT license and bundles no model weights. The download script fetches InsightFace `buffalo_sc` (`det_500m.onnx` and `w600k_mbf.onnx`) from InsightFace releases, and those weights stay under the InsightFace non-commercial research license.

## Installation

You need a Rust toolchain (`cargo` and `rustc`), a C compiler, PAM development headers, and `systemd`.
Install `usbutils` (`usbreset`) and `linux-enable-ir-emitter` if you want automatic infrared recovery.
On Fedora or RHEL with SELinux Enforcing, also install `checkpolicy` and `policycoreutils`.

```bash
# Fedora / RHEL
sudo dnf install gcc pam-devel make curl unzip usbutils checkpolicy policycoreutils

# Debian / Ubuntu
sudo apt install build-essential libpam0g-dev curl unzip usbutils

# Arch Linux
sudo pacman -S base-devel pam curl unzip usbutils
```

Follow these steps to build, install, and test FastFace before you change PAM:

1. Clone the repository and run the installer as root. The script builds `fastfaced`, `fastface`, and `pam_fastface.so`, and downloads the ONNX models into `/usr/local/share/fastface/models/`. It also creates `/etc/fastface/config.toml`, loads the SELinux policy if SELinux is active, and starts `fastface-daemon.service`.

```bash
git clone https://github.com/sin4ch/fastface.git
cd fastface
sudo ./scripts/install.sh
```

2. List your video devices and find the stable path for your infrared camera. Prefer a symlink under `/dev/v4l/by-path/` over `/dev/videoN`, because `/dev/videoN` numbers can change after reboot.

```bash
v4l2-ctl --list-devices
ls -l /dev/v4l/by-path/
```

3. Set `device_path` in `/etc/fastface/config.toml` to that path. The daemon reloads `/etc/fastface/config.toml` automatically on the next request.
4. Enroll your primary face angle. The daemon captures five lit frames, computes their centroid (an average face signature), and seals it with `systemd-creds`.

```bash
sudo fastface enroll default
```

5. Run a live match test and a latency benchmark before you edit any PAM file.

```bash
fastface test
fastface bench
```

## PAM configuration

Keep an open root shell (`sudo -i`) before you edit any PAM file.
A mistake in a PAM file can block login or `sudo`.
Test `sudo -k && sudo true` in a second terminal before you close the root shell.

`pam_fastface.so` accepts four optional module arguments: `quiet`, `notice` (prints `Identifying face...`), `timeout=<1..30>`, and `socket=<path>`.

For `sudo` only, add this line as the first `auth` rule in `/etc/pam.d/sudo`:

```pam
auth       sufficient   pam_fastface.so
```

For system-wide login on Fedora or RHEL (`sudo`, GDM, GNOME lockscreen, and Polkit), create or edit a custom `authselect` profile.
Add `auth sufficient pam_fastface.so` above `pam_unix.so` in both `/etc/authselect/custom/<profile>/system-auth` and `/etc/authselect/custom/<profile>/password-auth`, then apply the profile:

```bash
sudo authselect create-profile fastface -b local --symlink-meta
sudo authselect select custom/fastface with-fingerprint
# Edit system-auth and password-auth in /etc/authselect/custom/fastface/, then run:
sudo authselect apply-changes
```

For Debian or Ubuntu, add this line above `pam_unix.so` in `/etc/pam.d/common-auth`:

```pam
auth    sufficient    pam_fastface.so
```

## CLI usage

Run `fastface --help` to see all subcommands and flags.
Every command talks to `/run/fastface/auth.sock` by default, and you can override the path with `--socket <PATH>` or `FASTFACE_SOCKET`.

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

Use these commands to manage enrolled faces and inspect the running daemon:

```bash
# Show daemon state, memory use, TPM sealing status, and loaded users
fastface status

# Enroll face angles (uses SUDO_USER automatically; pass -u <user> to override)
sudo fastface enroll default
sudo fastface enroll glasses
sudo fastface enroll dim-room

# List enrolled angles for the current user
fastface list

# Remove an enrolled angle by its numeric ID
sudo fastface remove 1

# Run one live face match
fastface test
```

## Benchmark CLI (`fastface bench`)

`fastface bench` runs multi-turn authentication tests across both warm and spaced intervals.
Before each turn, it queries the daemon for `device_path` and reads Linux sysfs `power/runtime_status` to label the turn as warm (`active`) or cold (`suspended`).
At the end of the run, it prints separate min, median, average, and max latencies for overall, warm, and cold turns.

```bash
# Default 5-turn mixed suite: initial + 2 warm (+0.3 s) + 2 spaced (+3.5 s)
fastface bench

# 10 warm turns spaced 0.5 seconds apart
fastface bench -n 10 -i 0.5

# Spaced cold-wake preset: 4 turns spaced 3.5 seconds apart
fastface bench --spaced

# 6 spaced turns with a 5-second gap between turns
fastface bench --spaced -n 6 -i 5

# Custom delay schedule (seconds) between turns
fastface bench --delays 0.3,0.3,3.5,5,10
```

Sample output from the default 5-turn mixed suite:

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

## Configuration reference

Edit `/etc/fastface/config.toml` to tune FastFace.
The daemon detects file modification time and reloads changes on the next request without a restart.
For unprivileged sandbox testing, set `FASTFACE_CONFIG`, `FASTFACE_SOCKET`, `FASTFACE_DEVICE`, `FASTFACE_MODEL_DIR`, `FASTFACE_STORE_DIR`, and `FASTFACE_SANDBOX_PLAIN=1`.

| Key | Default | Description |
|---|---|---|
| `device_path` | `/dev/video2` | V4L2 camera path (prefer a `/dev/v4l/by-path/...` symlink) |
| `model_dir` | `/usr/local/share/fastface/models` | Directory that holds `det_500m.onnx` and `w600k_mbf.onnx` |
| `store_dir` | `/var/lib/fastface/models` | Root-only (`0700`) directory for encrypted face templates |
| `threshold` | `0.42` | ArcFace cosine similarity match floor (higher is stricter, 0.40 to 0.48 works well on IR) |
| `det_confidence` | `0.50` | SCRFD-500M face detection confidence floor |
| `timeout_sec` | `4.0` | Scan time limit in seconds before PAM fallback |
| `cpu_threads` | `4` | ONNX Runtime intra-op CPU thread count |
| `abort_if_lid_closed` | `true` | Skip face unlock when `/proc/acpi/button/lid/*/state` reports closed |
| `disabled` | `false` | Master disable flag (also reads `disabled = true` from `/etc/howdy/config.ini` if present) |
| `auto_recover_ir` | `true` | Run `usbreset` and `linux-enable-ir-emitter run` after 6 black frames in a row |

## SELinux and troubleshooting

On systems with SELinux Enforcing, `scripts/install.sh` compiles and loads `selinux/fastface.te` and `selinux/fastface.fc`.
That policy labels `/run/fastface(/.*)?` as `fastface_var_run_t` and grants `xdm_t` (GDM and GNOME lockscreen), `policykit_auth_t` (Polkit), and `local_login_t` (TTY login) connect access to `fastfaced`.
To build and load the SELinux module on its own, run `sudo make -C selinux install`.

Use these steps when face unlock fails:

1. Read the last 30 lines of the daemon log to inspect similarity scores, frame counts, and timing:

```bash
journalctl -u fastface-daemon.service -n 30 --no-pager
```

2. If the log shows black frames, run `sudo linux-enable-ir-emitter run`. Make sure that `device_path` in `/etc/fastface/config.toml` points to the grayscale infrared node, not the metadata or RGB node.
3. If `fastface test` succeeds but GDM fails, run `sudo ausearch -m avc -ts recent` to look for SELinux denials. Also make sure that `pam_fastface.so` appears in your PAM stack.
4. If `fastface enroll` fails with a `systemd-creds` encryption error, run `sudo systemd-creds setup` to create `/var/lib/systemd/credential.secret`.

## Uninstall

Remove every `pam_fastface.so` line from `/etc/pam.d/*` (or revert your `authselect` profile and run `sudo authselect apply-changes`) before you uninstall.
If PAM still references a deleted module, authentication logs errors on every prompt.
After you clean up PAM, run the uninstaller as root from the repository directory:

```bash
sudo ./scripts/uninstall.sh
```

## License

FastFace code uses the [MIT License](LICENSE).
The repository does not distribute neural network weights.
See [LICENSE](LICENSE) for the upstream InsightFace model license terms.
