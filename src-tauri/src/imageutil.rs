use std::path::Path;

use anyhow::{Context, Result};

/// 纯 RGB 图像（行优先 H*W*3）。
#[derive(Clone, Debug)]
pub struct Img {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
}

impl Img {
    pub fn new(w: usize, h: usize) -> Self {
        let w = w.max(1);
        let h = h.max(1);
        Self { w, h, data: vec![0; w * h * 3] }
    }

    pub fn from_path(path: &Path) -> Result<Self> {
        let im = image::open(path)
            .with_context(|| format!("解码图片失败 {}", path.display()))?
            .to_rgb8();
        let (w, h) = (im.width() as usize, im.height() as usize);
        Ok(Self { w, h, data: im.into_raw() })
    }

    pub fn from_rgb(im: image::RgbImage) -> Self {
        let (w, h) = (im.width() as usize, im.height() as usize);
        Self { w, h, data: im.into_raw() }
    }

    #[inline]
    pub fn at(&self, x: isize, y: isize, c: usize) -> u8 {
        let x = x.clamp(0, self.w as isize - 1) as usize;
        let y = y.clamp(0, self.h as isize - 1) as usize;
        self.data[(y * self.w + x) * 3 + c]
    }

    /// 裁剪矩形（越界自动收缩）。
    pub fn crop(&self, x1: i32, y1: i32, x2: i32, y2: i32) -> Option<Img> {
        let x1 = x1.clamp(0, self.w as i32) as usize;
        let y1 = y1.clamp(0, self.h as i32) as usize;
        let x2 = x2.clamp(0, self.w as i32) as usize;
        let y2 = y2.clamp(0, self.h as i32) as usize;
        if x2 <= x1 || y2 <= y1 {
            return None;
        }
        let (w, h) = (x2 - x1, y2 - y1);
        let mut data = Vec::with_capacity(w * h * 3);
        for y in y1..y2 {
            let s = (y * self.w + x1) * 3;
            data.extend_from_slice(&self.data[s..s + w * 3]);
        }
        Some(Img { w, h, data })
    }

    pub fn to_gray(&self) -> Img {
        let mut data = Vec::with_capacity(self.w * self.h * 3);
        for i in (0..self.data.len()).step_by(3) {
            let r = self.data[i] as f32;
            let g = self.data[i + 1] as f32;
            let b = self.data[i + 2] as f32;
            let v = (0.299 * r + 0.587 * g + 0.114 * b).round().clamp(0.0, 255.0) as u8;
            data.extend_from_slice(&[v, v, v]);
        }
        Img { w: self.w, h: self.h, data }
    }

    /// 双线性缩放（半像素对齐，与 OpenCV INTER_LINEAR 一致，OCR 链路使用）。
    pub fn resize_bilinear(&self, dw: usize, dh: usize) -> Img {
        let dw = dw.max(1);
        let dh = dh.max(1);
        let mut dst = Img::new(dw, dh);
        let sx = self.w as f64 / dw as f64;
        let sy = self.h as f64 / dh as f64;
        for y in 0..dh {
            let fy = ((y as f64 + 0.5) * sy - 0.5).clamp(0.0, (self.h - 1) as f64);
            for x in 0..dw {
                let fx = ((x as f64 + 0.5) * sx - 0.5).clamp(0.0, (self.w - 1) as f64);
                let i = (y * dw + x) * 3;
                for c in 0..3 {
                    dst.data[i + c] = sample(self, fx, fy, c);
                }
            }
        }
        dst
    }

    /// 双三次缩放（CLIP / CNN 裁片使用，贴近 PIL BICUBIC）。
    pub fn resize_bicubic(&self, dw: usize, dh: usize) -> Img {
        let dw = dw.max(1);
        let dh = dh.max(1);
        let src = image::RgbImage::from_raw(self.w as u32, self.h as u32, self.data.clone())
            .expect("rgb buffer");
        let out = image::imageops::resize(
            &src,
            dw as u32,
            dh as u32,
            image::imageops::FilterType::CatmullRom,
        );
        Img::from_rgb(out)
    }
}

#[inline]
fn sample(p: &Img, fx: f64, fy: f64, c: usize) -> u8 {
    let x0 = fx.floor();
    let y0 = fy.floor();
    let wx = fx - x0;
    let wy = fy - y0;
    let v00 = p.at(x0 as isize, y0 as isize, c) as f64;
    let v10 = p.at(x0 as isize + 1, y0 as isize, c) as f64;
    let v01 = p.at(x0 as isize, y0 as isize + 1, c) as f64;
    let v11 = p.at(x0 as isize + 1, y0 as isize + 1, c) as f64;
    ((1.0 - wx) * (1.0 - wy) * v00
        + wx * (1.0 - wy) * v10
        + (1.0 - wx) * wy * v01
        + wx * wy * v11)
        .clamp(0.0, 255.0)
        .round() as u8
}

/// CLIP 预处理：短边缩放到 target（双三次）后中心裁剪。
pub fn clip_crop(img: &Img, target: usize) -> Img {
    let scale = target as f32 / img.w.min(img.h) as f32;
    let nw = ((img.w as f32 * scale).round() as usize).max(target);
    let nh = ((img.h as f32 * scale).round() as usize).max(target);
    let r = img.resize_bicubic(nw, nh);
    let x0 = (nw - target) / 2;
    let y0 = (nh - target) / 2;
    r.crop(x0 as i32, y0 as i32, (x0 + target) as i32, (y0 + target) as i32)
        .unwrap_or_else(|| r.resize_bicubic(target, target))
}

/// 转 CHW float，按 ImageNet 均值方差归一化（CNN 头使用）。
pub fn to_chw_imagenet(img: &Img) -> Vec<f32> {
    const MEAN: [f32; 3] = [0.485, 0.456, 0.406];
    const STD: [f32; 3] = [0.229, 0.224, 0.225];
    let plane = img.w * img.h;
    let mut out = vec![0f32; 3 * plane];
    for y in 0..img.h {
        for x in 0..img.w {
            let i = (y * img.w + x) * 3;
            for c in 0..3 {
                let v = img.data[i + c] as f32 / 255.0;
                out[c * plane + y * img.w + x] = (v - MEAN[c]) / STD[c];
            }
        }
    }
    out
}

pub fn to_chw_clip(img: &Img, mean: &[f32], std: &[f32]) -> Vec<f32> {
    let plane = img.w * img.h;
    let mut out = vec![0f32; 3 * plane];
    for y in 0..img.h {
        for x in 0..img.w {
            let i = (y * img.w + x) * 3;
            for c in 0..3 {
                let v = img.data[i + c] as f32 / 255.0;
                out[c * plane + y * img.w + x] = (v - mean[c]) / std[c];
            }
        }
    }
    out
}

/// YOLO letterbox 到 size×size：保持宽高比缩放，居中填充 114 灰。
/// 返回 (CHW 归一化数据, scale, pad_x, pad_y)。
pub fn letterbox(img: &Img, size: usize) -> (Vec<f32>, f32, f32, f32) {
    let scale = (size as f32 / img.w as f32).min(size as f32 / img.h as f32);
    let nw = ((img.w as f32 * scale).round() as usize).clamp(1, size);
    let nh = ((img.h as f32 * scale).round() as usize).clamp(1, size);
    let r = if nw == img.w && nh == img.h {
        img.clone()
    } else {
        img.resize_bilinear(nw, nh)
    };
    let pad_x = (size - nw) as f32 / 2.0;
    let pad_y = (size - nh) as f32 / 2.0;
    let plane = size * size;
    let mut out = vec![114.0f32 / 255.0; 3 * plane];
    for y in 0..nh {
        for x in 0..nw {
            let src = (y * nw + x) * 3;
            let dx = x + pad_x.round() as usize;
            let dy = y + pad_y.round() as usize;
            if dx >= size || dy >= size {
                continue;
            }
            let dst = dy * size + dx;
            for c in 0..3 {
                out[c * plane + dst] = r.data[src + c] as f32 / 255.0;
            }
        }
    }
    (out, scale, pad_x, pad_y)
}

/// 按四边形裁剪文本行（OCR rec 输入），近似透视变换。
pub fn warp_crop(src: &Img, quad: &[[f64; 2]; 4]) -> Img {
    let dist = |a: [f64; 2], b: [f64; 2]| ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2)).sqrt();
    let mut w = dist(quad[0], quad[1]).max(dist(quad[2], quad[3])) as usize;
    let mut h = dist(quad[0], quad[3]).max(dist(quad[1], quad[2])) as usize;
    w = w.max(1);
    h = h.max(1);
    let mut dst = Img::new(w, h);
    let (p0, p1, p2, p3) = (quad[0], quad[1], quad[2], quad[3]);
    for y in 0..h {
        let v = (y as f64 + 0.5) / h as f64;
        for x in 0..w {
            let u = (x as f64 + 0.5) / w as f64;
            let fx = (1.0 - u) * (1.0 - v) * p0[0]
                + u * (1.0 - v) * p1[0]
                + u * v * p2[0]
                + (1.0 - u) * v * p3[0]
                - 0.5;
            let fy = (1.0 - u) * (1.0 - v) * p0[1]
                + u * (1.0 - v) * p1[1]
                + u * v * p2[1]
                + (1.0 - u) * v * p3[1]
                - 0.5;
            let i = (y * w + x) * 3;
            for c in 0..3 {
                dst.data[i + c] = sample(src, fx, fy, c);
            }
        }
    }
    if h as f64 / w as f64 >= 1.5 {
        rotate180(&dst)
    } else {
        dst
    }
}

fn rotate180(p: &Img) -> Img {
    let mut out = Img::new(p.w, p.h);
    for y in 0..p.h {
        for x in 0..p.w {
            let s = (y * p.w + x) * 3;
            let d = ((p.h - 1 - y) * p.w + (p.w - 1 - x)) * 3;
            out.data[d..d + 3].copy_from_slice(&p.data[s..s + 3]);
        }
    }
    out
}

/// rec 归一化：缩放到高度 h、右侧补零到宽度 w。
pub fn resize_norm_rec(crop: &Img, h: usize, w: usize) -> Vec<f32> {
    let mut rw = (48.0 * crop.w as f64 / crop.h.max(1) as f64).ceil() as usize;
    if rw > w {
        rw = w;
    }
    rw = rw.max(1);
    let r = crop.resize_bilinear(rw, h);
    let mut out = vec![0f32; 3 * h * w];
    for c in 0..3 {
        let base = c * h * w;
        for y in 0..h {
            for x in 0..rw {
                out[base + y * w + x] =
                    ((r.data[(y * rw + x) * 3 + c] as f32 / 255.0) - 0.5) / 0.5;
            }
        }
    }
    out
}
