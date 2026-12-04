use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

use crate::infer::{LogoEngine, TopK};

#[derive(Deserialize, Clone, Debug)]
pub struct ScanRequest {
    pub mode: String,
    #[serde(default)]
    pub expressions: Vec<String>,
    #[serde(default)]
    pub playlist_sources: Vec<String>,
    pub concurrency: Option<usize>,
    pub timeout_ms: Option<u64>,
    pub max_urls: Option<usize>,
    pub auto_capture: Option<bool>,
    pub auto_recognize: Option<bool>,
    pub use_ocr: Option<bool>,
}

#[derive(Serialize, Clone, Debug)]
pub struct ScanItem {
    pub id: usize,
    pub name: String,
    pub manual_name: Option<String>,
    pub url: String,
    pub group: String,
    pub status: String,
    pub reason: String,
    pub latency_ms: u64,
    pub screenshot: Option<String>,
    pub frames: Vec<String>,
    pub recognized: Option<String>,
    pub confidence: f32,
    pub margin: f32,
    pub source: String,
    pub corrected: Option<String>,
    pub topk: Vec<TopK>,
    pub note: String,
}

impl ScanItem {
    pub fn new(id: usize, name: String, url: String, group: String) -> Self {
        Self {
            id,
            name,
            manual_name: None,
            url,
            group,
            status: "pending".to_string(),
            reason: String::new(),
            latency_ms: 0,
            screenshot: None,
            frames: Vec::new(),
            recognized: None,
            confidence: 0.0,
            margin: 0.0,
            source: String::new(),
            corrected: None,
            topk: Vec::new(),
            note: String::new(),
        }
    }
}

#[derive(Serialize, Clone)]
pub struct ScanProgress {
    pub phase: String,
    pub total: usize,
    pub done: usize,
    pub valid: usize,
    pub invalid: usize,
    pub message: String,
}

#[derive(Clone)]
pub struct AppPaths {
    pub models: PathBuf,
    pub ocr: PathBuf,
    pub ort: PathBuf,
    pub screenshots: PathBuf,
    pub ua: String,
}

#[cfg(target_os = "windows")]
const ORT_NAMES: &[&str] = &["onnxruntime.dll"];
#[cfg(target_os = "linux")]
const ORT_NAMES: &[&str] = &["libonnxruntime.so", "libonnxruntime.so.1", "onnxruntime.so"];
#[cfg(target_os = "macos")]
const ORT_NAMES: &[&str] = &["libonnxruntime.dylib", "onnxruntime.dylib"];
#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
const ORT_NAMES: &[&str] = &["onnxruntime.dll"];

impl AppPaths {
    pub fn resolve(app: &AppHandle) -> Self {
        let dev_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|x| x.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."));
        let res_dir = app.path().resource_dir().ok();

        // 免安装单 exe：首次运行把内置模型与运行库释放到本地数据目录
        let embedded = {
            #[cfg(feature = "portable")]
            {
                app.path()
                    .app_local_data_dir()
                    .ok()
                    .and_then(|d| crate::embedded::ensure_extracted(&d))
            }
            #[cfg(not(feature = "portable"))]
            {
                None
            }
        };

        let mut model_cands: Vec<PathBuf> = Vec::new();
        if let Some(root) = &embedded {
            model_cands.push(root.join("models"));
        }
        model_cands.push(exe_dir.join("models"));
        model_cands.push(res_dir.clone().unwrap_or_default().join("models"));
        model_cands.push(dev_root.join("models"));
        let models = first_existing(&model_cands).unwrap_or_else(|| dev_root.join("models"));
        let ocr = models.join("ocr");
        // 各平台 ONNX Runtime 库名不同，依次在程序目录、资源目录和开发目录中查找
        let mut ort_cands: Vec<PathBuf> = Vec::new();
        if let Some(root) = &embedded {
            for name in ORT_NAMES {
                ort_cands.push(root.join(name));
            }
        }
        for name in ORT_NAMES {
            ort_cands.push(exe_dir.join(name));
            if let Some(res) = &res_dir {
                ort_cands.push(res.join(name));
                ort_cands.push(res.join("runtime").join(name));
                ort_cands.push(res.join("resources").join(name));
            }
            ort_cands.push(dev_root.join("runtime").join(name));
        }
        let ort = first_existing(&ort_cands)
            .unwrap_or_else(|| dev_root.join("runtime").join(ORT_NAMES[0]));
        let screenshots = app
            .path()
            .app_data_dir()
            .unwrap_or_else(|_| dev_root.join("data"))
            .join("scans");
        Self {
            models,
            ocr,
            ort,
            screenshots,
            ua: crate::scan::validate::DEFAULT_UA.to_string(),
        }
    }
}

fn first_existing(cands: &[PathBuf]) -> Option<PathBuf> {
    cands.iter().find(|p| p.exists()).cloned()
}

pub struct EngineHolder {
    inner: Mutex<Option<Arc<LogoEngine>>>,
}

impl EngineHolder {
    pub fn new() -> Self {
        Self { inner: Mutex::new(None) }
    }

    pub fn ensure(&self, paths: &AppPaths) -> Result<Arc<LogoEngine>, String> {
        {
            let g = self.inner.lock().map_err(|e| e.to_string())?;
            if let Some(e) = g.as_ref() {
                return Ok(e.clone());
            }
        }
        if !paths.models.join("logo").join("clip_vision.onnx").exists() {
            return Err(format!("模型文件缺失：{}", paths.models.join("logo").display()));
        }
        if !paths.ort.exists() {
            return Err(format!("ONNX Runtime 缺失：{}", paths.ort.display()));
        }
        let eng = LogoEngine::new(&paths.models.join("logo"), &paths.ocr, &paths.ort)
            .map_err(|e| format!("加载识别模型失败: {e:#}"))?;
        let arc = Arc::new(eng);
        let mut g = self.inner.lock().map_err(|e| e.to_string())?;
        *g = Some(arc.clone());
        Ok(arc)
    }
}

pub struct ScanSession {
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub items: Mutex<Vec<ScanItem>>,
}

impl ScanSession {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            items: Mutex::new(Vec::new()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    pub fn stop(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}

pub struct AppState {
    pub paths: AppPaths,
    pub engine: Arc<EngineHolder>,
    pub scan: Arc<ScanSession>,
}

impl AppState {
    pub fn new(paths: AppPaths) -> Self {
        Self {
            paths,
            engine: Arc::new(EngineHolder::new()),
            scan: Arc::new(ScanSession::new()),
        }
    }
}
