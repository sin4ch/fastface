//! fastface CLI: enroll, list, remove, test, status, and multi-turn bench.

use clap::{Parser, Subcommand};
use fastface::config::DEFAULT_SOCKET_PATH;
use fastface::v4l2::find_usb_runtime_status;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "fastface",
    version,
    about = "Ultra-low-latency Linux facial authentication CLI"
)]
struct Cli {
    /// Path to fastfaced Unix socket
    #[arg(long, default_value = DEFAULT_SOCKET_PATH, global = true)]
    socket: String,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Enroll a new face angle (requires sudo when daemon runs as root)
    Enroll {
        /// Optional label (e.g. "default", "glasses", "tilted")
        #[arg(default_value = "default")]
        label: String,
        /// Target username (defaults to SUDO_USER or USER)
        #[arg(short, long)]
        user: Option<String>,
    },
    /// List enrolled face models for a user
    List {
        /// Target username (defaults to SUDO_USER or USER)
        #[arg(short, long)]
        user: Option<String>,
    },
    /// Remove an enrolled face model by ID
    Remove {
        /// Model ID from `fastface list`
        id: u32,
        /// Target username (defaults to SUDO_USER or USER)
        #[arg(short, long)]
        user: Option<String>,
    },
    /// Run a single live face recognition test
    Test {
        /// Target username (defaults to SUDO_USER or USER)
        #[arg(short, long)]
        user: Option<String>,
    },
    /// Show daemon status, RAM usage, TPM state, and loaded models
    Status,
    /// Run multi-turn warm & spaced (cold USB) latency benchmark
    Bench {
        /// Target username (defaults to SUDO_USER or USER)
        #[arg(short, long)]
        user: Option<String>,
        /// Number of benchmark turns
        #[arg(short = 'n', long)]
        runs: Option<usize>,
        /// Delay in seconds between turns (e.g. 0.5 for warm, 3.5 for USB autosuspend)
        #[arg(short = 'i', long)]
        interval: Option<f64>,
        /// Run spaced turns (default 4 turns, 3.5s apart to trigger USB autosuspend)
        #[arg(short = 's', long)]
        spaced: bool,
        /// Comma-separated custom delays between turns (e.g. "0.3,0.3,3.5,5")
        #[arg(long)]
        delays: Option<String>,
    },
}

fn default_user() -> String {
    std::env::var("SUDO_USER")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "root".to_string())
}

fn rpc(sock: &str, req: &str, timeout_sec: u64) -> Result<(String, f64), String> {
    let t0 = Instant::now();
    let mut s = UnixStream::connect(sock).map_err(|e| format!("connect {sock}: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(timeout_sec)));
    s.write_all(req.as_bytes())
        .map_err(|e| format!("write: {e}"))?;
    s.flush().map_err(|e| format!("flush: {e}"))?;
    let mut line = String::new();
    BufReader::new(&s)
        .read_line(&mut line)
        .map_err(|e| format!("read: {e}"))?;
    Ok((line.trim().to_string(), t0.elapsed().as_secs_f64() * 1000.0))
}

fn query_daemon_device_path(sock: &str) -> Option<String> {
    let (resp, _) = rpc(sock, "__STATUS__\n", 3).ok()?;
    let v: serde_json::Value = serde_json::from_str(&resp).ok()?;
    v.get("device_path")?.as_str().map(|s| s.to_string())
}

fn fmt_stats(vals: &mut [f64]) -> String {
    if vals.is_empty() {
        return "n/a".to_string();
    }
    vals.sort_by(f64::total_cmp);
    let min = vals[0];
    let max = vals[vals.len() - 1];
    let med = if vals.len() % 2 == 1 {
        vals[vals.len() / 2]
    } else {
        (vals[vals.len() / 2 - 1] + vals[vals.len() / 2]) * 0.5
    };
    let avg = vals.iter().sum::<f64>() / vals.len() as f64;
    format!("min={min:.0}ms  median={med:.0}ms  avg={avg:.0}ms  max={max:.0}ms")
}

fn main() {
    let cli = Cli::parse();
    let sock = std::env::var("FASTFACE_SOCKET").unwrap_or(cli.socket);
    if !Path::new(&sock).exists() {
        eprintln!("Error: daemon socket not found at {sock} (is fastface-daemon running?)");
        std::process::exit(2);
    }

    match cli.command {
        Commands::Status => match rpc(&sock, "__STATUS__\n", 5) {
            Ok((resp, ms)) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&resp) {
                    println!("{}", serde_json::to_string_pretty(&v).unwrap());
                    eprintln!("(replied in {ms:.2} ms)");
                } else {
                    println!("{resp}");
                }
            }
            Err(e) => {
                eprintln!("Error: {e}");
                std::process::exit(1);
            }
        },
        Commands::Enroll { label, user } => {
            let u = user.unwrap_or_else(default_user);
            println!("Enrolling face '{label}' for user '{u}' — please look at the camera...");
            match rpc(&sock, &format!("__ENROLL__\t{u}\t{label}\n"), 15) {
                Ok((resp, ms)) => {
                    println!("{resp} ({ms:.0} ms)");
                    if !resp.starts_with("OK") {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::List { user } => {
            let u = user.unwrap_or_else(default_user);
            match rpc(&sock, &format!("__LIST__\t{u}\n"), 5) {
                Ok((resp, _)) => {
                    if let Ok(arr) = serde_json::from_str::<Vec<serde_json::Value>>(&resp) {
                        if arr.is_empty() {
                            println!("No face models enrolled for '{u}'.");
                        } else {
                            println!("Enrolled face models for '{u}':");
                            for item in arr {
                                println!(
                                    "  id={}  label={}",
                                    item["id"],
                                    item["label"].as_str().unwrap_or("")
                                );
                            }
                        }
                    } else {
                        println!("{resp}");
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Remove { id, user } => {
            let u = user.unwrap_or_else(default_user);
            match rpc(&sock, &format!("__REMOVE__\t{u}\t{id}\n"), 10) {
                Ok((resp, _)) => {
                    println!("{resp}");
                    if !resp.starts_with("OK") {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Test { user } => {
            let u = user.unwrap_or_else(default_user);
            match rpc(&sock, &format!("{u}\ttest\n"), 15) {
                Ok((resp, ms)) => {
                    println!("fastface({u}): {resp} in {ms:.1} ms");
                    if resp != "OK" {
                        std::process::exit(1);
                    }
                }
                Err(e) => {
                    eprintln!("Error: {e}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Bench {
            user,
            runs,
            interval,
            spaced,
            delays,
        } => {
            let u = user.unwrap_or_else(default_user);
            let device_path = query_daemon_device_path(&sock);
            let schedule: Vec<(f64, String)> = if let Some(dstr) = delays {
                let mut v = vec![(0.0, "turn-1".to_string())];
                for tok in dstr.split(',').filter(|s| !s.trim().is_empty()) {
                    let d: f64 = tok.trim().parse().unwrap_or(0.5);
                    let kind = if d >= 2.5 { "spaced" } else { "warm" };
                    v.push((d, format!("{kind} +{d}s")));
                }
                v
            } else if spaced {
                let n = runs.unwrap_or(4);
                let gap = interval.unwrap_or(3.5);
                let mut v = vec![(0.0, "initial".to_string())];
                for _ in 1..n {
                    v.push((gap, format!("spaced +{gap}s")));
                }
                v
            } else if runs.is_some() || interval.is_some() {
                let n = runs.unwrap_or(5);
                let gap = interval.unwrap_or(0.5);
                let kind = if gap >= 2.5 { "spaced" } else { "warm" };
                let mut v = vec![(0.0, "initial".to_string())];
                for _ in 1..n {
                    v.push((gap, format!("{kind} +{gap}s")));
                }
                v
            } else {
                vec![
                    (0.0, "initial".to_string()),
                    (0.3, "warm +0.3s".to_string()),
                    (0.3, "warm +0.3s".to_string()),
                    (3.5, "spaced +3.5s".to_string()),
                    (3.5, "spaced +3.5s".to_string()),
                ]
            };

            let total = schedule.len();
            println!("fastface bench: user={u} turns={total} socket={sock}");
            let mut ok_all = Vec::new();
            let mut ok_warm = Vec::new();
            let mut ok_cold = Vec::new();
            let mut fails = 0usize;

            for (idx, (delay, label)) in schedule.iter().enumerate() {
                if *delay > 0.0 {
                    println!(
                        "  ... sleeping {delay}s before turn {}/{total} ...",
                        idx + 1
                    );
                    thread::sleep(Duration::from_secs_f64(*delay));
                }
                let usb = device_path
                    .as_deref()
                    .and_then(find_usb_runtime_status)
                    .unwrap_or_else(|| "?".to_string());
                match rpc(&sock, &format!("{u}\tbench\n"), 15) {
                    Ok((resp, ms)) => {
                        println!(
                            "  [{}/{total}] {:14} usb={:9} -> {:8} {:7.1} ms",
                            idx + 1,
                            label,
                            usb,
                            resp,
                            ms
                        );
                        if resp == "OK" {
                            ok_all.push(ms);
                            if usb == "suspended" {
                                ok_cold.push(ms);
                            } else {
                                ok_warm.push(ms);
                            }
                        } else {
                            fails += 1;
                        }
                    }
                    Err(e) => {
                        eprintln!("  [{}/{total}] ERROR: {e}", idx + 1);
                        std::process::exit(2);
                    }
                }
            }

            println!("\nSummary:");
            println!("  Success: {}/{total}", ok_all.len());
            if !ok_all.is_empty() {
                println!("  Overall: {}", fmt_stats(&mut ok_all));
            }
            if !ok_warm.is_empty() {
                let n = ok_warm.len();
                println!("  Warm:    {} (n={n})", fmt_stats(&mut ok_warm));
            }
            if !ok_cold.is_empty() {
                let n = ok_cold.len();
                println!("  Cold:    {} (n={n})", fmt_stats(&mut ok_cold));
            }
            if fails > 0 {
                std::process::exit(1);
            }
        }
    }
}
