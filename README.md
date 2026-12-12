# FastFace

[![License: MIT](https://img.shields.io/badge/License-MIT-emerald.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/Rust-2021-orange.svg)](https://www.rust-lang.org)

FastFace provides facial authentication for Linux PAM (the Linux login authentication system) across `sudo`, GDM, lockscreens, and Polkit.
A resident Rust daemon (a background program) keeps SCRFD-500M and ArcFace MobileFaceNet ONNX models warm in memory.
It captures Frame 0 directly through raw V4L2 (the Linux video capture interface).
Software work adds 13 to 20 ms per unlock, so speed sits near the physical startup floor of your infrared webcam.

![FastFace vs. Mainstream Linux Face Unlock Benchmarks](assets/benchmark.png)

## Benchmarks

All tools ran on an 8-core Intel Core i7-10875H Linux laptop with a 640x360 `GREY` USB infrared camera.
That camera takes 340 ms warm to return Frame 0.
After USB autosuspend (a power mode that sleeps idle USB devices), Frame 0 takes 433 ms.

| Project | Stack | Warm median | Cold USB (+3.5 s) | Per-frame CPU | Liveness / lockout |
|---|---|---|---|---|---|
| FastFace | Rust daemon, 13 KB C PAM, raw V4L2 | 360 ms (328 ms min) | 446 ms | 18 ms | No |
| [Gaze](https://github.com/GunduLabs/gaze) v0.6\* | Rust daemon, native PAM, V4L2 | ~367 ms | ~460 ms | 22 ms | Yes |
| [Visage](https://github.com/sovren-software/visage) v0.5 | Rust daemon, D-Bus, V4L2 | 1,088 ms | 1,144 ms | 735 ms | Optional |
| [Biopass](https://github.com/TickLabVN/biopass) v2.0\* | C++20 cold helper, PAM, V4L2 | ~1,132 ms | ~1,225 ms | 119 ms | Yes |
| [LinuxCamPAM](https://github.com/Vladush/LinuxCamPAM) v0.9 | C++17 daemon, OpenCV | 2,075 ms | 2,149 ms | 40 ms | Basic |
| [Howdy](https://github.com/boltgolt/howdy) v3.0 | Python cold subprocess, dlib | 2,155 ms | 2,271 to 4,920 ms | 37 ms | No |

Live rows ran 5-turn warm (+0.3 s) and spaced (+3.5 s) suites on `/dev/video2`.
Marked rows (\*) combine measured ONNX Runtime inference on upstream SHA-256 models with measured V4L2 capture times for each frame pipeline.
FastFace matches Gaze near the hardware floor while keeping zero D-Bus layer, root-only TPM2-sealed templates via `systemd-creds`, and automatic USB infrared recovery.

## Install

You need `cargo`, `gcc`, PAM headers (`pam-devel` or `libpam0g-dev`), `systemd`, and `curl`.
Run the installer as root to build the binaries, download SHA-256 verified models, load the SELinux policy if active, and start `fastface-daemon.service`:

```bash
git clone https://github.com/sin4ch/fastface.git
cd fastface
sudo ./scripts/install.sh
```

Set `device_path` in `/etc/fastface/config.toml` to your infrared camera (prefer a `/dev/v4l/by-path/` symlink), then enroll and test before you touch PAM:

```bash
sudo fastface enroll default
fastface test
fastface bench
```

Keep a root shell (`sudo -i`) open before you edit any PAM file.
A wrong PAM line can block login or `sudo`.
Add this line above `pam_unix.so` in `/etc/pam.d/sudo`, `/etc/pam.d/common-auth`, or your `authselect` profile:

```pam
auth       sufficient   pam_fastface.so
```

To remove FastFace, delete the `pam_fastface.so` lines from PAM first and run `sudo ./scripts/uninstall.sh`.

## CLI and benchmark usage

Use `fastface` to manage encrypted face angles and inspect the daemon:

```bash
fastface status                # Show RAM use, TPM state, and loaded users
sudo fastface enroll glasses   # Add another angle (uses SUDO_USER, or pass -u <user>)
fastface list                  # List enrolled angles
sudo fastface remove 1         # Delete angle by ID
fastface test                  # Run one live face match
```

Use `fastface bench` to time multi-turn warm and spaced (cold USB) unlocks.
The command reads Linux sysfs `power/runtime_status` for the active camera before each turn and prints separate warm and cold statistics:

```bash
fastface bench                         # Default: 5 turns (initial, 2 warm +0.3s, 2 spaced +3.5s)
fastface bench -n 10 -i 0.5            # 10 warm turns, 0.5s apart
fastface bench --spaced                # 4 spaced turns, 3.5s apart (USB autosuspend)
fastface bench --delays 0.3,3.5,5,10   # Custom delays in seconds
```

```text
fastface bench: user=alice turns=5 socket=/run/fastface/auth.sock
  [1/5] initial        usb=suspended -> OK         456.8 ms
  [2/5] warm +0.3s     usb=active    -> OK         360.4 ms
  [3/5] warm +0.3s     usb=active    -> OK         359.3 ms
  [4/5] spaced +3.5s   usb=suspended -> OK         443.8 ms
  [5/5] spaced +3.5s   usb=suspended -> OK         414.0 ms

Summary:
  Success: 5/5
  Warm:    min=359ms  median=360ms  avg=360ms  max=360ms (n=2)
  Cold:    min=414ms  median=444ms  avg=438ms  max=457ms (n=3)
```

## Caveats

Read these trade-offs before you rely on FastFace:

- No software anti-spoofing: FastFace relies on infrared illumination and cosine similarity (a score that measures how close two faces are). If you use an RGB webcam or want neural liveness, use [Gaze](https://github.com/GunduLabs/gaze) or [Biopass](https://github.com/TickLabVN/biopass).
- No retry lockout: Failed attempts time out after `timeout_sec` (4.0 s by default) and fall back to fingerprint or password through `PAM_IGNORE`.
- Keyring and IR emitter: Biometric login at GDM does not unlock a password-locked keyring. Pair FastFace with a TPM2-backed `oo7` keyring, or enter your password once at boot. Some laptops also need [`linux-enable-ir-emitter`](https://github.com/EmixamPP/linux-enable-ir-emitter) to power the infrared LEDs.
- Model license: FastFace code uses the [MIT License](LICENSE). The download script fetches InsightFace `buffalo_sc` weights directly from InsightFace releases under their non-commercial research license.
