use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{anyhow, Result};
use ort::environment::Environment;
use ort::session::builder::GraphOptimizationLevel;
use ort::session::Session;
use ort::value::Tensor;
use serde::Serialize;

use crate::imageutil::{clip_crop, letterbox, to_chw_clip, to_chw_imagenet, Img};
use crate::models::{jf, load_f32, Meta};
use crate::ocr::OcrEngine;

const DECISION_KNOWN: &str = "known";
const DECISION_UNKNOWN: &str = "unknown";

static ORT_ENV: OnceLock<Result<Environment, String>> = OnceLock::new();

#[derive(Serialize, Clone, Debug)]
pub struct TopK {
    pub channel: String,
    pub p: f32,
}

#[derive(Serialize, Clone)]
pub struct LogoResult {
    pub channel: Option<String>,
    pub confidence: f32,
    pub margin: f32,
    pub decision: String,
    pub source: String,
    pub topk: Vec<TopK>,
    pub frames_used: usize,
    pub box_: Option<[i32; 4]>,
    pub ocr_texts: Vec<String>,
    pub note: String,
}

impl LogoResult {
    fn unknown(note: &str) -> Self {
        Self {
            channel: None,
            confidence: 0.0,
            margin: 0.0,
            decision: DECISION_UNKNOWN.to_string(),
            source: "baseline".to_string(),
            topk: Vec::new(),
            frames_used: 0,
            box_: None,
            ocr_texts: Vec::new(),
            note: note.to_string(),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Det {
    bx: [f32; 4],
    conf: f32,
    frame: usize,
}

#[derive(Clone)]
struct Agg {
    idx: usize,
    conf: f32,
    margin: f32,
    topk: Vec<(usize, f32)>,
}

struct Pred {
    agg: Agg,
    hier: Option<(f32, Agg)>,
    paid: Option<Agg>,
    text: Option<(String, f32, f32, String)>,
}

pub struct LogoEngine {
    pub meta: Meta,
    env: &'static Environment,
    clip: Mutex<Session>,
    yolo: Mutex<Session>,
    hier: Mutex<Session>,
    paid: Mutex<Session>,
    head_w: Vec<f32>,
    head_b: Vec<f32>,
    cv: Vec<f32>,
    tv: Vec<f32>,
    ocr_dir: PathBuf,
    ocr: Mutex<Option<Arc<OcrEngine>>>,
}

impl LogoEngine {
    pub fn new(model_dir: &Path, ocr_dir: &Path, ort_dll: &Path) -> Result<Self> {
        let env = ORT_ENV.get_or_init(|| {
            let abs = std::fs::canonicalize(ort_dll).unwrap_or_else(|_| ort_dll.to_path_buf());
            ort::init_from(&abs)
                .map_err(|e| format!("加载 ONNX Runtime 失败 {}: {e}", abs.display()))
                .and_then(|b| {
                    b.with_name("iptv-scan-studio")
                        .build()
                        .map_err(|e| format!("初始化 ONNX Runtime 失败: {e}"))
                })
        });
        let env = env.as_ref().map_err(|e| anyhow!(e.clone()))?;
        let meta = Meta::load(&model_dir.join("logo_meta.json"))?;
        let ncls = meta.classes.len();
        let dim = meta.embed_dim;
        let clip = load_session(&model_dir.join("clip_vision.onnx"), env, 2)?;
        let yolo = load_session(&model_dir.join("yolo_logo.onnx"), env, 2)?;
        let hier = load_session(&model_dir.join("hier.onnx"), env, 2)?;
        let paid = load_session(&model_dir.join("paid.onnx"), env, 2)?;
        let head_w = load_f32(&model_dir.join("head_weight.f32"), ncls * dim)?;
        let head_b = load_f32(&model_dir.join("head_bias.f32"), ncls)?;
        let cv = load_f32(&model_dir.join("classvec.f32"), ncls * dim)?;
        let tv = load_f32(&model_dir.join("textvec.f32"), ncls * dim)?;
        Ok(Self {
            meta,
            env,
            clip: Mutex::new(clip),
            yolo: Mutex::new(yolo),
            hier: Mutex::new(hier),
            paid: Mutex::new(paid),
            head_w,
            head_b,
            cv,
            tv,
            ocr_dir: ocr_dir.to_path_buf(),
            ocr: Mutex::new(None),
        })
    }

    fn ocr(&self) -> Option<Arc<OcrEngine>> {
        let mut g = self.ocr.lock().unwrap_or_else(|e| e.into_inner());
        if g.is_none() {
            match OcrEngine::new(&self.ocr_dir, self.env, 2) {
                Ok(e) => *g = Some(Arc::new(e)),
                Err(e) => {
                    eprintln!("[OCR] 引擎不可用: {e:#}");
                    return None;
                }
            }
        }
        g.clone()
    }

    // ---------- 基础推理 ----------
    fn run(&self, m: &Mutex<Session>, data: Vec<f32>, shape: [usize; 4]) -> Result<(Vec<f32>, Vec<usize>)> {
        let t = Tensor::from_array((shape, data)).map_err(|e| anyhow!("{e}"))?;
        let mut s = m.lock().unwrap_or_else(|e| e.into_inner());
        let out = s.run(ort::inputs![t]).map_err(|e| anyhow!("{e}"))?;
        let (os, vals) = out[0].try_extract_tensor::<f32>().map_err(|e| anyhow!("{e}"))?;
        Ok((vals.to_vec(), os.iter().map(|&d| d as usize).collect()))
    }

    /// 批量编码（ONNX 动态 batch），一次前向处理多帧裁片。
    fn embed_batch(&self, crops: &[Img]) -> Result<Vec<Vec<f32>>> {
        if crops.is_empty() {
            return Ok(Vec::new());
        }
        let n = crops.len();
        let mut data = Vec::with_capacity(n * 3 * 224 * 224);
        for c in crops {
            let r = clip_crop(c, 224);
            data.extend(to_chw_clip(&r, &self.meta.image.mean, &self.meta.image.std));
        }
        let (out, dims) = self.run(&self.clip, data, [n, 3, 224, 224])?;
        if dims.len() < 2 || dims[0] != n {
            anyhow::bail!("CLIP 批量输出维度异常 {dims:?}");
        }
        Ok(out.chunks(self.meta.embed_dim).map(|c| c.to_vec()).collect())
    }

    fn probs_from_feat(&self, feat: &[f32]) -> Vec<f32> {
        let n = self.head_b.len();
        let dim = self.meta.embed_dim;
        let zs_scale = self.meta.fusion.zs_scale;
        let w = self.meta.fusion.fusion_w;
        let mut p_head = vec![0f32; n];
        let mut p_zs = vec![0f32; n];
        for j in 0..n {
            let row = &self.head_w[j * dim..(j + 1) * dim];
            let mut dot = self.head_b[j];
            for k in 0..dim {
                dot += row[k] * feat[k];
            }
            p_head[j] = dot;
            let cr = &self.cv[j * dim..(j + 1) * dim];
            let tr = &self.tv[j * dim..(j + 1) * dim];
            let mut d1 = 0f32;
            let mut d2 = 0f32;
            for k in 0..dim {
                d1 += cr[k] * feat[k];
                d2 += tr[k] * feat[k];
            }
            p_zs[j] = (0.5 * d1 + 0.5 * d2) * zs_scale;
        }
        softmax(&mut p_head);
        softmax(&mut p_zs);
        (0..n).map(|j| w * p_head[j] + (1.0 - w) * p_zs[j]).collect()
    }

    fn cnn_probs(&self, which: u8, img: &Img) -> Result<Vec<f32>> {
        let (h, w) = if which == 0 {
            (self.meta.hier.size[0], self.meta.hier.size[1])
        } else {
            (self.meta.paid.size[0], self.meta.paid.size[1])
        };
        let r = img.resize_bicubic(w, h);
        let data = to_chw_imagenet(&r);
        let m = if which == 0 { &self.hier } else { &self.paid };
        let (mut out, dims) = self.run(m, data, [1, 3, h, w])?;
        if dims.len() < 2 {
            anyhow::bail!("CNN 输出维度异常 {dims:?}");
        }
        softmax(&mut out);
        Ok(out)
    }

    // ---------- 检测 ----------
    fn detect_frame(&self, img: &Img, frame: usize, relaxed: bool) -> Vec<Det> {
        let size = self.meta.yolo.imgsz;
        let (data, scale, pad_x, pad_y) = letterbox(img, size);
        let out = match self.run(&self.yolo, data, [1, 3, size, size]) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[YOLO] {e:#}");
                return Vec::new();
            }
        };
        let (vals, dims) = out;
        if dims.len() != 3 {
            eprintln!("[YOLO] 输出维度异常 {dims:?}");
            return Vec::new();
        }
        let attrs = dims[1];
        let n = dims[2];
        if attrs < 5 {
            return Vec::new();
        }
        let (w, h) = (img.w as f32, img.h as f32);
        let mut cands: Vec<(Det, [f32; 4])> = Vec::new();
        let pre_nms = if relaxed { self.meta.yolo.relax_conf } else { 0.25 };
        for i in 0..n {
            let conf = vals[4 * n + i];
            if conf < pre_nms {
                continue;
            }
            let cx = vals[i];
            let cy = vals[n + i];
            let bw = vals[2 * n + i];
            let bh = vals[3 * n + i];
            let x1 = (cx - bw / 2.0 - pad_x) / scale;
            let y1 = (cy - bh / 2.0 - pad_y) / scale;
            let x2 = (cx + bw / 2.0 - pad_x) / scale;
            let y2 = (cy + bh / 2.0 - pad_y) / scale;
            let x1 = x1.clamp(0.0, w);
            let y1 = y1.clamp(0.0, h);
            let x2 = x2.clamp(0.0, w);
            let y2 = y2.clamp(0.0, h);
            let bw2 = x2 - x1;
            let bh2 = y2 - y1;
            if bw2 <= 2.0 || bh2 <= 2.0 {
                continue;
            }
            let aspect = bw2 / bh2;
            let area = bw2 * bh2 / (w * h);
            if relaxed {
                if conf < self.meta.yolo.relax_conf
                    || aspect < self.meta.yolo.relax_aspect_min
                    || aspect > self.meta.yolo.aspect[1]
                    || area < self.meta.yolo.relax_area_min
                    || area > self.meta.yolo.area[1]
                {
                    continue;
                }
                let cxm = (x1 + x2) / 2.0;
                let cym = (y1 + y2) / 2.0;
                if cxm > self.meta.yolo.relax_region * w || cym > self.meta.yolo.relax_region * h {
                    continue;
                }
            } else if conf < self.meta.yolo.conf
                || aspect < self.meta.yolo.aspect[0]
                || aspect > self.meta.yolo.aspect[1]
                || area < self.meta.yolo.area[0]
                || area > self.meta.yolo.area[1]
            {
                continue;
            }
            cands.push((Det { bx: [x1, y1, x2, y2], conf, frame }, [x1, y1, x2, y2]));
        }
        // 类内 NMS（单类）
        cands.sort_by(|a, b| b.0.conf.partial_cmp(&a.0.conf).unwrap_or(std::cmp::Ordering::Equal));
        let mut kept: Vec<Det> = Vec::new();
        'outer: for (d, _) in cands {
            for k in &kept {
                if iou(&d.bx, &k.bx) > 0.5 {
                    continue 'outer;
                }
            }
            kept.push(d);
        }
        kept
    }

    fn cluster_largest(&self, dets: &[Det]) -> Vec<Det> {
        let mut groups: Vec<Vec<Det>> = Vec::new();
        for d in dets {
            let mut placed = false;
            for g in groups.iter_mut() {
                if g.iter().any(|o| iou(&d.bx, &o.bx) >= self.meta.yolo.cluster_iou) {
                    g.push(*d);
                    placed = true;
                    break;
                }
            }
            if !placed {
                groups.push(vec![*d]);
            }
        }
        let mut best: Option<(usize, f32, Vec<Det>)> = None;
        for g in groups {
            let mut frames: Vec<usize> = g.iter().map(|d| d.frame).collect();
            frames.sort_unstable();
            frames.dedup();
            let sum: f32 = g.iter().map(|d| d.conf).sum();
            let key = (frames.len(), sum);
            match &best {
                Some((f, s, _)) if (*f, *s) >= key => {}
                _ => best = Some((key.0, key.1, g)),
            }
        }
        best.map(|x| x.2).unwrap_or_default()
    }

    // ---------- 裁片 / 预测 ----------
    fn predict(
        &self,
        frames: &[Img],
        ids: &[usize],
        padded: [i32; 4],
        use_ocr: bool,
    ) -> Pred {
        let (w, h) = (frames[0].w as i32, frames[0].h as i32);
        let (x1, y1, x2, y2) = (padded[0], padded[1], padded[2], padded[3]);
        let mut crops: Vec<Img> = Vec::new();
        for &i in ids {
            if let Some(c) = frames[i].crop(x1, y1, x2, y2) {
                crops.push(c);
            }
        }
        let feats = self.embed_batch(&crops).unwrap_or_default();
        let probs: Vec<Vec<f32>> = feats.iter().map(|f| self.probs_from_feat(f)).collect();
        let agg = aggregate(&probs, self.meta.classes.len());

        // 层级裁片
        let mut hier = None;
        if self.meta.hier.enable {
            let exp = &self.meta.hier.box_expand;
            let pw = (x2 - x1) as f32;
            let ph = (y2 - y1) as f32;
            let v = jf(exp, "v", 0.0);
            let hx1 = (x1 as f32 - pw * jf(exp, "l", 0.0)).round() as i32;
            let hx2 = (x2 as f32 + pw * jf(exp, "r", 0.0)).round() as i32;
            let hy1 = (y1 as f32 - ph * jf(exp, "u", v)).round() as i32;
            let hy2 = (y2 as f32 + ph * jf(exp, "d", v)).round() as i32;
            let mut rows: Vec<Vec<f32>> = Vec::new();
            for &i in ids {
                if let Some(c) = frames[i].crop(hx1, hy1, hx2, hy2) {
                    if let Ok(p) = self.cnn_probs(0, &c) {
                        rows.push(p);
                    }
                }
            }
            if !rows.is_empty() {
                let cols = &self.meta.hier.cctv_cols;
                let sub: Vec<Vec<f32>> = rows
                    .iter()
                    .map(|r| cols.iter().map(|&c| r.get(c).copied().unwrap_or(0.0)).collect())
                    .collect();
                let sub_agg = aggregate(&sub, cols.len());
                hier = Some((sub_agg.conf, sub_agg));
            }
        }

        // 付费裁片
        let mut paid = None;
        let mut text = None;
        if self.meta.paid.enable {
            let (qx1, qy1, qx2, qy2) = paid_box(&self.meta.paid, padded, w, h);
            if qx2 - qx1 >= 12 && qy2 - qy1 >= 8 {
                let mut rows: Vec<Vec<f32>> = Vec::new();
                let mut text_imgs: Vec<Img> = Vec::new();
                for &i in ids {
                    if let Some(c) = frames[i].crop(qx1, qy1, qx2, qy2) {
                        if self.meta.paid.text.enable {
                            let y0 = (c.h as f32 * self.meta.paid.text.band) as usize;
                            if let Some(mut band) = c.crop(0, y0 as i32, c.w as i32, c.h as i32) {
                                let up = self.meta.paid.text.upscale;
                                if up > 1.0 {
                                    band = band.resize_bicubic(
                                        (band.w as f32 * up) as usize,
                                        (band.h as f32 * up) as usize,
                                    );
                                }
                                text_imgs.push(band);
                            }
                        }
                        if let Ok(p) = self.cnn_probs(1, &c) {
                            rows.push(p);
                        }
                    }
                }
                if !rows.is_empty() {
                    let mut rows = rows;
                    if let Some(neg) = self.meta.paid.neg_col {
                        let keep: Vec<Vec<f32>> = rows
                            .iter()
                            .filter(|r| r.get(neg).copied().unwrap_or(1.0) <= 0.5)
                            .cloned()
                            .collect();
                        if keep.len() >= (4).max(rows.len() / 2) {
                            rows = keep;
                        }
                    }
                    paid = Some(aggregate(&rows, self.meta.paid.classes.len()));
                }
                if use_ocr && self.meta.paid.text.enable && !text_imgs.is_empty() {
                    if let Some(eng) = self.ocr() {
                        let mut texts = Vec::new();
                        for im in text_imgs.iter().take(self.meta.paid.text.max_frames) {
                            let lines = eng.recognize(im, 960);
                            let joined: String = lines.iter().map(|l| l.text.as_str()).collect();
                            if !joined.is_empty() {
                                texts.push(joined);
                            }
                        }
                        text = vote_texts(&texts, &self.meta.paid.classes_paid, self.meta.paid.text.tau);
                    }
                }
            }
        }
        Pred { agg, hier, paid, text }
    }

    // ---------- 主流程 ----------
    pub fn recognize_frames(&self, frames: &[Img], use_ocr: bool) -> LogoResult {
        if frames.len() < 2 {
            return LogoResult::unknown("可用帧不足 2 张");
        }
        let mut dets = Vec::new();
        for (i, f) in frames.iter().enumerate() {
            dets.extend(self.detect_frame(f, i, false));
        }
        let mut cluster = self.cluster_largest(&dets);
        let mut frames_used = distinct_frames(&cluster);
        let mut relaxed = false;
        if frames_used < self.meta.yolo.min_frames {
            let mut rd = Vec::new();
            for (i, f) in frames.iter().enumerate() {
                rd.extend(self.detect_frame(f, i, true));
            }
            let rc = self.cluster_largest(&rd);
            let n = distinct_frames(&rc);
            if n > frames_used {
                cluster = rc;
                frames_used = n;
                relaxed = true;
            }
        }
        if frames_used < self.meta.yolo.min_frames {
            return LogoResult::unknown(&format!("跨帧检测帧数 {frames_used} < 2"));
        }
        let mut xs: Vec<f32> = cluster.iter().map(|d| d.bx[0]).collect();
        let mut ys: Vec<f32> = cluster.iter().map(|d| d.bx[1]).collect();
        let mut xe: Vec<f32> = cluster.iter().map(|d| d.bx[2]).collect();
        let mut ye: Vec<f32> = cluster.iter().map(|d| d.bx[3]).collect();
        let med = |v: &mut Vec<f32>| {
            v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
            v[v.len() / 2]
        };
        let bx = [med(&mut xs), med(&mut ys), med(&mut xe), med(&mut ye)];
        let (w, h) = (frames[0].w as f32, frames[0].h as f32);
        let bw = bx[2] - bx[0];
        let bh = bx[3] - bx[1];
        let pad = self.meta.yolo.pad;
        let padded = [
            (bx[0].round() - bw * pad[0]).max(0.0) as i32,
            (bx[1].round() - bh * pad[1]).max(0.0) as i32,
            (bx[2].round() + bw * pad[2]).min(w) as i32,
            (bx[3].round() + bh * pad[3]).min(h) as i32,
        ];
        let mut ids: Vec<usize> = cluster.iter().map(|d| d.frame).collect();
        ids.sort_unstable();
        ids.dedup();
        let ids: Vec<usize> = ids.into_iter().take(4).collect();

        let pred = self.predict(frames, &ids, padded, use_ocr);
        let mut res = LogoResult {
            channel: Some(self.meta.classes[pred.agg.idx].clone()),
            confidence: pred.agg.conf,
            margin: pred.agg.margin,
            decision: String::new(),
            source: "baseline".to_string(),
            topk: pred
                .agg
                .topk
                .iter()
                .map(|(i, p)| TopK { channel: self.meta.classes[*i].clone(), p: *p })
                .collect(),
            frames_used,
            box_: Some(padded),
            ocr_texts: Vec::new(),
            note: if relaxed { "relaxed_detection".to_string() } else { String::new() },
        };
        // 基线判决
        let extra = if relaxed { self.meta.yolo.relax_extra_prob } else { 0.0 };
        let mut min_prob = self.meta.thresholds.min_prob + extra;
        let mut min_margin = self.meta.thresholds.min_margin;
        if let Some(ov) = self.meta.thresholds.class_overrides.get(&self.meta.classes[pred.agg.idx]) {
            min_prob = ov.min_prob + extra;
            min_margin = ov.min_margin;
        }
        res.decision = if res.confidence >= min_prob && res.margin >= min_margin {
            DECISION_KNOWN.to_string()
        } else {
            DECISION_UNKNOWN.to_string()
        };

        // 角区 OCR（CGTN / CETV）
        if use_ocr
            && self.meta.corner.enable
            && res.confidence < self.meta.corner.conf_trigger
        {
            if let Some(eng) = self.ocr() {
                let items = self.corner_ocr(&eng, frames);
                res.ocr_texts = items.iter().map(|i| i.text.clone()).collect();
                let n_total = self.meta.corner.frames.min(frames.len()).max(1);
                if let Some((ch, conf, _region)) = corner_cgtn(&items, n_total, &self.meta) {
                    if self.meta.corner.allow.iter().any(|a| a == &ch)
                        && conf >= self.meta.corner.min_prob
                        && res.confidence < self.meta.corner.conf_trigger
                    {
                        res.channel = Some(ch.clone());
                        res.confidence = conf;
                        res.margin = 0.80;
                        res.decision = DECISION_KNOWN.to_string();
                        res.source = "corner".to_string();
                        res.topk = vec![TopK { channel: ch, p: 0.95 }];
                    }
                }
                if let Some((ch, conf)) = corner_cetv(&items, n_total, &self.meta) {
                    let cur = res.channel.clone().unwrap_or_default();
                    if cur.starts_with("CETV") && (cur != ch || res.decision != DECISION_KNOWN) {
                        res.channel = Some(ch.clone());
                        res.confidence = conf;
                        res.margin = 0.80;
                        res.decision = DECISION_KNOWN.to_string();
                        res.source = "cetv_ocr".to_string();
                        res.topk = vec![TopK { channel: ch, p: 0.95 }];
                    }
                }
            }
        }

        // 层级（CCTV 子头）
        if let Some((gate, hagg)) = &pred.hier {
            if *gate >= self.meta.hier.tau_gate {
                let hc = self.meta.hier.classes[hagg.idx].clone();
                let allow = if res.decision == DECISION_KNOWN {
                    let strong = *gate >= self.meta.hier.resolve_tau
                        || (hagg.conf >= self.meta.hier.resolve_conf
                            && hagg.margin >= self.meta.hier.resolve_margin);
                    let bch = res.channel.clone().unwrap_or_default();
                    strong && hc.starts_with("CCTV") && bch.starts_with("CCTV") && hc != bch
                } else {
                    true
                };
                if allow {
                    res.channel = Some(hc);
                    res.confidence = hagg.conf;
                    res.margin = hagg.margin;
                    res.decision = DECISION_KNOWN.to_string();
                    res.source = "hier".to_string();
                    res.topk = hagg
                        .topk
                        .iter()
                        .map(|(i, p)| TopK {
                            channel: self.meta.hier.classes[*i].clone(),
                            p: *p,
                        })
                        .collect();
                }
            }
        }

        // 付费文字分支
        if let Some((ch, score, agree, raw)) = &pred.text {
            if self.meta.paid.classes_paid.contains(ch)
                && *score >= self.meta.paid.text.tau
                && *agree >= self.meta.paid.text.min_agree
            {
                let same = res.channel.as_deref() == Some(ch.as_str())
                    && res.decision == DECISION_KNOWN;
                if !same {
                    res.channel = Some(ch.clone());
                    res.confidence = *score;
                    res.margin = *score;
                    res.decision = DECISION_KNOWN.to_string();
                    res.source = "paid_text".to_string();
                    res.topk = vec![TopK { channel: ch.clone(), p: *score }];
                    res.note = format!("ocr={raw}");
                }
            }
        }

        // 付费 CNN 门控
        if self.meta.paid.enable {
            if let Some(pagg) = &pred.paid {
                let g = &self.meta.paid.gate;
                let ch = self.meta.paid.classes[pagg.idx].clone();
                let base_ch = res.channel.clone().unwrap_or_default();
                let base_conf = res.confidence;
                let block = ch == "__neg__"
                    || pagg.conf < g.tau
                    || pagg.margin < g.min_margin
                    || (self.meta.paid.classes_paid.contains(&base_ch) && base_conf >= g.keep_paid)
                    || (!self.meta.paid.classes_paid.contains(&base_ch) && base_conf >= g.keep_other);
                if !block {
                    res.channel = Some(ch);
                    res.confidence = pagg.conf;
                    res.margin = pagg.margin;
                    res.decision = DECISION_KNOWN.to_string();
                    res.source = "paid_sidecar".to_string();
                    res.topk = pagg
                        .topk
                        .iter()
                        .map(|(i, p)| TopK { channel: self.meta.paid.classes[*i].clone(), p: *p })
                        .collect();
                }
            }
        }
        res
    }

    fn corner_ocr(&self, eng: &OcrEngine, frames: &[Img]) -> Vec<CornerItem> {
        let mut out = Vec::new();
        for (ri, rg) in self.meta.corner.regions.iter().take(self.meta.corner.max_regions).enumerate() {
            let f0 = &frames[0];
            let x1 = (f0.w as f32 * rg[0]) as i32;
            let y1 = (f0.h as f32 * rg[1]) as i32;
            let x2 = (f0.w as f32 * rg[2]) as i32;
            let y2 = (f0.h as f32 * rg[3]) as i32;
            for (fi, f) in frames.iter().enumerate().take(self.meta.corner.frames) {
                let Some(mut c) = f.crop(x1, y1, x2, y2) else { continue };
                c = c.to_gray();
                c = c.resize_bilinear(c.w * 2, c.h * 2);
                for l in eng.recognize(&c, 960) {
                    out.push(CornerItem {
                        region: ri,
                        frame: fi,
                        text: l.text,
                        score: l.score,
                        bx: [l.bx[0] / 2.0, l.bx[1] / 2.0, l.bx[2] / 2.0, l.bx[3] / 2.0],
                    });
                }
            }
        }
        out
    }
}

struct CornerItem {
    region: usize,
    frame: usize,
    text: String,
    score: f32,
    #[allow(dead_code)]
    bx: [f32; 4],
}

fn load_session(path: &Path, env: &Environment, threads: usize) -> Result<Session> {
    let builder = Session::builder(env).map_err(|e| anyhow!("{e}"))?;
    let mut builder = builder
        .with_optimization_level(GraphOptimizationLevel::All)
        .map_err(|e| anyhow!("{e}"))?;
    builder = builder.with_intra_threads(threads.max(1)).map_err(|e| anyhow!("{e}"))?;
    builder.commit_from_file(path).map_err(|e| anyhow!("{e}"))
}

fn softmax(v: &mut [f32]) {
    let m = v.iter().cloned().fold(f32::NEG_INFINITY, f32::max);
    let mut s = 0f32;
    for x in v.iter_mut() {
        *x = (*x - m).exp();
        s += *x;
    }
    let d = if s > 0.0 { s } else { 1.0 };
    for x in v.iter_mut() {
        *x /= d;
    }
}

fn iou(a: &[f32; 4], b: &[f32; 4]) -> f32 {
    let ix1 = a[0].max(b[0]);
    let iy1 = a[1].max(b[1]);
    let ix2 = a[2].min(b[2]);
    let iy2 = a[3].min(b[3]);
    let iw = (ix2 - ix1).max(0.0);
    let ih = (iy2 - iy1).max(0.0);
    let inter = iw * ih;
    if inter <= 0.0 {
        return 0.0;
    }
    let ua = (a[2] - a[0]) * (a[3] - a[1]) + (b[2] - b[0]) * (b[3] - b[1]) - inter;
    if ua > 0.0 { inter / ua } else { 0.0 }
}

fn distinct_frames(dets: &[Det]) -> usize {
    let mut v: Vec<usize> = dets.iter().map(|d| d.frame).collect();
    v.sort_unstable();
    v.dedup();
    v.len()
}

fn aggregate(probs: &[Vec<f32>], n: usize) -> Agg {
    if probs.is_empty() {
        return Agg { idx: 0, conf: 0.0, margin: 0.0, topk: Vec::new() };
    }
    let mut mean = vec![0f32; n];
    let mut votes = vec![0f32; n];
    for p in probs {
        let mut top = 0usize;
        for (j, &v) in p.iter().enumerate().take(n) {
            mean[j] += v;
            if v > p[top] {
                top = j;
            }
        }
        votes[top] += p[top];
    }
    let k = probs.len() as f32;
    for v in mean.iter_mut() {
        *v /= k;
    }
    let idx = (0..n).max_by(|&a, &b| votes[a].partial_cmp(&votes[b]).unwrap_or(std::cmp::Ordering::Equal)).unwrap_or(0);
    let conf = mean[idx];
    let mut order: Vec<usize> = (0..n).collect();
    order.sort_by(|&a, &b| mean[b].partial_cmp(&mean[a]).unwrap_or(std::cmp::Ordering::Equal));
    let margin = if order.len() > 1 { conf - mean[order[1]] } else { conf };
    let topk = order.iter().take(5).map(|&i| (i, round4(mean[i]))).collect();
    Agg { idx, conf, margin, topk }
}

fn round4(v: f32) -> f32 {
    (v * 10000.0).round() / 10000.0
}

fn paid_box(meta: &crate::models::PaidCfg, padded: [i32; 4], w: i32, h: i32) -> (i32, i32, i32, i32) {
    let (x1, y1, x2, y2) = (padded[0], padded[1], padded[2], padded[3]);
    let bw = (x2 - x1) as f32;
    let bh = (y2 - y1) as f32;
    let e = &meta.box_expand;
    let el = jf(e, "l", 0.0);
    let er = jf(e, "r", 0.0);
    let eu = jf(e, "u", jf(e, "v", 0.0));
    let ed = jf(e, "d", jf(e, "v", 0.0));
    let cx1 = (x1 as f32 - bw * el).max(0.0) as i32;
    let cx2 = (x2 as f32 + bw * er).min(w as f32) as i32;
    let cy1 = (y1 as f32 - bh * eu).max(0.0) as i32;
    let cy2 = (y2 as f32 + bh * ed).min(h as f32) as i32;
    if meta.mode != "band" {
        return (cx1, cy1, cx2, cy2);
    }
    let g = &meta.geom;
    let by = jf(g, "by", 0.50);
    let br = jf(g, "br", 0.45);
    let by1 = cy1 + ((cy2 - cy1) as f32 * by) as i32;
    let bx2 = (cx2 as f32 + bw * br).min(w as f32) as i32;
    (cx1, by1, bx2, cy2)
}

// ---------- 角区文本判定 ----------
fn corner_cgtn(items: &[CornerItem], n_total: usize, meta: &Meta) -> Option<(String, f32, usize)> {
    let mut best: Option<(String, f32, usize)> = None;
    for ri in 0..meta.corner.max_regions {
        let its: Vec<&CornerItem> = items.iter().filter(|i| i.region == ri).collect();
        let hits: Vec<&&CornerItem> = its.iter().filter(|i| match_cgtn(&i.text)).collect();
        let exact: Vec<&&CornerItem> = its
            .iter()
            .filter(|i| cgtn_exact(&i.text) && i.score >= meta.corner.exact_score_min)
            .collect();
        let n_frames = |v: &Vec<&&CornerItem>| {
            let mut s: Vec<usize> = v.iter().map(|i| i.frame).collect();
            s.sort_unstable();
            s.dedup();
            s.len()
        };
        let n_used = n_frames(&exact).max(n_frames(&hits));
        if exact.is_empty() && n_frames(&hits) < (n_total / 2).max(1) {
            continue;
        }
        let conf = 0.90 + 0.09 * (n_used as f32 / n_total as f32);
        // 框一致性：回报 OCR 命中的角区
        if best.as_ref().map(|b| conf > b.1).unwrap_or(true) {
            best = Some(("CGTN".to_string(), conf, ri));
        }
    }
    best
}

fn corner_cetv(items: &[CornerItem], n_total: usize, meta: &Meta) -> Option<(String, f32)> {
    use std::collections::HashMap;
    let mut hits: HashMap<String, HashMap<usize, f32>> = HashMap::new();
    for it in items {
        if it.score < meta.cetv.min_score {
            continue;
        }
        if let Some(ch) = cetv_channel(&it.text) {
            hits.entry(ch).or_default().insert(it.frame, it.score);
        }
    }
    let mut best: Option<(String, usize, f32)> = None;
    for (ch, per) in hits {
        let n = per.len();
        let mx = per.values().cloned().fold(0f32, f32::max);
        if best.as_ref().map(|b| (n, mx) > (b.1, b.2)).unwrap_or(true) {
            best = Some((ch, n, mx));
        }
    }
    let (ch, n_used, mx) = best?;
    let need = (n_total + 1) / 2;
    if n_used < need && !(n_used >= 1 && mx >= meta.cetv.exact_score) {
        return None;
    }
    Some((ch, 0.90 + 0.09 * (n_used as f32 / n_total as f32)))
}

fn alnum_upper(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

fn match_cgtn(text: &str) -> bool {
    let s = alnum_upper(text);
    if s.is_empty() || s.chars().count() > 12 {
        return false;
    }
    if s.contains("CGTN") {
        return true;
    }
    let n = s.chars().count();
    if (3..=6).contains(&n) {
        return levenshtein(&s, "CGTN") <= 1;
    }
    false
}

fn cgtn_exact(text: &str) -> bool {
    alnum_upper(text) == "CGTN"
}

fn cetv_channel(text: &str) -> Option<String> {
    let s = alnum_upper(text).replace('W', "V");
    if s.is_empty() || s.chars().count() > 12 {
        return None;
    }
    let chars: Vec<char> = s.chars().collect();
    for (pref, ln) in [("CETV", 4usize), ("GETV", 4), ("ETV", 3)] {
        let p: Vec<char> = pref.chars().collect();
        if chars.len() < ln + 1 {
            continue;
        }
        for k in 0..=chars.len() - ln - 1 {
            if chars[k..k + ln] == p[..] {
                let d = chars[k + ln];
                if ('1'..='4').contains(&d) {
                    return Some(format!("CETV{d}"));
                }
            }
        }
    }
    None
}

fn levenshtein(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i];
        for j in 1..=b.len() {
            let cost = if a[i - 1] == b[j - 1] { 0 } else { 1 };
            cur.push((prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost));
        }
        prev = cur;
    }
    prev[b.len()]
}

fn lcs_ratio(a: &str, b: &str) -> f32 {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let mut dp = vec![0usize; (a.len() + 1) * (b.len() + 1)];
    let w = b.len() + 1;
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            dp[i * w + j] = if a[i - 1] == b[j - 1] {
                dp[(i - 1) * w + j - 1] + 1
            } else {
                dp[(i - 1) * w + j].max(dp[i * w + j - 1])
            };
        }
    }
    let m = dp[a.len() * w + b.len()] as f32;
    2.0 * m / (a.len() + b.len()) as f32
}

fn normalize_name(s: &str) -> String {
    let mut t = s.to_string();
    for w in ["高清", "超清", "蓝光", "标清", "频道", "直播", "测试", "试播", "HD", "UHD", "4K", "8K"] {
        t = t.replace(w, "");
        t = t.replace(&w.to_lowercase(), "");
    }
    t.chars()
        .filter(|c| !c.is_ascii_alphanumeric())
        .filter(|c| !" \t·-—_|,.:;'\"()（）[]【】".contains(*c))
        .collect()
}

fn match_text(text: &str, names: &[String]) -> (String, f32) {
    let t = normalize_name(text);
    if t.chars().count() < 3 {
        return (String::new(), 0.0);
    }
    let mut best = (String::new(), 0f32);
    for n in names {
        let nn = normalize_name(n);
        if nn.is_empty() {
            continue;
        }
        let (score, _) = if nn == t {
            (1.0, "exact")
        } else if nn.chars().count() >= 3 && t.contains(&nn) {
            (0.90, "contain")
        } else if nn.chars().count() >= 3
            && t.chars().count() >= nn.chars().count().saturating_sub(1)
            && nn.contains(&t)
        {
            (0.85, "inner")
        } else {
            (lcs_ratio(&nn, &t), "ratio")
        };
        if score > best.1 {
            best = (n.clone(), score);
        }
    }
    best
}

fn vote_texts(texts: &[String], names: &[String], tau: f32) -> Option<(String, f32, f32, String)> {
    if texts.is_empty() {
        return None;
    }
    let mut tally: Vec<(String, f32)> = Vec::new();
    let mut hits = 0usize;
    for t in texts {
        let (name, score) = match_text(t, names);
        if !name.is_empty() && score >= tau {
            hits += 1;
            if let Some(e) = tally.iter_mut().find(|e| e.0 == name) {
                e.1 += score;
            } else {
                tally.push((name, score));
            }
        }
    }
    if tally.is_empty() {
        return None;
    }
    tally.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    let (name, total) = tally[0].clone();
    let n = texts
        .iter()
        .filter(|t| {
            let (nm, sc) = match_text(t, names);
            nm == name && sc >= tau
        })
        .count();
    let raw = texts
        .iter()
        .find(|t| match_text(t, names).0 == name)
        .cloned()
        .unwrap_or_default();
    Some((
        name,
        total / hits.max(1) as f32,
        n as f32 / texts.len() as f32,
        raw,
    ))
}
