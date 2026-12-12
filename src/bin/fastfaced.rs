//! fastfaced v2: Ultra-low-latency Rust resident face authentication daemon.
//!
//! - Pre-loaded ONNX Runtime SCRFD-500M (320x320) + ArcFace MobileFaceNet (112x112)
//! - Direct raw Linux V4L2 MMAP Frame-0 capture (zero OpenCV / GStreamer / D-Bus)
//! - Root-only TPM2-sealed face templates via `systemd-creds`
//! - Automatic USB IR camera self-healing (`usbreset` + `linux-enable-ir-emitter`)
//! - Async camera teardown after sending `OK\n` to PAM
//! - Unlimited retries (no lockout)

use fastface::config::{is_lid_closed, CachedConfig, DEFAULT_CONFIG_PATH, DEFAULT_SOCKET_PATH};
use fastface::store::TemplateStore;
use fastface::v4l2::{frame_brightness, recover_ir_camera, RawV4l2Camera, ReadOutcome};
use fastface::vision::{cosine_similarity, l2_normalize, VisionEngine};
use std::collections::VecDeque;
use std::ffi::CString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::linux::net::SocketAddrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{SocketAddr, UnixDatagram, UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

struct CameraSemaphore {
    busy: Mutex<bool>,
    cv: Condvar,
}

impl CameraSemaphore {
    fn new() -> Self {
        Self {
            busy: Mutex::new(false),
            cv: Condvar::new(),
        }
    }

    fn acquire_timeout(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut guard = self.busy.lock().unwrap();
        while *guard {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (g, res) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
            if res.timed_out() && *guard {
                return false;
            }
        }
        *guard = true;
        true
    }

    fn release(&self) {
        let mut guard = self.busy.lock().unwrap();
        *guard = false;
        self.cv.notify_one();
    }
}

struct DaemonState {
    config: Mutex<CachedConfig>,
    vision: Mutex<VisionEngine>,
    store: Mutex<TemplateStore>,
    cam_sem: Arc<CameraSemaphore>,
    last_usb_reset: Mutex<Option<Instant>>,
    started_at: Instant,
}

fn get_peer_uid(stream: &UnixStream) -> Option<u32> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: u32::MAX,
        gid: u32::MAX,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut cred as *mut libc::ucred).cast::<libc::c_void>(),
            &mut len,
        )
    };
    if rc == 0 {
        Some(cred.uid)
    } else {
        None
    }
}

fn lookup_uid(username: &str) -> Option<u32> {
    let cname = CString::new(username).ok()?;
    let pw = unsafe { libc::getpwnam(cname.as_ptr()) };
    if pw.is_null() {
        None
    } else {
        Some(unsafe { (*pw).pw_uid })
    }
}

fn read_rss_kb() -> u64 {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Ok(kb) = tok.parse::<u64>() {
                        return kb;
                    }
                }
            }
        }
    }
    0
}

fn notify_systemd_ready() {
    let Ok(addr) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if addr.is_empty() {
        return;
    }
    if let Ok(sock) = UnixDatagram::unbound() {
        if let Some(stripped) = addr.strip_prefix('@') {
            if let Ok(saddr) = SocketAddr::from_abstract_name(stripped.as_bytes()) {
                let _ = sock.send_to_addr(b"READY=1", &saddr);
            }
        } else {
            let _ = sock.send_to(b"READY=1", Path::new(&addr));
        }
    }
}

fn send_line(stream: &mut UnixStream, msg: &str) {
    let _ = stream.write_all(msg.as_bytes());
    let _ = stream.flush();
}

fn handle_auth(state: &Arc<DaemonState>, username: &str, service: &str, stream: &mut UnixStream) {
    let t_start = Instant::now();

    let cfg = {
        let mut c = state.config.lock().unwrap();
        c.reload();
        c.cfg.clone()
    };

    if cfg.disabled {
        send_line(stream, "SKIP disabled\n");
        return;
    }

    if cfg.abort_if_lid_closed && is_lid_closed() {
        send_line(stream, "SKIP lid_closed\n");
        return;
    }

    let enrolled = {
        let mut store = state.store.lock().unwrap();
        store.set_dir(&cfg.store_dir);
        match store.get(username) {
            Some(entries) => entries.to_vec(),
            None => {
                send_line(stream, "NO_MODEL\n");
                return;
            }
        }
    };

    if !Path::new(&cfg.device_path).exists() {
        send_line(stream, "ERR no_device\n");
        return;
    }

    let timeout = Duration::from_secs_f64(cfg.timeout_sec.clamp(0.5, 30.0));
    if !state
        .cam_sem
        .acquire_timeout(timeout.min(Duration::from_secs(2)))
    {
        send_line(stream, "ERR busy\n");
        return;
    }

    let mut cam = match RawV4l2Camera::open(&cfg.device_path, 2) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("[fastface] WARN: camera open failed for {username}/{service}: {e}");
            state.cam_sem.release();
            send_line(stream, "ERR camera\n");
            return;
        }
    };
    let cam_on_ms = t_start.elapsed().as_secs_f64() * 1000.0;

    let mut deadline = Instant::now() + timeout;
    let cancel_fd = Some(stream.as_raw_fd());
    let mut frames: u32 = 0;
    let mut lit_frames: u32 = 0;
    let mut consec_black: u32 = 0;
    let mut did_recover = false;
    let mut recent_means: VecDeque<f32> = VecDeque::with_capacity(4);
    let mut best_sim: f32 = -1.0;

    while Instant::now() < deadline {
        match cam.read_latest_frame(cancel_fd, deadline) {
            Ok(ReadOutcome::Cancelled) => {
                drop(cam);
                state.cam_sem.release();
                eprintln!(
                    "[fastface] CANCELLED user={username} svc={service} frames={frames} total={:.0}ms",
                    t_start.elapsed().as_secs_f64() * 1000.0
                );
                return;
            }
            Ok(ReadOutcome::TimedOut) => break,
            Ok(ReadOutcome::Retry) => continue,
            Err(e) => {
                drop(cam);
                state.cam_sem.release();
                eprintln!("[fastface] WARN: camera read error: {e}");
                send_line(stream, "ERR camera\n");
                return;
            }
            Ok(ReadOutcome::Frame(frame)) => {
                frames += 1;
                let (mean_val, max_val) = frame_brightness(&frame);

                if max_val < 20 && mean_val < 2.0 {
                    consec_black += 1;
                    if cfg.auto_recover_ir && lit_frames == 0 && consec_black >= 6 && !did_recover {
                        let can_reset = {
                            let mut last = state.last_usb_reset.lock().unwrap();
                            let ok = last
                                .map(|t| t.elapsed() > Duration::from_secs(60))
                                .unwrap_or(true);
                            if ok {
                                *last = Some(Instant::now());
                            }
                            ok
                        };
                        if can_reset {
                            did_recover = true;
                            drop(cam);
                            if recover_ir_camera(&cfg.device_path) {
                                match RawV4l2Camera::open(&cfg.device_path, 2) {
                                    Ok(new_cam) => {
                                        cam = new_cam;
                                        frames = 0;
                                        consec_black = 0;
                                        recent_means.clear();
                                        let ext = Instant::now()
                                            + timeout.min(Duration::from_secs_f64(2.5));
                                        if ext > deadline {
                                            deadline = ext;
                                        }
                                        continue;
                                    }
                                    Err(e) => {
                                        eprintln!("[fastface] WARN: camera reopen after reset failed: {e}");
                                        state.cam_sem.release();
                                        send_line(stream, "ERR camera\n");
                                        return;
                                    }
                                }
                            } else {
                                state.cam_sem.release();
                                send_line(stream, "ERR camera\n");
                                return;
                            }
                        }
                    }
                    continue;
                }
                consec_black = 0;

                // 4-frame sliding brightness window to skip IR-OFF alternating strobe frames
                let prev_peak = recent_means.iter().copied().fold(0.0f32, f32::max);
                if recent_means.len() == 4 {
                    recent_means.pop_front();
                }
                recent_means.push_back(mean_val);

                if frames > 1 && prev_peak > 15.0 && mean_val < 0.72 * prev_peak {
                    continue;
                }

                lit_frames += 1;

                let mut vision = state.vision.lock().unwrap();
                let dets = match vision.detect(&frame, cfg.det_confidence) {
                    Ok(d) => d,
                    Err(e) => {
                        eprintln!("[fastface] WARN: detect error: {e}");
                        continue;
                    }
                };
                if dets.is_empty() {
                    continue;
                }

                for det in &dets {
                    let emb = match vision.embed(&frame, &det.kps) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    let mut top_sim = -1.0f32;
                    let mut top_label = "";
                    for entry in &enrolled {
                        if entry.embedding.len() == emb.len() {
                            let s = cosine_similarity(&entry.embedding, &emb);
                            if s > top_sim {
                                top_sim = s;
                                top_label = &entry.label;
                            }
                        }
                    }
                    if top_sim > best_sim {
                        best_sim = top_sim;
                    }

                    if top_sim >= cfg.threshold {
                        let total_ms = t_start.elapsed().as_secs_f64() * 1000.0;
                        // Reply OK immediately so PAM unlocks BEFORE camera teardown!
                        send_line(stream, "OK\n");
                        drop(vision);

                        let sem = Arc::clone(&state.cam_sem);
                        thread::spawn(move || {
                            drop(cam);
                            sem.release();
                        });

                        eprintln!(
                            "[fastface] MATCH user={username} svc={service} model={top_label} sim={top_sim:.4} det={:.3} frames={frames} lit={lit_frames} cam_on={cam_on_ms:.0}ms total={total_ms:.0}ms",
                            det.score
                        );
                        return;
                    }
                }
            }
        }
    }

    drop(cam);
    state.cam_sem.release();
    send_line(stream, "TIMEOUT\n");
    eprintln!(
        "[fastface] TIMEOUT user={username} svc={service} frames={frames} lit={lit_frames} best_sim={best_sim:.4} total={:.0}ms",
        t_start.elapsed().as_secs_f64() * 1000.0
    );
}

fn handle_enroll(state: &Arc<DaemonState>, username: &str, label: &str, stream: &mut UnixStream) {
    let cfg = {
        let mut c = state.config.lock().unwrap();
        c.reload();
        c.cfg.clone()
    };

    if !Path::new(&cfg.device_path).exists() {
        send_line(stream, "ERR no_device\n");
        return;
    }

    if !state.cam_sem.acquire_timeout(Duration::from_secs(3)) {
        send_line(stream, "ERR busy\n");
        return;
    }

    let res = (|| -> Result<String, String> {
        let mut cam =
            RawV4l2Camera::open(&cfg.device_path, 2).map_err(|e| format!("camera open: {e}"))?;
        let deadline = Instant::now() + Duration::from_secs(6);
        let target_samples = 5usize;
        let mut samples: Vec<Vec<f32>> = Vec::with_capacity(target_samples);
        let mut recent_means: VecDeque<f32> = VecDeque::with_capacity(4);
        let mut frames = 0u32;

        while Instant::now() < deadline && samples.len() < target_samples {
            match cam.read_latest_frame(None, deadline) {
                Ok(ReadOutcome::Frame(frame)) => {
                    frames += 1;
                    let (mean_val, max_val) = frame_brightness(&frame);
                    if max_val < 20 && mean_val < 2.0 {
                        continue;
                    }
                    let prev_peak = recent_means.iter().copied().fold(0.0f32, f32::max);
                    if recent_means.len() == 4 {
                        recent_means.pop_front();
                    }
                    recent_means.push_back(mean_val);
                    if frames > 1 && prev_peak > 15.0 && mean_val < 0.72 * prev_peak {
                        continue;
                    }

                    let mut vision = state.vision.lock().unwrap();
                    let dets = vision.detect(&frame, 0.60)?;
                    if dets.len() != 1 {
                        continue;
                    }
                    let emb = vision.embed(&frame, &dets[0].kps)?;
                    samples.push(emb);
                }
                Ok(ReadOutcome::TimedOut) => break,
                Ok(ReadOutcome::Cancelled) => return Err("cancelled".to_string()),
                Ok(ReadOutcome::Retry) => continue,
                Err(e) => return Err(format!("camera read: {e}")),
            }
        }
        drop(cam);

        if samples.is_empty() {
            return Err("no clear single face detected during enroll".to_string());
        }

        // Average all captured unit embeddings and L2-normalize into a crisp centroid
        let dim = samples[0].len();
        let mut avg = vec![0.0f32; dim];
        for s in &samples {
            for i in 0..dim {
                avg[i] += s[i];
            }
        }
        l2_normalize(&mut avg);

        let mut store = state.store.lock().unwrap();
        store.set_dir(&cfg.store_dir);
        let entry = store.add_embedding(username, label, avg)?;
        Ok(format!(
            "OK id={} label={} samples={} tpm={}\n",
            entry.id,
            entry.label,
            samples.len(),
            store.is_tpm_enabled()
        ))
    })();

    state.cam_sem.release();
    match res {
        Ok(line) => send_line(stream, &line),
        Err(e) => send_line(stream, &format!("ERR {e}\n")),
    }
}

fn handle_client(mut stream: UnixStream, state: Arc<DaemonState>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let peer_uid = match get_peer_uid(&stream) {
        Some(u) => u,
        None => {
            send_line(&mut stream, "ERR peercred\n");
            return;
        }
    };

    let line = {
        let mut reader = BufReader::new(&stream);
        let mut buf = String::new();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(_) => buf.trim_end_matches(&['\r', '\n'][..]).to_string(),
        }
    };
    let _ = stream.set_read_timeout(None);

    if line.is_empty() || line.len() > 256 {
        send_line(&mut stream, "ERR bad_request\n");
        return;
    }

    let parts: Vec<&str> = line.split('\t').collect();
    let cmd = parts[0].trim();
    let daemon_uid = unsafe { libc::geteuid() };

    match cmd {
        "__PING__" => {
            send_line(&mut stream, "PONG\n");
        }
        "__STATUS__" => {
            let cfg = {
                let mut c = state.config.lock().unwrap();
                c.reload();
                c.cfg.clone()
            };
            let (tpm, users) = {
                let store = state.store.lock().unwrap();
                (store.is_tpm_enabled(), store.loaded_user_summary())
            };
            let status = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "engine": "rust-onnx-scrfd500m-mbf",
                "uptime_sec": state.started_at.elapsed().as_secs(),
                "rss_kb": read_rss_kb(),
                "tpm_sealed": tpm,
                "device_path": cfg.device_path,
                "threshold": cfg.threshold,
                "timeout_sec": cfg.timeout_sec,
                "cpu_threads": cfg.cpu_threads,
                "disabled": cfg.disabled,
                "auto_recover_ir": cfg.auto_recover_ir,
                "lockout": false,
                "users": users,
            });
            send_line(&mut stream, &format!("{status}\n"));
        }
        "__ENROLL__" => {
            let user = parts.get(1).copied().unwrap_or("").trim();
            let label = parts.get(2).copied().unwrap_or("default").trim();
            let allowed = peer_uid == 0 || (daemon_uid != 0 && peer_uid == daemon_uid);
            if !allowed {
                send_line(&mut stream, "ERR root_required\n");
                return;
            }
            handle_enroll(&state, user, label, &mut stream);
        }
        "__LIST__" => {
            let user = parts.get(1).copied().unwrap_or("").trim();
            let allowed = peer_uid == 0 || lookup_uid(user) == Some(peer_uid);
            if !allowed {
                send_line(&mut stream, "ERR denied\n");
                return;
            }
            let list = {
                let mut store = state.store.lock().unwrap();
                match store.get(user) {
                    Some(entries) => entries
                        .iter()
                        .map(|e| serde_json::json!({"id": e.id, "label": e.label, "created_at": e.created_at}))
                        .collect::<Vec<_>>(),
                    None => Vec::new(),
                }
            };
            send_line(
                &mut stream,
                &format!("{}\n", serde_json::Value::Array(list)),
            );
        }
        "__REMOVE__" => {
            let user = parts.get(1).copied().unwrap_or("").trim();
            let id_str = parts.get(2).copied().unwrap_or("").trim();
            let allowed = peer_uid == 0 || (daemon_uid != 0 && peer_uid == daemon_uid);
            if !allowed {
                send_line(&mut stream, "ERR root_required\n");
                return;
            }
            let Ok(id) = id_str.parse::<u32>() else {
                send_line(&mut stream, "ERR bad_id\n");
                return;
            };
            let mut store = state.store.lock().unwrap();
            match store.remove_entry(user, id) {
                Ok(true) => send_line(&mut stream, "OK\n"),
                Ok(false) => send_line(&mut stream, "ERR not_found\n"),
                Err(e) => send_line(&mut stream, &format!("ERR {e}\n")),
            }
        }
        username => {
            let service = parts.get(1).copied().unwrap_or("unknown").trim();
            if peer_uid != 0 {
                match lookup_uid(username) {
                    Some(target_uid) if target_uid == peer_uid => {}
                    Some(_) => {
                        eprintln!(
                            "[fastface] WARN: denied auth from uid={peer_uid} for user={username}"
                        );
                        send_line(&mut stream, "ERR denied\n");
                        return;
                    }
                    None => {
                        send_line(&mut stream, "NO_MODEL\n");
                        return;
                    }
                }
            }
            handle_auth(&state, username, service, &mut stream);
        }
    }
}

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn main() {
    let t0 = Instant::now();
    let cfg_path =
        std::env::var("FASTFACE_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG_PATH.to_string());
    let sock_path =
        std::env::var("FASTFACE_SOCKET").unwrap_or_else(|_| DEFAULT_SOCKET_PATH.to_string());

    let cached_cfg = CachedConfig::load(&cfg_path);
    let cfg = cached_cfg.cfg.clone();

    eprintln!(
        "[fastface] fastfaced v{} starting (models={}, store={}, threads={}, threshold={:.2})",
        env!("CARGO_PKG_VERSION"),
        cfg.model_dir,
        cfg.store_dir,
        cfg.cpu_threads,
        cfg.threshold
    );

    let vision = VisionEngine::load(&cfg.model_dir, cfg.cpu_threads).unwrap_or_else(|e| {
        eprintln!("[fastface] FATAL: failed to initialize ONNX models: {e}");
        std::process::exit(1);
    });

    let mut store = TemplateStore::new(&cfg.store_dir);
    store.preload_all();

    if let Some(parent) = Path::new(&sock_path).parent() {
        let _ = fs::create_dir_all(parent);
    }
    let _ = fs::remove_file(&sock_path);

    let listener = UnixListener::bind(&sock_path).unwrap_or_else(|e| {
        eprintln!("[fastface] FATAL: bind {sock_path}: {e}");
        std::process::exit(1);
    });
    let _ = fs::set_permissions(&sock_path, fs::Permissions::from_mode(0o666));
    listener
        .set_nonblocking(true)
        .expect("set_nonblocking on listener");

    unsafe {
        libc::signal(libc::SIGTERM, on_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, on_signal as *const () as libc::sighandler_t);
    }

    let state = Arc::new(DaemonState {
        config: Mutex::new(cached_cfg),
        vision: Mutex::new(vision),
        store: Mutex::new(store),
        cam_sem: Arc::new(CameraSemaphore::new()),
        last_usb_reset: Mutex::new(None),
        started_at: Instant::now(),
    });

    eprintln!(
        "[fastface] Engine ready in {:.0} ms (RSS {:.1} MB), listening on {sock_path}",
        t0.elapsed().as_secs_f64() * 1000.0,
        read_rss_kb() as f64 / 1024.0
    );
    notify_systemd_ready();

    let lfd = listener.as_raw_fd();
    while !STOP.load(Ordering::SeqCst) {
        let mut pfd = libc::pollfd {
            fd: lfd,
            events: libc::POLLIN,
            revents: 0,
        };
        let rc = unsafe { libc::poll(&mut pfd, 1, 250) };
        if rc <= 0 {
            continue;
        }
        loop {
            match listener.accept() {
                Ok((stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let st = Arc::clone(&state);
                    thread::spawn(move || handle_client(stream, st));
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
    }

    let _ = fs::remove_file(&sock_path);
    eprintln!("[fastface] Shutting down.");
}
