use std::path::Path;
use std::sync::Mutex;

use anyhow::{anyhow, bail, Context, Result};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;

use crate::imageutil::{warp_crop, Img};

mod det;

use crate::imageutil::resize_norm_rec;
pub use det::{db_post_process, filter_boxes};

#[derive(Clone, Debug)]
pub struct OcrLine {
    pub text: String,
    pub score: f32,
    pub bx: [f32; 4],
}

/// PP-OCR det + rec（onnxruntime），复用 umiocr-http-rs 的后处理实现。
pub struct OcrEngine {
    det: Mutex<Session>,
    rec: Mutex<Session>,
    chars: Vec<String>,
}

impl OcrEngine {
    pub fn new(dir: &Path, env: &Environment, threads: usize) -> Result<Self> {
        let det = load_session(&dir.join("det.onnx"), env, threads).context("加载 OCR det")?;
        let rec = load_session(&dir.join("rec.onnx"), env, threads).context("加载 OCR rec")?;
        let chars = load_dict(&dir.join("keys.txt"))?;
        Ok(Self { det: Mutex::new(det), rec: Mutex::new(rec), chars })
    }

    /// 识别整张图，返回文本行（框已还原到输入图坐标）。
    pub fn recognize(&self, img: &Img, max_side: i64) -> Vec<OcrLine> {
        match self.recognize_inner(img, max_side) {
            Ok(v) => v,
            Err(e) => {
                tracing_log(&format!("[OCR] 识别失败: {e:#}"));
                Vec::new()
            }
        }
    }

    fn recognize_inner(&self, img: &Img, max_side: i64) -> Result<Vec<OcrLine>> {
        let (work, ratio_h, ratio_w) = preprocess(img, max_side);
        let h = ((work.h as f64 / 32.0).round() as usize * 32).max(32);
        let w = ((work.w as f64 / 32.0).round() as usize * 32).max(32);
        let resized = work.resize_bilinear(w, h);
        let chw = to_chw(&resized);

        let (values, dims) = {
            let mut det = self.det.lock().unwrap_or_else(|e| e.into_inner());
            run_single(&mut det, chw, [1, 3, h, w])?
        };
        if dims.len() < 2 {
            bail!("det 输出维度异常 {dims:?}");
        }
        let ph = dims[dims.len() - 2];
        let pw = dims[dims.len() - 1];
        if ph == 0 || pw == 0 {
            return Ok(Vec::new());
        }
        let boxes = db_post_process(&values, ph, pw, work.w, work.h);
        let boxes = filter_boxes(boxes, work.w, work.h);

        let mut out = Vec::with_capacity(boxes.len());
        for quad in boxes {
            let crop = warp_crop(&work, &quad);
            let (text, score) = {
                let mut rec = self.rec.lock().unwrap_or_else(|e| e.into_inner());
                run_rec(&mut rec, &self.chars, &crop)?
            };
            if text.is_empty() || score < 0.5 {
                continue;
            }
            let mut minx = f32::MAX;
            let mut miny = f32::MAX;
            let mut maxx = f32::MIN;
            let mut maxy = f32::MIN;
            for p in quad.iter() {
                let x = (p[0] * ratio_w).clamp(0.0, img.w as f64) as f32;
                let y = (p[1] * ratio_h).clamp(0.0, img.h as f64) as f32;
                minx = minx.min(x);
                miny = miny.min(y);
                maxx = maxx.max(x);
                maxy = maxy.max(y);
            }
            out.push(OcrLine { text, score, bx: [minx, miny, maxx, maxy] });
        }
        Ok(out)
    }
}

fn tracing_log(msg: &str) {
    eprintln!("{msg}");
}

fn load_session(path: &Path, env: &Environment, threads: usize) -> Result<Session> {
    let builder = Session::builder(env).map_err(|e| anyhow!("{e}"))?;
    let mut builder = builder
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(|e| anyhow!("{e}"))?;
    builder = builder.with_intra_threads(threads.max(1)).map_err(|e| anyhow!("{e}"))?;
    builder
        .commit_from_file(path)
        .map_err(|e| anyhow!("{e}"))
        .with_context(|| format!("加载模型 {}", path.display()))
}

fn load_dict(path: &Path) -> Result<Vec<String>> {
    let data = std::fs::read_to_string(path).with_context(|| format!("读取字典 {}", path.display()))?;
    let data = data.replace("\r\n", "\n");
    let mut lines: Vec<&str> = data.split('\n').collect();
    while matches!(lines.last(), Some(&"")) {
        lines.pop();
    }
    let mut chars = Vec::with_capacity(lines.len() + 2);
    chars.push("blank".to_string());
    chars.extend(lines.iter().map(|s| (*s).to_string()));
    chars.push(" ".to_string());
    Ok(chars)
}

fn preprocess(img: &Img, max_side_len: i64) -> (Img, f64, f64) {
    let (h, w) = (img.h, img.w);
    if max_side_len > 0 && h.max(w) as i64 > max_side_len {
        let ratio = max_side_len as f64 / h.max(w) as f64;
        let rh = (((h as f64 * ratio / 32.0).round() * 32.0) as usize).max(32);
        let rw = (((w as f64 * ratio / 32.0).round() * 32.0) as usize).max(32);
        (img.resize_bilinear(rw, rh), h as f64 / rh as f64, w as f64 / rw as f64)
    } else {
        (img.clone(), 1.0, 1.0)
    }
}

/// det 输入：NCHW，(v/255-0.5)/0.5。
fn to_chw(img: &Img) -> Vec<f32> {
    let plane = img.w * img.h;
    let mut out = vec![0f32; 3 * plane];
    for c in 0..3 {
        let base = c * plane;
        for y in 0..img.h {
            for x in 0..img.w {
                out[base + y * img.w + x] =
                    ((img.data[(y * img.w + x) * 3 + c] as f32 / 255.0) - 0.5) / 0.5;
            }
        }
    }
    out
}

fn run_single(session: &mut Session, data: Vec<f32>, shape: [usize; 4]) -> Result<(Vec<f32>, Vec<usize>)> {    let tensor = Tensor::from_array((shape, data)).map_err(|e| anyhow!("创建输入张量失败: {e}"))?;
    let outputs = session.run(ort::inputs![tensor]).map_err(|e| anyhow!("推理失败: {e}"))?;
    let (out_shape, values) = outputs[0]
        .try_extract_tensor::<f32>()
        .map_err(|e| anyhow!("提取输出失败: {e}"))?;
    let dims: Vec<usize> = out_shape.iter().map(|&d| d as usize).collect();
    Ok((values.to_vec(), dims))
}

fn ctc_decode(preds: &[f32], t: usize, c: usize, chars: &[String]) -> (String, f32) {
    let mut text = String::new();
    let mut sum = 0.0;
    let mut cnt = 0usize;
    let mut last: i64 = -1;
    for step in 0..t {
        let base = step * c;
        if base + c > preds.len() {
            break;
        }
        let mut best = f32::NEG_INFINITY;
        let mut best_idx = 0usize;
        for i in 0..c {
            let v = preds[base + i];
            if v > best {
                best = v;
                best_idx = i;
            }
        }
        if best_idx != 0 && best_idx as i64 != last {
            if let Some(ch) = chars.get(best_idx) {
                text.push_str(ch);
                sum += best as f64;
                cnt += 1;
            }
        }
        last = best_idx as i64;
    }
    let score = if cnt > 0 { (sum / cnt as f64) as f32 } else { 0.0 };
    (text, score)
}

fn run_rec(session: &mut Session, chars: &[String], crop: &Img) -> Result<(String, f32)> {
    if crop.h < 1 {
        return Ok((String::new(), 0.0));
    }
    let mut w = (48.0 * crop.w as f64 / crop.h as f64).ceil() as usize;
    if w < 320 {
        w = 320;
    }
    let chw = resize_norm_rec(crop, 48, w);
    let (values, dims) = run_single(session, chw, [1, 3, 48, w])?;
    if dims.len() < 3 {
        bail!("rec 输出维度异常 {dims:?}");
    }
    let t = dims[dims.len() - 2];
    let c = dims[dims.len() - 1];
    Ok(ctc_decode(&values, t, c, chars))
}
