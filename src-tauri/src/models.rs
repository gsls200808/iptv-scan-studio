use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Deserialize, Clone, Debug)]
pub struct ImageCfg {
    pub mean: Vec<f32>,
    pub std: Vec<f32>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct FusionCfg {
    pub zs_scale: f32,
    pub fusion_w: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct ClassOverride {
    pub min_prob: f32,
    pub min_margin: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Thresholds {
    pub min_prob: f32,
    pub min_margin: f32,
    #[serde(default)]
    pub class_overrides: HashMap<String, ClassOverride>,
}

#[derive(Deserialize, Clone, Debug)]
pub struct YoloCfg {
    pub imgsz: usize,
    pub nc: usize,
    pub conf: f32,
    pub aspect: [f32; 2],
    pub area: [f32; 2],
    pub relax_conf: f32,
    pub relax_aspect_min: f32,
    pub relax_area_min: f32,
    pub relax_region: f32,
    pub relax_extra_prob: f32,
    pub cluster_iou: f32,
    pub min_frames: usize,
    pub pad: [f32; 4],
}

#[derive(Deserialize, Clone, Debug)]
pub struct HierCfg {
    pub enable: bool,
    pub size: [usize; 2],
    pub classes: Vec<String>,
    pub cctv_cols: Vec<usize>,
    pub neg_col: Option<usize>,
    pub box_expand: serde_json::Value,
    pub tau_gate: f32,
    pub resolve_tau: f32,
    pub resolve_conf: f32,
    pub resolve_margin: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PaidGate {
    pub tau: f32,
    pub min_margin: f32,
    pub keep_other: f32,
    pub keep_paid: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PaidText {
    pub enable: bool,
    pub tau: f32,
    pub band: f32,
    pub upscale: f32,
    pub max_frames: usize,
    pub min_agree: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct PaidCfg {
    pub enable: bool,
    pub size: [usize; 2],
    pub classes: Vec<String>,
    pub classes_paid: Vec<String>,
    pub neg_col: Option<usize>,
    pub box_expand: serde_json::Value,
    pub mode: String,
    pub prep: String,
    #[serde(default)]
    pub geom: serde_json::Value,
    pub gate: PaidGate,
    pub text: PaidText,
}

#[derive(Deserialize, Clone, Debug)]
pub struct CornerCfg {
    pub enable: bool,
    pub crop: String,
    #[serde(default)]
    pub allow: Vec<String>,
    pub min_prob: f32,
    pub min_margin: f32,
    pub conf_trigger: f32,
    pub frames: usize,
    pub max_regions: usize,
    pub regions: Vec<[f32; 4]>,
    pub snap: bool,
    pub snap_min_gain: f32,
    pub snap_expand: f32,
    pub exact_score_min: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct CetvCfg {
    pub min_score: f32,
    pub exact_score: f32,
}

#[derive(Deserialize, Clone, Debug)]
pub struct Meta {
    pub format_version: i32,
    pub created_at: String,
    pub classes: Vec<String>,
    pub embed_dim: usize,
    pub image: ImageCfg,
    pub fusion: FusionCfg,
    pub thresholds: Thresholds,
    pub yolo: YoloCfg,
    pub hier: HierCfg,
    pub paid: PaidCfg,
    pub corner: CornerCfg,
    pub cetv: CetvCfg,
    pub browser_ua: String,
}

impl Meta {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("读取模型配置失败 {}", path.display()))?;
        let meta: Meta = serde_json::from_str(&text)
            .with_context(|| format!("解析模型配置失败 {}", path.display()))?;
        Ok(meta)
    }
}

/// 从 JSON 的数值对象里取浮点（缺省值兜底）。
pub fn jf(v: &serde_json::Value, key: &str, default: f32) -> f32 {
    v.get(key).and_then(|x| x.as_f64()).map(|x| x as f32).unwrap_or(default)
}

pub fn load_f32(path: &Path, expect: usize) -> Result<Vec<f32>> {
    let bytes = std::fs::read(path).with_context(|| format!("读取权重失败 {}", path.display()))?;
    if bytes.len() != expect * 4 {
        anyhow::bail!(
            "权重尺寸不符 {}：{} 字节，期望 {}",
            path.display(),
            bytes.len(),
            expect * 4
        );
    }
    Ok(bytes
        .chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}
