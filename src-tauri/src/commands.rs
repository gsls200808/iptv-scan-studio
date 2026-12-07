use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::imageutil::Img;
use crate::media;
use crate::models::Meta;
use crate::scan::{expr, playlist, validate};
use crate::state::{AppPaths, AppState, ScanItem, ScanProgress, ScanRequest, ScanSession};

const EV_PROGRESS: &str = "scan-progress";
const EV_ITEM: &str = "scan-item";

fn emit_progress(
    app: &AppHandle,
    phase: &str,
    total: usize,
    done: usize,
    valid: usize,
    invalid: usize,
    message: &str,
) {
    let _ = app.emit(
        EV_PROGRESS,
        ScanProgress {
            phase: phase.to_string(),
            total,
            done,
            valid,
            invalid,
            message: message.to_string(),
        },
    );
}

fn update_item<F: FnOnce(&mut ScanItem)>(scan: &ScanSession, id: usize, f: F) -> Option<ScanItem> {
    let mut g = scan.items.lock().ok()?;
    let it = g.get_mut(id)?;
    f(it);
    Some(it.clone())
}

fn item_snapshot(scan: &ScanSession, id: usize) -> Option<ScanItem> {
    let g = scan.items.lock().ok()?;
    g.get(id).cloned()
}

#[derive(Serialize)]
pub struct EnvInfo {
    pub ffmpeg: bool,
    pub ffmpeg_version: String,
    pub model_ready: bool,
    pub model_classes: usize,
    pub model_created_at: String,
    pub ocr_ready: bool,
    pub ort_ready: bool,
    pub models_dir: String,
    pub screenshots_dir: String,
    pub running: bool,
}

#[tauri::command]
pub fn get_env_info(state: State<'_, AppState>) -> EnvInfo {
    let p = &state.paths;
    let ver = media::ffmpeg_version();
    let meta = Meta::load(&p.models.join("logo").join("logo_meta.json")).ok();
    EnvInfo {
        ffmpeg: ver.is_some(),
        ffmpeg_version: ver.unwrap_or_default(),
        model_ready: p.models.join("logo").join("clip_vision.onnx").exists()
            && p.models.join("logo").join("logo_meta.json").exists(),
        model_classes: meta.as_ref().map(|m| m.classes.len()).unwrap_or(0),
        model_created_at: meta.as_ref().map(|m| m.created_at.clone()).unwrap_or_default(),
        ocr_ready: p.ocr.join("rec.onnx").exists() && p.ocr.join("keys.txt").exists(),
        ort_ready: p.ort.exists(),
        models_dir: p.models.display().to_string(),
        screenshots_dir: p.screenshots.display().to_string(),
        running: state.scan.is_running(),
    }
}

#[tauri::command]
pub fn estimate_expression(expression: String) -> usize {
    expr::estimate(&expression)
}

#[derive(Serialize)]
pub struct PlaylistPreview {
    pub total: usize,
    pub sample: Vec<playlist::PlaylistItem>,
}

async fn fetch_text(source: &str, ua: &str) -> Result<Vec<u8>, String> {
    let resp = reqwest::Client::builder()
        .user_agent(ua)
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?
        .get(source)
        .send()
        .await
        .map_err(|e| format!("下载播放列表失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("下载播放列表失败: HTTP {}", resp.status().as_u16()));
    }
    resp.bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("读取播放列表失败: {e}"))
}

async fn load_source_bytes(source: &str, ua: &str) -> Result<Vec<u8>, String> {
    let lower = source.to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        fetch_text(source, ua).await
    } else {
        std::fs::read(source).map_err(|e| format!("读取播放列表失败: {e}"))
    }
}

#[tauri::command]
pub async fn preview_playlist(
    source: String,
    state: State<'_, AppState>,
) -> Result<PlaylistPreview, String> {
    let bytes = load_source_bytes(&source, &state.paths.ua).await?;
    let items = playlist::parse(&bytes).map_err(|e| e.to_string())?;
    Ok(PlaylistPreview {
        total: items.len(),
        sample: items.into_iter().take(30).collect(),
    })
}

/// 汇总多个盲扫表达式 / 多个播放列表来源；返回条目与加载失败的来源说明。
async fn build_items(
    paths: &AppPaths,
    req: &ScanRequest,
) -> Result<(Vec<ScanItem>, Vec<String>), String> {
    let max = req.max_urls.unwrap_or(50_000).max(1);
    let mut entries: Vec<(String, String, String)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    if req.mode == "blind" {
        let exprs: Vec<&str> = req
            .expressions
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if exprs.is_empty() {
            return Err("请填写盲扫表达式".to_string());
        }
        for e in exprs {
            if entries.len() >= max {
                break;
            }
            match expr::expand(e, max) {
                Ok(urls) => {
                    entries.extend(urls.into_iter().map(|u| (String::new(), u, String::new())))
                }
                Err(err) => errors.push(format!("表达式 {e}: {err}")),
            }
        }
        if entries.is_empty() {
            if errors.is_empty() {
                errors.push("没有可扫描的条目".to_string());
            }
            return Err(errors.join("\n"));
        }
        let items = entries
            .into_iter()
            .take(max)
            .enumerate()
            .map(|(i, (_, u, _))| ScanItem::new(i, format!("盲扫-{}", i + 1), u, String::new()))
            .collect();
        Ok((items, errors))
    } else {
        let sources: Vec<&str> = req
            .playlist_sources
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        if sources.is_empty() {
            return Err("请选择播放列表文件或填写在线列表地址".to_string());
        }
        for src in sources {
            if entries.len() >= max {
                break;
            }
            match load_source_bytes(src, &paths.ua).await {
                Ok(bytes) => match playlist::parse(&bytes) {
                    Ok(list) => {
                        entries.extend(list.into_iter().map(|it| (it.name, it.url, it.group)))
                    }
                    Err(err) => errors.push(format!("{src}: {err}")),
                },
                Err(err) => errors.push(format!("{src}: {err}")),
            }
        }
        if entries.is_empty() {
            if errors.is_empty() {
                errors.push("没有可扫描的条目".to_string());
            }
            return Err(errors.join("\n"));
        }
        let items = entries
            .into_iter()
            .take(max)
            .enumerate()
            .map(|(i, (n, u, g))| ScanItem::new(i, n, u, g))
            .collect();
        Ok((items, errors))
    }
}

#[tauri::command]
pub async fn start_scan(
    app: AppHandle,
    state: State<'_, AppState>,
    req: ScanRequest,
) -> Result<(), String> {
    let scan = state.scan.clone();
    let engine = state.engine.clone();
    let paths = state.paths.clone();
    if scan.running.swap(true, Ordering::SeqCst) {
        return Err("已有任务正在运行".to_string());
    }
    scan.cancel.store(false, Ordering::SeqCst);

    let (items, warnings) = match build_items(&paths, &req).await {
        Ok(v) => v,
        Err(e) => {
            scan.running.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    if items.is_empty() {
        scan.running.store(false, Ordering::SeqCst);
        return Err("没有可扫描的条目".to_string());
    }
    {
        let mut g = scan.items.lock().map_err(|e| e.to_string())?;
        *g = items.clone();
    }
    let total = items.len();
    let concurrency = req.concurrency.unwrap_or(32).clamp(1, 256);
    let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(8000).clamp(500, 60_000));
    let auto_capture = req.auto_capture.unwrap_or(true);
    let auto_rec = req.auto_recognize.unwrap_or(true);
    let use_ocr = req.use_ocr.unwrap_or(true);
    let mode = req.mode.clone();
    let tag = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    tauri::async_runtime::spawn(async move {
        run_scan(
            app,
            scan,
            engine,
            paths,
            items,
            total,
            concurrency,
            timeout,
            auto_capture,
            auto_rec,
            use_ocr,
            mode,
            warnings,
            tag,
        )
        .await;
    });
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_scan(
    app: AppHandle,
    scan: Arc<ScanSession>,
    engine: Arc<crate::state::EngineHolder>,
    paths: AppPaths,
    items: Vec<ScanItem>,
    total: usize,
    concurrency: usize,
    timeout: Duration,
    auto_capture: bool,
    auto_rec: bool,
    use_ocr: bool,
    mode: String,
    warnings: Vec<String>,
    tag: u64,
) {
    let start_msg = if warnings.is_empty() {
        "正在校验直播源…".to_string()
    } else {
        format!("正在校验直播源…（{} 个来源加载失败）", warnings.len())
    };
    emit_progress(&app, "validate", total, 0, 0, 0, &start_msg);
    let sem = Arc::new(Semaphore::new(concurrency));
    let mut js: JoinSet<(usize, Result<u64, String>)> = JoinSet::new();
    for it in &items {
        let url = it.url.clone();
        let id = it.id;
        let sem = sem.clone();
        js.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let r = validate::validate(&url, timeout)
                .await
                .map_err(|e| e.to_string());
            (id, r)
        });
    }
    let mut valid_ids: Vec<usize> = Vec::new();
    let mut done = 0usize;
    let mut invalid = 0usize;
    let mut last_emit = Instant::now();
    while let Some(res) = js.join_next().await {
        if scan.cancelled() {
            js.abort_all();
            break;
        }
        match res {
            Ok((id, Ok(ms))) => {
                valid_ids.push(id);
                if let Some(item) = update_item(&scan, id, |it| {
                    it.status = "valid".to_string();
                    it.latency_ms = ms;
                }) {
                    let _ = app.emit(EV_ITEM, &item);
                }
            }
            Ok((id, Err(e))) => {
                invalid += 1;
                if let Some(item) = update_item(&scan, id, |it| {
                    it.status = "invalid".to_string();
                    it.reason = e;
                }) {
                    let _ = app.emit(EV_ITEM, &item);
                }
            }
            Err(_) => {
                invalid += 1;
            }
        }
        done += 1;
        if last_emit.elapsed().as_millis() > 120 || done == total {
            last_emit = Instant::now();
            emit_progress(&app, "validate", total, done, valid_ids.len(), invalid, "正在校验直播源…");
        }
    }
    emit_progress(&app, "validate", total, done, valid_ids.len(), invalid, "校验完成");
    if scan.cancelled() {
        emit_progress(&app, "stopped", total, done, valid_ids.len(), invalid, "已停止");
        scan.running.store(false, Ordering::SeqCst);
        return;
    }

    // 抓帧
    if auto_capture && !valid_ids.is_empty() {
        emit_progress(&app, "capture", total, done, valid_ids.len(), invalid, "正在抓取画面…");
        let cap_sem = Arc::new(Semaphore::new(6));
        let mut cjs: JoinSet<(usize, Result<Vec<PathBuf>, String>)> = JoinSet::new();
        for &id in &valid_ids {
            let Some(it) = item_snapshot(&scan, id) else { continue };
            let dir = paths.screenshots.join(format!("scan_{tag}")).join(format!("{id:05}"));
            let sem = cap_sem.clone();
            let ua = paths.ua.clone();
            cjs.spawn(async move {
                let _permit = sem.acquire_owned().await.ok();
                let r = media::capture_frames(&it.url, &dir, 3, Duration::from_secs(25), &ua)
                    .await
                    .map_err(|e| e.to_string());
                (id, r)
            });
        }
        while let Some(res) = cjs.join_next().await {
            if scan.cancelled() {
                cjs.abort_all();
                break;
            }
            if let Ok((id, r)) = res {
                match r {
                    Ok(files) => {
                        let (w, h) = files
                            .first()
                            .and_then(|p| image::image_dimensions(p).ok())
                            .unwrap_or((0, 0));
                        let quality = crate::state::quality_of_width(w).to_string();
                        if let Some(item) = update_item(&scan, id, |it| {
                            it.frames = files.iter().map(|p| p.display().to_string()).collect();
                            it.screenshot = files.first().map(|p| p.display().to_string());
                            it.width = w;
                            it.height = h;
                            it.quality = quality;
                        }) {
                            let _ = app.emit(EV_ITEM, &item);
                        }
                    }
                    Err(e) => {
                        if let Some(item) = update_item(&scan, id, |it| {
                            it.note = format!("截图失败: {e}");
                        }) {
                            let _ = app.emit(EV_ITEM, &item);
                        }
                    }
                }
            }
        }
    }

    // 识别
    if auto_rec {
        let rec_ids: Vec<usize> = valid_ids
            .iter()
            .cloned()
            .filter(|id| item_snapshot(&scan, *id).map(|i| i.frames.len() >= 2).unwrap_or(false))
            .collect();
        if !rec_ids.is_empty() {
            emit_progress(&app, "recognize", total, done, valid_ids.len(), invalid, "正在加载识别模型…");
            let eng = {
                let e = engine.clone();
                let p = paths.clone();
                match tokio::task::spawn_blocking(move || e.ensure(&p)).await {
                    Ok(Ok(e)) => Some(e),
                    Ok(Err(msg)) => {
                        emit_progress(&app, "recognize", total, done, valid_ids.len(), invalid, &msg);
                        None
                    }
                    Err(_) => None,
                }
            };
            if let Some(eng) = eng {
                let mut rec_done = 0usize;
                for id in &rec_ids {
                    if scan.cancelled() {
                        break;
                    }
                    let Some(item) = item_snapshot(&scan, *id) else { continue };
                    let frames = item.frames.clone();
                    let e2 = eng.clone();
                    let res = tokio::task::spawn_blocking(move || {
                        let imgs: Vec<Img> = frames
                            .iter()
                            .filter_map(|p| Img::from_path(Path::new(p)).ok())
                            .collect();
                        if imgs.len() < 2 {
                            return Err("可用帧不足".to_string());
                        }
                        Ok(e2.recognize_frames(&imgs, use_ocr))
                    })
                    .await;
                    match res {
                        Ok(Ok(r)) => {
                            let ch = r.channel.clone();
                            let conf = r.confidence;
                            let corrected = if mode == "playlist" {
                                ch.as_deref().and_then(|c| suggest_correction(&item.name, c, conf))
                            } else {
                                None
                            };
                            if let Some(updated) = update_item(&scan, *id, |it| {
                                it.recognized = ch.filter(|_| r.decision == "known");
                                it.confidence = conf;
                                it.margin = r.margin;
                                it.source = r.source.clone();
                                it.topk = r.topk.clone();
                                it.corrected = corrected;
                                if !r.note.is_empty() {
                                    it.note = r.note.clone();
                                }
                            }) {
                                let _ = app.emit(EV_ITEM, &updated);
                            }
                        }
                        Ok(Err(e)) => {
                            update_item(&scan, *id, |it| it.note = format!("识别失败: {e}"));
                        }
                        Err(e) => {
                            update_item(&scan, *id, |it| it.note = format!("识别任务失败: {e}"));
                        }
                    }
                    rec_done += 1;
                    emit_progress(
                        &app,
                        "recognize",
                        total,
                        done,
                        valid_ids.len(),
                        invalid,
                        &format!("正在识别频道名 {rec_done}/{}", rec_ids.len()),
                    );
                }
            }
        }
    }

    let phase = if scan.cancelled() { "stopped" } else { "done" };
    let msg = if scan.cancelled() { "已停止" } else { "全部完成" };
    emit_progress(&app, phase, total, done, valid_ids.len(), invalid, msg);
    scan.running.store(false, Ordering::SeqCst);
}

fn normalize_name(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_uppercase())
        .collect()
}

fn suggest_correction(original: &str, recognized: &str, conf: f32) -> Option<String> {
    if conf < 0.45 {
        return None;
    }
    let a = normalize_name(original);
    let b = normalize_name(recognized);
    if a.is_empty() || b.is_empty() || a == b || a.contains(&b) || b.contains(&a) {
        return None;
    }
    Some(recognized.to_string())
}

#[tauri::command]
pub fn stop_scan(state: State<'_, AppState>) {
    state.scan.stop();
}

#[tauri::command]
pub fn get_results(state: State<'_, AppState>) -> Vec<ScanItem> {
    state.scan.items.lock().map(|g| g.clone()).unwrap_or_default()
}

/// 手动编辑单个频道的名称；传入空字符串表示清除手动名称。
#[tauri::command]
pub fn rename_item(
    app: AppHandle,
    state: State<'_, AppState>,
    id: usize,
    name: String,
) -> Result<ScanItem, String> {
    let name = name.trim().to_string();
    let updated = update_item(&state.scan, id, |it| {
        it.manual_name = if name.is_empty() { None } else { Some(name.clone()) };
        it.corrected = None;
    })
    .ok_or_else(|| "频道不存在".to_string())?;
    let _ = app.emit(EV_ITEM, &updated);
    Ok(updated)
}

/// 对选中的频道重新抓帧并识别（recapture=false 时只重跑识别）。
#[tauri::command]
pub async fn recognize_items(
    app: AppHandle,
    state: State<'_, AppState>,
    ids: Vec<usize>,
    recapture: bool,
    use_ocr: bool,
) -> Result<usize, String> {
    let scan = state.scan.clone();
    let engine = state.engine.clone();
    let paths = state.paths.clone();
    if scan.running.swap(true, Ordering::SeqCst) {
        return Err("已有任务正在运行".to_string());
    }
    scan.cancel.store(false, Ordering::SeqCst);

    let targets = match scan.items.lock() {
        Ok(g) => ids
            .iter()
            .filter_map(|&id| g.get(id).map(|it| (id, it.url.clone(), it.name.clone())))
            .collect::<Vec<_>>(),
        Err(e) => {
            scan.running.store(false, Ordering::SeqCst);
            return Err(e.to_string());
        }
    };
    if targets.is_empty() {
        scan.running.store(false, Ordering::SeqCst);
        return Err("没有可重新识别的频道".to_string());
    }
    let total = targets.len();
    let app_task = app.clone();
    tauri::async_runtime::spawn(async move {
        run_recognize(app_task, scan, engine, paths, targets, recapture, use_ocr).await;
    });
    Ok(total)
}

#[allow(clippy::too_many_arguments)]
async fn run_recognize(
    app: AppHandle,
    scan: Arc<ScanSession>,
    engine: Arc<crate::state::EngineHolder>,
    paths: AppPaths,
    targets: Vec<(usize, String, String)>,
    recapture: bool,
    use_ocr: bool,
) {
    let total = targets.len();
    emit_progress(&app, "recognize", total, 0, 0, 0, "正在加载识别模型…");
    let eng = {
        let e = engine.clone();
        let p = paths.clone();
        match tokio::task::spawn_blocking(move || e.ensure(&p)).await {
            Ok(Ok(e)) => Some(e),
            Ok(Err(msg)) => {
                emit_progress(&app, "recognize", total, 0, 0, 0, &msg);
                None
            }
            Err(_) => None,
        }
    };
    let Some(eng) = eng else {
        emit_progress(&app, "done", total, 0, 0, 0, "识别模型加载失败");
        scan.running.store(false, Ordering::SeqCst);
        return;
    };

    let tag = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let sem = Arc::new(Semaphore::new(3));
    let mut js: JoinSet<(usize, Result<(), String>)> = JoinSet::new();
    for (id, url, name) in targets {
        let sem = sem.clone();
        let eng = eng.clone();
        let scan2 = scan.clone();
        let paths = paths.clone();
        let app2 = app.clone();
        js.spawn(async move {
            let _permit = sem.acquire_owned().await.ok();
            let r = recognize_one(
                &app2, &scan2, &eng, &paths, id, &url, &name, recapture, use_ocr, tag,
            )
            .await;
            (id, r)
        });
    }
    let mut done = 0usize;
    while let Some(res) = js.join_next().await {
        if scan.cancelled() {
            js.abort_all();
            break;
        }
        done += 1;
        if let Ok((id, Err(e))) = &res {
            if let Some(item) = update_item(&scan, *id, |it| it.note = format!("重新识别失败: {e}")) {
                let _ = app.emit(EV_ITEM, &item);
            }
        }
        emit_progress(
            &app,
            "recognize",
            total,
            done,
            0,
            0,
            &format!("正在重新识别频道名 {done}/{total}"),
        );
    }
    let phase = if scan.cancelled() { "stopped" } else { "done" };
    let msg = if scan.cancelled() { "已停止" } else { "重新识别完成" };
    emit_progress(&app, phase, total, done, 0, 0, msg);
    scan.running.store(false, Ordering::SeqCst);
}

#[allow(clippy::too_many_arguments)]
async fn recognize_one(
    app: &AppHandle,
    scan: &ScanSession,
    engine: &Arc<crate::infer::LogoEngine>,
    paths: &AppPaths,
    id: usize,
    url: &str,
    original_name: &str,
    recapture: bool,
    use_ocr: bool,
    tag: u64,
) -> Result<(), String> {
    let mut frames: Vec<PathBuf> = Vec::new();
    if recapture {
        let dir = paths.screenshots.join(format!("scan_{tag}")).join(format!("{id:05}"));
        match media::capture_frames(url, &dir, 3, Duration::from_secs(25), &paths.ua).await {
            Ok(files) => {
                frames = files.clone();
                let (w, h) = files
                    .first()
                    .and_then(|p| image::image_dimensions(p).ok())
                    .unwrap_or((0, 0));
                let quality = crate::state::quality_of_width(w).to_string();
                if let Some(item) = update_item(scan, id, |it| {
                    it.frames = files.iter().map(|p| p.display().to_string()).collect();
                    it.screenshot = files.first().map(|p| p.display().to_string());
                    it.width = w;
                    it.height = h;
                    it.quality = quality;
                    if it.status != "valid" {
                        it.status = "valid".to_string();
                        it.reason.clear();
                    }
                }) {
                    let _ = app.emit(EV_ITEM, &item);
                }
            }
            Err(e) => {
                if let Some(item) = update_item(scan, id, |it| it.note = format!("重新抓帧失败: {e}")) {
                    let _ = app.emit(EV_ITEM, &item);
                }
            }
        }
    }
    if frames.is_empty() {
        if let Some(it) = item_snapshot(scan, id) {
            frames = it.frames.iter().map(PathBuf::from).collect();
        }
    }
    if frames.len() < 2 {
        return Err("可用帧不足 2 张".to_string());
    }
    let eng = engine.clone();
    let res = tokio::task::spawn_blocking(move || {
        let imgs: Vec<Img> = frames.iter().filter_map(|p| Img::from_path(p).ok()).collect();
        if imgs.len() < 2 {
            return Err("可用帧解码不足".to_string());
        }
        Ok(eng.recognize_frames(&imgs, use_ocr))
    })
    .await;
    match res {
        Ok(Ok(r)) => {
            let ch = r.channel.clone();
            let conf = r.confidence;
            let corrected = ch
                .as_deref()
                .filter(|_| !original_name.is_empty() && !original_name.starts_with("盲扫-"))
                .and_then(|c| suggest_correction(original_name, c, conf));
            if let Some(item) = update_item(scan, id, |it| {
                it.recognized = ch.filter(|_| r.decision == "known");
                it.confidence = conf;
                it.margin = r.margin;
                it.source = r.source.clone();
                it.topk = r.topk.clone();
                it.corrected = corrected;
                it.note = r.note.clone();
            }) {
                let _ = app.emit(EV_ITEM, &item);
            }
            Ok(())
        }
        Ok(Err(e)) => Err(e),
        Err(e) => Err(format!("识别任务失败: {e}")),
    }
}


#[tauri::command]
pub fn export_playlist(
    path: String,
    only_valid: bool,
    prefer_recognized: bool,
    qualities: Vec<String>,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let items = state.scan.items.lock().map_err(|e| e.to_string())?.clone();
    let mut out = String::from("#EXTM3U\n");
    let mut count = 0usize;
    for it in items {
        if only_valid && it.status != "valid" {
            continue;
        }
        if !qualities.is_empty() && !qualities.iter().any(|q| q == &it.quality) {
            continue;
        }
        // 名称优先级：手动名 > 识别名/原名（按导出选项）> 原名
        let name = if let Some(manual) = it.manual_name.clone() {
            manual
        } else if prefer_recognized || it.name.trim().is_empty() || it.name.starts_with("盲扫-") {
            // 保留原名模式下，盲扫自动名（盲扫-N）无意义，仍回退到识别名
            it.recognized.clone().unwrap_or_else(|| it.name.clone())
        } else {
            it.name.clone()
        };
        // 仅保留原始列表自带的分组，不再输出 #EXTGRP；无分组则不带 group-title
        let group = it.group.trim();
        if group.is_empty() {
            out.push_str(&format!("#EXTINF:-1,{}\n{}\n", name, it.url));
        } else {
            out.push_str(&format!(
                "#EXTINF:-1 group-title=\"{}\",{}\n{}\n",
                group, name, it.url
            ));
        }
        count += 1;
    }
    std::fs::write(&path, out).map_err(|e| format!("写入文件失败: {e}"))?;
    Ok(count)
}

/// 搜索局域网内的 DLNA 播放设备（MediaRenderer）。
#[tauri::command]
pub async fn dlna_discover(timeout_ms: Option<u64>) -> Result<Vec<crate::dlna::DlnaDevice>, String> {
    let timeout = Duration::from_millis(timeout_ms.unwrap_or(2500).clamp(500, 8000));
    Ok(crate::dlna::discover(timeout).await)
}

/// 推流到指定设备。mode 为 direct（直推源地址）或 relay（本地中转）。
#[tauri::command]
pub async fn dlna_push(
    url: String,
    mode: String,
    device: crate::dlna::DlnaDevice,
    title: String,
) -> Result<crate::dlna::PushResult, String> {
    crate::dlna::push(&url, &mode, &device, &title).await
}

#[derive(serde::Serialize)]
pub struct CastServerInfo {
    pub port: u16,
    pub origin: String,
    pub playlist_url: String,
    /// 手机侧 DLNA 列表里显示的名称
    pub renderer_name: String,
    /// 设备描述地址，可用来确认接收端是否在线
    pub description_url: String,
    /// SSDP 是否监听成功（false 时手机搜不到本机）
    pub renderer_ready: bool,
    /// 最近收到的 M-SEARCH / HTTP / SOAP 请求，便于排查手机端兼容性
    pub diagnostics: Vec<crate::dlna::DlnaDiag>,
}

/// 伪 DLNA 服务信息（地址可通过 /m3u 获取实时播放列表）。
#[tauri::command]
pub async fn cast_server_info() -> Result<CastServerInfo, String> {
    let port = crate::dlna::ensure_server()
        .await
        .map_err(|e| e.to_string())?;
    // 接收端只在点开「投屏记录」时启动（仅一次），不随程序启动
    crate::dlna::start_renderer(port);
    let ip = crate::dlna::default_local_ip()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let origin = format!("http://{ip}:{port}");
    Ok(CastServerInfo {
        port,
        description_url: format!("{origin}/dlna/description.xml"),
        renderer_name: crate::dlna::renderer_name().to_string(),
        renderer_ready: crate::dlna::renderer_ready(),
        playlist_url: format!("{origin}/m3u"),
        diagnostics: crate::dlna::diagnostics(),
        origin,
    })
}

#[tauri::command]
pub fn cast_log() -> Vec<crate::castlog::CastEntry> {
    crate::castlog::entries()
}

#[tauri::command]
pub fn cast_clear() {
    crate::castlog::clear();
}

#[tauri::command]
pub fn cast_export(path: String) -> Result<usize, String> {
    let items = crate::castlog::entries();
    if items.is_empty() {
        return Err("暂无推流记录".to_string());
    }
    let text = crate::castlog::to_m3u(&items);
    std::fs::write(&path, text).map_err(|e| format!("写入文件失败: {e}"))?;
    Ok(items.len())
}
