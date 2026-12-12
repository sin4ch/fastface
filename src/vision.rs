//! Pure-Rust SCRFD-500M face detector + 2D Umeyama 5-point ArcFace alignment +
//! MobileFaceNet (w600k_mbf) embedding inference via ONNX Runtime.

use crate::v4l2::GrayFrame;
use ndarray::Array4;
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub const DET_MODEL_NAME: &str = "det_500m.onnx";
pub const REC_MODEL_NAME: &str = "w600k_mbf.onnx";

pub const DET_MODEL_SHA256: &str =
    "5e4447f50245bbd7966bd6c0fa52938c61474a04ec7def48753668a9d8b4ea3a";
pub const REC_MODEL_SHA256: &str =
    "9cc6e4a75f0e2bf0b1aed94578f144d15175f357bdc05e815e5c4a02b319eb4f";

const DET_SIZE: usize = 320;
const REC_SIZE: usize = 112;
const NMS_IOU_THRESHOLD: f32 = 0.4;

/// Standard InsightFace / ArcFace 112x112 5-point reference landmarks:
/// left eye, right eye, nose tip, left mouth corner, right mouth corner.
const ARCFACE_DST: [[f32; 2]; 5] = [
    [38.2946, 51.6963],
    [73.5318, 51.5014],
    [56.0252, 71.7366],
    [41.5493, 92.3655],
    [70.7299, 92.2041],
];

#[derive(Debug, Clone)]
pub struct FaceDetection {
    pub score: f32,
    pub bbox: [f32; 4],     // [x1, y1, x2, y2] in native frame coordinates
    pub kps: [[f32; 2]; 5], // 5 landmarks in native frame coordinates
}

pub struct VisionEngine {
    _env: Environment,
    detector: Session,
    recognizer: Session,
    det_buf: Array4<f32>,
    rec_buf: Array4<f32>,
}

fn verify_sha256(path: &Path, expected: &str) -> Result<(), String> {
    let mut f = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("read error {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let got = format!("{:x}", hasher.finalize());
    if got != expected {
        return Err(format!(
            "SHA-256 mismatch for {}: expected {expected}, got {got}",
            path.display()
        ));
    }
    Ok(())
}

impl VisionEngine {
    pub fn load(model_dir: &str, cpu_threads: usize) -> Result<Self, String> {
        let dir = Path::new(model_dir);
        let det_path = dir.join(DET_MODEL_NAME);
        let rec_path = dir.join(REC_MODEL_NAME);

        verify_sha256(&det_path, DET_MODEL_SHA256)?;
        verify_sha256(&rec_path, REC_MODEL_SHA256)?;

        let env = ort::init()
            .with_name("fastface")
            .with_telemetry(false)
            .build()
            .map_err(|e| format!("ort env init: {e}"))?;

        let threads = cpu_threads.max(1);
        let detector = Session::builder(&env)
            .map_err(|e| format!("ort det builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(|e| format!("ort det opt: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| format!("ort det threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| format!("ort det inter threads: {e}"))?
            .with_parallel_execution(false)
            .map_err(|e| format!("ort det seq: {e}"))?
            .commit_from_file(&det_path)
            .map_err(|e| format!("ort det load {}: {e}", det_path.display()))?;

        let recognizer = Session::builder(&env)
            .map_err(|e| format!("ort rec builder: {e}"))?
            .with_optimization_level(GraphOptimizationLevel::All)
            .map_err(|e| format!("ort rec opt: {e}"))?
            .with_intra_threads(threads)
            .map_err(|e| format!("ort rec threads: {e}"))?
            .with_inter_threads(1)
            .map_err(|e| format!("ort rec inter threads: {e}"))?
            .with_parallel_execution(false)
            .map_err(|e| format!("ort rec seq: {e}"))?
            .commit_from_file(&rec_path)
            .map_err(|e| format!("ort rec load {}: {e}", rec_path.display()))?;

        let mut engine = Self {
            _env: env,
            detector,
            recognizer,
            det_buf: Array4::<f32>::zeros((1, 3, DET_SIZE, DET_SIZE)),
            rec_buf: Array4::<f32>::zeros((1, 3, REC_SIZE, REC_SIZE)),
        };

        // Warm up both sessions once at boot so the first real unlock has zero JIT/allocator lag.
        engine.warmup()?;
        Ok(engine)
    }

    fn warmup(&mut self) -> Result<(), String> {
        let _ = self
            .detector
            .run(ort::inputs![ort::value::TensorRef::from_array_view(
                self.det_buf.view()
            )
            .map_err(|e| format!("det warmup view: {e}"))?])
            .map_err(|e| format!("det warmup run: {e}"))?;
        let _ = self
            .recognizer
            .run(ort::inputs![ort::value::TensorRef::from_array_view(
                self.rec_buf.view()
            )
            .map_err(|e| format!("rec warmup view: {e}"))?])
            .map_err(|e| format!("rec warmup run: {e}"))?;
        Ok(())
    }

    /// Detect faces on a grayscale frame using SCRFD-500M at 320x320.
    pub fn detect(
        &mut self,
        frame: &GrayFrame,
        conf_threshold: f32,
    ) -> Result<Vec<FaceDetection>, String> {
        let src_w = frame.width;
        let src_h = frame.height;
        if src_w == 0 || src_h == 0 {
            return Ok(Vec::new());
        }

        // Aspect-preserving letterbox into top-left of 320x320
        let scale = (DET_SIZE as f32 / src_w as f32).min(DET_SIZE as f32 / src_h as f32);
        let new_w = ((src_w as f32 * scale).round() as usize).clamp(1, DET_SIZE);
        let new_h = ((src_h as f32 * scale).round() as usize).clamp(1, DET_SIZE);

        let plane_len = DET_SIZE * DET_SIZE;
        let pad_val = (0.0f32 - 127.5) / 128.0;
        let data = self
            .det_buf
            .as_slice_mut()
            .ok_or_else(|| "det_buf not contiguous".to_string())?;

        // Fill plane 0 with bilinear-resized grayscale normalized to [-1, 1]
        data[..plane_len].fill(pad_val);

        if src_w == new_w * 2 && src_h == new_h * 2 {
            // Fast 2x2 box-filter path for 640x360 -> 320x180 (~0.05 ms!)
            for dy in 0..new_h {
                let sy0 = dy * 2 * src_w;
                let sy1 = sy0 + src_w;
                let dst_row = dy * DET_SIZE;
                for dx in 0..new_w {
                    let sx = dx * 2;
                    let avg = (frame.data[sy0 + sx] as u32
                        + frame.data[sy0 + sx + 1] as u32
                        + frame.data[sy1 + sx] as u32
                        + frame.data[sy1 + sx + 1] as u32) as f32
                        * 0.25;
                    data[dst_row + dx] = (avg - 127.5) / 128.0;
                }
            }
        } else {
            let inv_scale = 1.0 / scale;
            for dy in 0..new_h {
                let sy = ((dy as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, (src_h - 1) as f32);
                let y0 = sy.floor() as usize;
                let y1 = (y0 + 1).min(src_h - 1);
                let fy = sy - y0 as f32;
                let row0 = y0 * src_w;
                let row1 = y1 * src_w;
                let dst_row = dy * DET_SIZE;
                for dx in 0..new_w {
                    let sx = ((dx as f32 + 0.5) * inv_scale - 0.5).clamp(0.0, (src_w - 1) as f32);
                    let x0 = sx.floor() as usize;
                    let x1 = (x0 + 1).min(src_w - 1);
                    let fx = sx - x0 as f32;
                    let p00 = frame.data[row0 + x0] as f32;
                    let p10 = frame.data[row0 + x1] as f32;
                    let p01 = frame.data[row1 + x0] as f32;
                    let p11 = frame.data[row1 + x1] as f32;
                    let v = (p00 * (1.0 - fx) + p10 * fx) * (1.0 - fy)
                        + (p01 * (1.0 - fx) + p11 * fx) * fy;
                    data[dst_row + dx] = (v - 127.5) / 128.0;
                }
            }
        }

        // Duplicate plane 0 -> plane 1 & plane 2 (grayscale: R == G == B)
        data.copy_within(0..plane_len, plane_len);
        data.copy_within(0..plane_len, 2 * plane_len);

        let outputs = self
            .detector
            .run(ort::inputs![ort::value::TensorRef::from_array_view(
                self.det_buf.view()
            )
            .map_err(|e| format!("det input: {e}"))?])
            .map_err(|e| format!("det run: {e}"))?;

        if outputs.len() != 9 {
            return Err(format!("expected 9 SCRFD outputs, got {}", outputs.len()));
        }

        let strides = [8usize, 16, 32];
        let num_anchors = 2usize;
        let inv_scale = 1.0 / scale;
        let mut cands: Vec<FaceDetection> = Vec::new();

        for (i, &stride) in strides.iter().enumerate() {
            let gw = DET_SIZE / stride;
            let gh = DET_SIZE / stride;
            let (_, scores) = outputs[i]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("extract score: {e}"))?;
            let (_, bboxes) = outputs[i + 3]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("extract bbox: {e}"))?;
            let (_, kps_all) = outputs[i + 6]
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("extract kps: {e}"))?;

            let sf = stride as f32;
            for y in 0..gh {
                let ay = (y * stride) as f32;
                for x in 0..gw {
                    let ax = (x * stride) as f32;
                    for a in 0..num_anchors {
                        let idx = (y * gw + x) * num_anchors + a;
                        let score = scores[idx];
                        if score < conf_threshold {
                            continue;
                        }
                        let bi = idx * 4;
                        let x1 = (ax - bboxes[bi] * sf) * inv_scale;
                        let y1 = (ay - bboxes[bi + 1] * sf) * inv_scale;
                        let x2 = (ax + bboxes[bi + 2] * sf) * inv_scale;
                        let y2 = (ay + bboxes[bi + 3] * sf) * inv_scale;

                        let ki = idx * 10;
                        let mut kps = [[0.0f32; 2]; 5];
                        for k in 0..5 {
                            kps[k] = [
                                (ax + kps_all[ki + k * 2] * sf) * inv_scale,
                                (ay + kps_all[ki + k * 2 + 1] * sf) * inv_scale,
                            ];
                        }
                        cands.push(FaceDetection {
                            score,
                            bbox: [x1, y1, x2, y2],
                            kps,
                        });
                    }
                }
            }
        }
        drop(outputs);

        Ok(nms(cands, NMS_IOU_THRESHOLD))
    }

    /// Warp aligned 112x112 face via 2D Umeyama similarity transform and compute L2-normalized 512-D embedding.
    pub fn embed(&mut self, frame: &GrayFrame, kps: &[[f32; 2]; 5]) -> Result<Vec<f32>, String> {
        let (a, b, tx, ty) =
            umeyama_2d(kps, &ARCFACE_DST).ok_or_else(|| "degenerate face landmarks".to_string())?;
        let det = a * a + b * b;
        if det < 1e-8 {
            return Err("singular alignment transform".to_string());
        }
        let inv_det = 1.0 / det;

        let src_w = frame.width as i32;
        let src_h = frame.height as i32;
        let plane_len = REC_SIZE * REC_SIZE;
        let data = self
            .rec_buf
            .as_slice_mut()
            .ok_or_else(|| "rec_buf not contiguous".to_string())?;

        // Inverse-map every destination (u, v) in 112x112 to source (sx, sy) with bilinear interpolation
        for v in 0..REC_SIZE {
            let dv = v as f32 - ty;
            let dst_row = v * REC_SIZE;
            for u in 0..REC_SIZE {
                let du = u as f32 - tx;
                let sx = (a * du + b * dv) * inv_det;
                let sy = (-b * du + a * dv) * inv_det;

                let val = sample_bilinear_gray(frame, src_w, src_h, sx, sy);
                data[dst_row + u] = (val - 127.5) / 127.5;
            }
        }
        data.copy_within(0..plane_len, plane_len);
        data.copy_within(0..plane_len, 2 * plane_len);

        let outputs = self
            .recognizer
            .run(ort::inputs![ort::value::TensorRef::from_array_view(
                self.rec_buf.view()
            )
            .map_err(|e| format!("rec input: {e}"))?])
            .map_err(|e| format!("rec run: {e}"))?;

        let (_, raw_emb) = outputs[0]
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("extract emb: {e}"))?;

        let mut emb = raw_emb.to_vec();
        l2_normalize(&mut emb);
        Ok(emb)
    }
}

#[inline]
fn sample_bilinear_gray(frame: &GrayFrame, w: i32, h: i32, x: f32, y: f32) -> f32 {
    if x < -0.5 || y < -0.5 || x > (w as f32 - 0.5) || y > (h as f32 - 0.5) {
        return 0.0;
    }
    let cx = x.clamp(0.0, (w - 1) as f32);
    let cy = y.clamp(0.0, (h - 1) as f32);
    let x0 = cx.floor() as i32;
    let y0 = cy.floor() as i32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;

    let wu = w as usize;
    let r0 = y0 as usize * wu;
    let r1 = y1 as usize * wu;
    let p00 = frame.data[r0 + x0 as usize] as f32;
    let p10 = frame.data[r0 + x1 as usize] as f32;
    let p01 = frame.data[r1 + x0 as usize] as f32;
    let p11 = frame.data[r1 + x1 as usize] as f32;
    (p00 * (1.0 - fx) + p10 * fx) * (1.0 - fy) + (p01 * (1.0 - fx) + p11 * fx) * fy
}

/// Exact closed-form 2D similarity transform (no reflection):
///   u = a*x - b*y + tx
///   v = b*x + a*y + ty
fn umeyama_2d(src: &[[f32; 2]; 5], dst: &[[f32; 2]; 5]) -> Option<(f32, f32, f32, f32)> {
    let mut sx = 0.0f32;
    let mut sy = 0.0f32;
    let mut dx = 0.0f32;
    let mut dy = 0.0f32;
    for i in 0..5 {
        sx += src[i][0];
        sy += src[i][1];
        dx += dst[i][0];
        dy += dst[i][1];
    }
    sx *= 0.2;
    sy *= 0.2;
    dx *= 0.2;
    dy *= 0.2;

    let mut denom = 0.0f32;
    let mut num_a = 0.0f32;
    let mut num_b = 0.0f32;
    for i in 0..5 {
        let px = src[i][0] - sx;
        let py = src[i][1] - sy;
        let qx = dst[i][0] - dx;
        let qy = dst[i][1] - dy;
        denom += px * px + py * py;
        num_a += px * qx + py * qy;
        num_b += px * qy - py * qx;
    }
    if denom < 1e-6 || !denom.is_finite() {
        return None;
    }
    let a = num_a / denom;
    let b = num_b / denom;
    let tx = dx - (a * sx - b * sy);
    let ty = dy - (b * sx + a * sy);
    if !a.is_finite() || !b.is_finite() || !tx.is_finite() || !ty.is_finite() {
        return None;
    }
    Some((a, b, tx, ty))
}

pub fn l2_normalize(v: &mut [f32]) {
    let norm = v.iter().map(|&x| x * x).sum::<f32>().sqrt();
    if norm > 1e-12 {
        let inv = 1.0 / norm;
        for x in v.iter_mut() {
            *x *= inv;
        }
    }
}

#[inline]
pub fn cosine_similarity(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b.iter()).map(|(&x, &y)| x * y).sum()
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    let area_a = (a[2] - a[0]).max(0.0) * (a[3] - a[1]).max(0.0);
    let area_b = (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0);
    let union = area_a + area_b - inter;
    if union <= 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn nms(mut dets: Vec<FaceDetection>, iou_thresh: f32) -> Vec<FaceDetection> {
    dets.sort_by(|a, b| b.score.total_cmp(&a.score));
    let mut keep: Vec<FaceDetection> = Vec::new();
    for d in dets {
        if keep.iter().all(|k| iou(&k.bbox, &d.bbox) <= iou_thresh) {
            keep.push(d);
        }
    }
    keep
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn umeyama_recovers_exact_similarity_transform() {
        // Apply a known scale=2.0, 90-degree rotation (a=0, b=2), translation (15, -7)
        let a_true = 0.0f32;
        let b_true = 2.0f32;
        let tx_true = 15.0f32;
        let ty_true = -7.0f32;
        let mut dst = [[0.0f32; 2]; 5];
        for i in 0..5 {
            let [x, y] = ARCFACE_DST[i];
            dst[i] = [
                a_true * x - b_true * y + tx_true,
                b_true * x + a_true * y + ty_true,
            ];
        }
        let (a, b, tx, ty) = umeyama_2d(&ARCFACE_DST, &dst).expect("non-degenerate");
        assert!((a - a_true).abs() < 1e-3);
        assert!((b - b_true).abs() < 1e-3);
        assert!((tx - tx_true).abs() < 1e-2);
        assert!((ty - ty_true).abs() < 1e-2);
    }

    #[test]
    fn cosine_and_l2_normalize_work() {
        let mut a = vec![3.0f32, 4.0];
        let mut b = vec![6.0f32, 8.0];
        l2_normalize(&mut a);
        l2_normalize(&mut b);
        assert!((cosine_similarity(&a, &b) - 1.0).abs() < 1e-6);
        let c = vec![-a[1], a[0]];
        assert!(cosine_similarity(&a, &c).abs() < 1e-6);
    }

    #[test]
    fn nms_suppresses_overlapping_lower_score_box() {
        let mk = |score, bbox| FaceDetection {
            score,
            bbox,
            kps: [[0.0; 2]; 5],
        };
        let dets = vec![
            mk(0.70, [10.0, 10.0, 110.0, 110.0]),
            mk(0.95, [12.0, 12.0, 112.0, 112.0]),
            mk(0.85, [200.0, 200.0, 280.0, 280.0]),
        ];
        let kept = nms(dets, 0.4);
        assert_eq!(kept.len(), 2);
        assert!((kept[0].score - 0.95).abs() < 1e-6);
        assert!((kept[1].score - 0.85).abs() < 1e-6);
    }
}
