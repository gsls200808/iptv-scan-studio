//! 免安装单 exe 模式：资源编进可执行文件，首次运行时释放到本地数据目录。

use std::fs;
use std::path::{Path, PathBuf};

const FILES: &[(&str, &[u8])] = &[
    ("models/logo/classvec.f32", include_bytes!("../../models/logo/classvec.f32")),
    ("models/logo/clip_vision.onnx", include_bytes!("../../models/logo/clip_vision.onnx")),
    ("models/logo/head_bias.f32", include_bytes!("../../models/logo/head_bias.f32")),
    ("models/logo/head_weight.f32", include_bytes!("../../models/logo/head_weight.f32")),
    ("models/logo/hier.onnx", include_bytes!("../../models/logo/hier.onnx")),
    ("models/logo/logo_meta.json", include_bytes!("../../models/logo/logo_meta.json")),
    ("models/logo/paid.onnx", include_bytes!("../../models/logo/paid.onnx")),
    ("models/logo/textvec.f32", include_bytes!("../../models/logo/textvec.f32")),
    ("models/logo/yolo_logo.onnx", include_bytes!("../../models/logo/yolo_logo.onnx")),
    ("models/ocr/det.onnx", include_bytes!("../../models/ocr/det.onnx")),
    ("models/ocr/keys.txt", include_bytes!("../../models/ocr/keys.txt")),
    ("models/ocr/rec.onnx", include_bytes!("../../models/ocr/rec.onnx")),
    ("onnxruntime.dll", include_bytes!("../../runtime/onnxruntime.dll")),
];

/// 将内置资源释放到 `<base>/portable/<version>`，返回资源根目录。
pub fn ensure_extracted(base: &Path) -> Option<PathBuf> {
    let version = env!("CARGO_PKG_VERSION");
    let root = base.join("portable").join(version);
    if root.join(".ready").exists() {
        return Some(root);
    }

    let tmp = base.join("portable").join(format!("{version}.tmp"));
    let _ = fs::remove_dir_all(&tmp);
    for (rel, data) in FILES {
        let path = tmp.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).ok()?;
        }
        fs::write(&path, data).ok()?;
    }
    fs::write(tmp.join(".ready"), b"ok").ok()?;

    let _ = fs::remove_dir_all(&root);
    fs::rename(&tmp, &root).ok()?;
    Some(root)
}
