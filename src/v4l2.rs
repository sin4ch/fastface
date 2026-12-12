//! Zero-overhead raw Linux V4L2 MMAP capture with Frame-0 delivery,
//! stale-buffer draining, cancelable poll, and automatic USB IR recovery.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::RawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::ptr;
use std::slice;
use std::thread;
use std::time::{Duration, Instant};

// Linux x86_64 V4L2 ioctl request codes
const VIDIOC_G_FMT: libc::c_ulong = 0xC0D0_5604;
const VIDIOC_REQBUFS: libc::c_ulong = 0xC014_5608;
const VIDIOC_QUERYBUF: libc::c_ulong = 0xC058_5609;
const VIDIOC_QBUF: libc::c_ulong = 0xC058_560F;
const VIDIOC_DQBUF: libc::c_ulong = 0xC058_5611;
const VIDIOC_STREAMON: libc::c_ulong = 0x4004_5612;
const VIDIOC_STREAMOFF: libc::c_ulong = 0x4004_5613;

const V4L2_BUF_TYPE_VIDEO_CAPTURE: u32 = 1;
const V4L2_MEMORY_MMAP: u32 = 1;

const PIX_FMT_GREY: u32 = u32::from_le_bytes(*b"GREY");
const PIX_FMT_YUYV: u32 = u32::from_le_bytes(*b"YUYV");

const IR_EMITTER_PATHS: &[&str] = &[
    "/usr/local/bin/linux-enable-ir-emitter",
    "/usr/bin/linux-enable-ir-emitter",
];
const USBRESET_PATHS: &[&str] = &["/usr/bin/usbreset", "/usr/sbin/usbreset", "/sbin/usbreset"];

#[repr(C)]
#[derive(Copy, Clone)]
struct V4l2PixFormat {
    width: u32,
    height: u32,
    pixelformat: u32,
    field: u32,
    bytesperline: u32,
    sizeimage: u32,
    colorspace: u32,
    priv_: u32,
    flags: u32,
    enc: u32,
    quantization: u32,
    xfer_func: u32,
}

#[repr(C)]
union V4l2FormatFmt {
    pix: V4l2PixFormat,
    raw_data: [u8; 200],
}

#[repr(C)]
struct V4l2Format {
    type_: u32,
    pad: u32,
    fmt: V4l2FormatFmt,
}

#[repr(C)]
struct V4l2RequestBuffers {
    count: u32,
    type_: u32,
    memory: u32,
    capabilities: u32,
    flags: u8,
    reserved: [u8; 3],
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
struct V4l2Timecode {
    type_: u32,
    flags: u32,
    frames: u8,
    seconds: u8,
    minutes: u8,
    hours: u8,
    userbits: [u8; 4],
}

#[repr(C)]
#[derive(Copy, Clone)]
union V4l2BufferM {
    offset: u32,
    userptr: libc::c_ulong,
    planes: *mut libc::c_void,
    fd: i32,
}

#[repr(C)]
struct V4l2Buffer {
    index: u32,
    type_: u32,
    bytesused: u32,
    flags: u32,
    field: u32,
    tv_sec: libc::c_long,
    tv_usec: libc::c_long,
    timecode: V4l2Timecode,
    sequence: u32,
    memory: u32,
    m: V4l2BufferM,
    length: u32,
    reserved2: u32,
    request_fd: i32,
}

impl Default for V4l2Buffer {
    fn default() -> Self {
        Self {
            index: 0,
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            bytesused: 0,
            flags: 0,
            field: 0,
            tv_sec: 0,
            tv_usec: 0,
            timecode: V4l2Timecode::default(),
            sequence: 0,
            memory: V4L2_MEMORY_MMAP,
            m: V4l2BufferM { offset: 0 },
            length: 0,
            reserved2: 0,
            request_fd: 0,
        }
    }
}

struct MmapBuf {
    ptr: *mut libc::c_void,
    len: usize,
}

// Safety: Camera ownership is serialized behind a semaphore / moved to cleanup thread.
unsafe impl Send for MmapBuf {}

pub struct GrayFrame {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

pub enum ReadOutcome {
    Frame(GrayFrame),
    Cancelled,
    TimedOut,
    Retry,
}

pub struct RawV4l2Camera {
    fd: RawFd,
    bufs: Vec<MmapBuf>,
    streaming: bool,
    pub width: usize,
    pub height: usize,
    pub pixfmt: u32,
    bytesperline: usize,
}

fn xioctl<T>(fd: RawFd, req: libc::c_ulong, arg: *mut T) -> io::Result<()> {
    loop {
        let rc = unsafe { libc::ioctl(fd, req, arg) };
        if rc == 0 {
            return Ok(());
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

impl RawV4l2Camera {
    pub fn open(device_path: &str, buf_count: u32) -> io::Result<Self> {
        let cpath = CString::new(device_path)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid device path"))?;
        let fd = unsafe {
            libc::open(
                cpath.as_ptr(),
                libc::O_RDWR | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut cam = Self {
            fd,
            bufs: Vec::new(),
            streaming: false,
            width: 640,
            height: 360,
            pixfmt: PIX_FMT_GREY,
            bytesperline: 640,
        };

        let mut fmt = V4l2Format {
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            pad: 0,
            fmt: V4l2FormatFmt { raw_data: [0; 200] },
        };
        xioctl(fd, VIDIOC_G_FMT, &mut fmt)?;
        let pix = unsafe { fmt.fmt.pix };
        cam.width = if pix.width > 0 {
            pix.width as usize
        } else {
            640
        };
        cam.height = if pix.height > 0 {
            pix.height as usize
        } else {
            360
        };
        cam.pixfmt = pix.pixelformat;
        cam.bytesperline = if pix.bytesperline > 0 {
            pix.bytesperline as usize
        } else {
            cam.width
        };

        let mut req = V4l2RequestBuffers {
            count: buf_count,
            type_: V4L2_BUF_TYPE_VIDEO_CAPTURE,
            memory: V4L2_MEMORY_MMAP,
            capabilities: 0,
            flags: 0,
            reserved: [0; 3],
        };
        xioctl(fd, VIDIOC_REQBUFS, &mut req)?;
        if req.count < 1 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "VIDIOC_REQBUFS returned 0",
            ));
        }

        for i in 0..req.count {
            let mut b = V4l2Buffer {
                index: i,
                ..Default::default()
            };
            xioctl(fd, VIDIOC_QUERYBUF, &mut b)?;
            let offset = unsafe { b.m.offset } as libc::off_t;
            let len = b.length as usize;
            let p = unsafe {
                libc::mmap(
                    ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    fd,
                    offset,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            cam.bufs.push(MmapBuf { ptr: p, len });
            xioctl(fd, VIDIOC_QBUF, &mut b)?;
        }

        let mut btype: libc::c_int = V4L2_BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
        xioctl(fd, VIDIOC_STREAMON, &mut btype)?;
        cam.streaming = true;
        Ok(cam)
    }

    /// Wait for the freshest camera frame while watching `cancel_fd` for client hangup.
    pub fn read_latest_frame(
        &mut self,
        cancel_fd: Option<RawFd>,
        deadline: Instant,
    ) -> io::Result<ReadOutcome> {
        let now = Instant::now();
        if now >= deadline {
            return Ok(ReadOutcome::TimedOut);
        }
        let rem_ms = deadline
            .duration_since(now)
            .as_millis()
            .clamp(1, i32::MAX as u128) as i32;

        let mut fds = [
            libc::pollfd {
                fd: self.fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: cancel_fd.unwrap_or(-1),
                events: libc::POLLHUP | libc::POLLERR | libc::POLLIN,
                revents: 0,
            },
        ];
        let nfds: libc::nfds_t = if cancel_fd.is_some() { 2 } else { 1 };
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), nfds, rem_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(ReadOutcome::Retry);
            }
            return Err(err);
        }
        if rc == 0 {
            return Ok(ReadOutcome::TimedOut);
        }

        if nfds == 2 && fds[1].revents != 0 {
            if (fds[1].revents & (libc::POLLHUP | libc::POLLERR)) != 0 {
                return Ok(ReadOutcome::Cancelled);
            }
            if (fds[1].revents & libc::POLLIN) != 0 {
                let mut byte = 0u8;
                let prc = unsafe {
                    libc::recv(
                        fds[1].fd,
                        (&mut byte as *mut u8).cast::<libc::c_void>(),
                        1,
                        libc::MSG_PEEK | libc::MSG_DONTWAIT,
                    )
                };
                if prc == 0 {
                    return Ok(ReadOutcome::Cancelled);
                }
            }
        }

        if (fds[0].revents & libc::POLLIN) == 0 {
            return Ok(ReadOutcome::Retry);
        }

        // Drain all ready buffers to keep only the newest frame
        let mut last_idx: Option<u32> = None;
        let mut last_bytes: usize = 0;
        loop {
            let mut b = V4l2Buffer::default();
            match xioctl(self.fd, VIDIOC_DQBUF, &mut b) {
                Ok(()) => {
                    if let Some(prev) = last_idx {
                        let mut qb = V4l2Buffer {
                            index: prev,
                            ..Default::default()
                        };
                        let _ = xioctl(self.fd, VIDIOC_QBUF, &mut qb);
                    }
                    last_idx = Some(b.index);
                    last_bytes = b.bytesused as usize;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    if let Some(prev) = last_idx {
                        let mut qb = V4l2Buffer {
                            index: prev,
                            ..Default::default()
                        };
                        let _ = xioctl(self.fd, VIDIOC_QBUF, &mut qb);
                    }
                    return Err(e);
                }
            }
        }

        let Some(idx) = last_idx else {
            return Ok(ReadOutcome::Retry);
        };

        let frame = {
            let buf = &self.bufs[idx as usize];
            let n = last_bytes.min(buf.len);
            let raw = unsafe { slice::from_raw_parts(buf.ptr.cast::<u8>(), n) };
            self.decode_gray(raw)
        };

        let mut qb = V4l2Buffer {
            index: idx,
            ..Default::default()
        };
        let _ = xioctl(self.fd, VIDIOC_QBUF, &mut qb);

        match frame {
            Some(f) => Ok(ReadOutcome::Frame(f)),
            None => Ok(ReadOutcome::Retry),
        }
    }

    fn decode_gray(&self, raw: &[u8]) -> Option<GrayFrame> {
        let w = self.width;
        let h = self.height;
        if self.pixfmt == PIX_FMT_GREY {
            let bpl = self.bytesperline.max(w);
            if raw.len() < h * bpl {
                return None;
            }
            let mut data = Vec::with_capacity(w * h);
            if bpl == w {
                data.extend_from_slice(&raw[..w * h]);
            } else {
                for y in 0..h {
                    let row = &raw[y * bpl..y * bpl + w];
                    data.extend_from_slice(row);
                }
            }
            Some(GrayFrame {
                width: w,
                height: h,
                data,
            })
        } else if self.pixfmt == PIX_FMT_YUYV {
            // YUYV stores luminance Y at every even byte: Y0 U0 Y1 V0 ...
            if raw.len() < w * h * 2 {
                return None;
            }
            let mut data = Vec::with_capacity(w * h);
            for i in 0..(w * h) {
                data.push(raw[i * 2]);
            }
            Some(GrayFrame {
                width: w,
                height: h,
                data,
            })
        } else if raw.len() >= w * h {
            Some(GrayFrame {
                width: w,
                height: h,
                data: raw[..w * h].to_vec(),
            })
        } else {
            None
        }
    }
}

impl Drop for RawV4l2Camera {
    fn drop(&mut self) {
        if self.streaming && self.fd >= 0 {
            let mut btype: libc::c_int = V4L2_BUF_TYPE_VIDEO_CAPTURE as libc::c_int;
            let _ = xioctl(self.fd, VIDIOC_STREAMOFF, &mut btype);
            self.streaming = false;
        }
        for b in self.bufs.drain(..) {
            unsafe {
                libc::munmap(b.ptr, b.len);
            }
        }
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

fn find_usb_sysfs_dir(device_path: &str) -> Option<PathBuf> {
    let real = fs::canonicalize(device_path).ok()?;
    let dev_name = real.file_name()?.to_str()?;
    let mut cur = fs::canonicalize(format!("/sys/class/video4linux/{dev_name}/device")).ok()?;
    for _ in 0..6 {
        if cur.join("idVendor").is_file() && cur.join("idProduct").is_file() {
            return Some(cur);
        }
        cur = cur.parent()?.to_path_buf();
    }
    None
}

/// Resolve USB `vid:pid` for any `/dev/video*` or `/dev/v4l/by-path/*` device via sysfs.
pub fn find_usb_vid_pid(device_path: &str) -> Option<String> {
    let dir = find_usb_sysfs_dir(device_path)?;
    let vid = fs::read_to_string(dir.join("idVendor"))
        .ok()?
        .trim()
        .to_string();
    let pid = fs::read_to_string(dir.join("idProduct"))
        .ok()?
        .trim()
        .to_string();
    if !vid.is_empty() && !pid.is_empty() {
        Some(format!("{vid}:{pid}"))
    } else {
        None
    }
}

/// Read USB power runtime status (`active`, `suspended`, etc.) for a V4L2 camera via sysfs.
pub fn find_usb_runtime_status(device_path: &str) -> Option<String> {
    let dir = find_usb_sysfs_dir(device_path)?;
    let status = fs::read_to_string(dir.join("power/runtime_status"))
        .ok()?
        .trim()
        .to_string();
    if status.is_empty() {
        None
    } else {
        Some(status)
    }
}

fn first_existing(paths: &[&'static str]) -> Option<&'static str> {
    paths.iter().copied().find(|p| Path::new(p).exists())
}

/// Self-heal a latched-off USB IR camera via `usbreset` + `linux-enable-ir-emitter`.
pub fn recover_ir_camera(device_path: &str) -> bool {
    let Some(vid_pid) = find_usb_vid_pid(device_path) else {
        return false;
    };
    let Some(usbreset) = first_existing(USBRESET_PATHS) else {
        return false;
    };
    eprintln!(
        "[fastface] WARN: IR camera {device_path} ({vid_pid}) returned consecutive black frames; auto-resetting USB device"
    );
    let _ = Command::new(usbreset)
        .arg(&vid_pid)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    // Poll up to 1.5s for V4L2 device symlink to reappear
    for _ in 0..50 {
        if Path::new(device_path).exists() {
            break;
        }
        thread::sleep(Duration::from_millis(30));
    }
    if !Path::new(device_path).exists() {
        return false;
    }

    if let Some(ir_bin) = first_existing(IR_EMITTER_PATHS) {
        let _ = Command::new(ir_bin)
            .arg("run")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    true
}

/// Quick brightness summary (mean, max) sampled on every 4th row & col (~0.02 ms).
pub fn frame_brightness(frame: &GrayFrame) -> (f32, u8) {
    let mut sum: u64 = 0;
    let mut count: u64 = 0;
    let mut mx: u8 = 0;
    let w = frame.width;
    let h = frame.height;
    let mut y = 0;
    while y < h {
        let row = &frame.data[y * w..(y + 1) * w];
        let mut x = 0;
        while x < w {
            let v = row[x];
            sum += v as u64;
            if v > mx {
                mx = v;
            }
            count += 1;
            x += 4;
        }
        y += 4;
    }
    if count == 0 {
        (0.0, 0)
    } else {
        (sum as f32 / count as f32, mx)
    }
}
