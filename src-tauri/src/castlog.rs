use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

/// 记录来源：只记录手机投屏到本机的条目。
pub const ORIGIN_IN: &str = "in";

/// 一次成功投屏记录。
#[derive(Serialize, Clone)]
pub struct CastEntry {
    pub id: u64,
    pub origin: String,
    pub name: String,
    pub url: String,
    pub play_url: String,
    pub mode: String,
    pub device: String,
    pub created_at: u64,
}

fn store() -> &'static Mutex<Vec<CastEntry>> {
    static STORE: OnceLock<Mutex<Vec<CastEntry>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(Vec::new()))
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// 记录一次被投屏（手机把视频投到本机），同名同地址去重后追加到末尾。
pub fn record_in(name: &str, url: &str, device: &str) -> CastEntry {
    let entry = CastEntry {
        id: next_id(),
        origin: ORIGIN_IN.to_string(),
        name: name.to_string(),
        url: url.to_string(),
        play_url: url.to_string(),
        mode: "receive".to_string(),
        device: device.to_string(),
        created_at: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0),
    };
    if let Ok(mut guard) = store().lock() {
        guard.retain(|e| !(e.url == entry.url && e.name == entry.name && e.origin == entry.origin));
        guard.push(entry.clone());
        if guard.len() > 500 {
            let drop_n = guard.len() - 500;
            guard.drain(0..drop_n);
        }
    }
    entry
}

pub fn entries() -> Vec<CastEntry> {
    store().lock().map(|g| g.clone()).unwrap_or_default()
}

pub fn clear() {
    if let Ok(mut g) = store().lock() {
        g.clear();
    }
}

pub fn to_m3u(items: &[CastEntry]) -> String {
    let mut out = String::from("#EXTM3U\n");
    for e in items {
        out.push_str(&format!("#EXTINF:-1,{}\n{}\n", sanitize(&e.name), e.play_url));
    }
    out
}

fn sanitize(name: &str) -> String {
    let cleaned = name.replace(['\r', '\n'], " ");
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "未命名频道".to_string()
    } else {
        trimmed.to_string()
    }
}
