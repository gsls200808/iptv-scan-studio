use anyhow::{bail, Result};
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
pub struct PlaylistItem {
    pub name: String,
    pub url: String,
    pub group: String,
}

fn decode_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            let (cow, _, _) = encoding_rs::GBK.decode(bytes);
            cow.into_owned()
        }
    }
}

fn is_stream_line(line: &str) -> bool {
    ["http://", "https://", "rtsp://", "rtmp://", "rtp://", "udp://", "rtp2://"]
        .iter()
        .any(|p| line.starts_with(p))
}

/// 解析 m3u / txt / pls，自动识别格式。
pub fn parse(bytes: &[u8]) -> Result<Vec<PlaylistItem>> {
    let text = decode_text(bytes);
    let fmt = detect(&text);
    let items = match fmt.as_str() {
        "m3u" => parse_m3u(&text),
        "pls" => parse_pls(&text),
        _ => parse_txt(&text),
    };
    if items.is_empty() {
        bail!("未解析到任何频道（格式：{fmt}）");
    }
    Ok(items)
}

pub fn detect(text: &str) -> String {
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() {
            continue;
        }
        if l.starts_with("#EXTM3U") {
            return "m3u".to_string();
        }
        if l.starts_with("[playlist]") {
            return "pls".to_string();
        }
        break;
    }
    "txt".to_string()
}

fn parse_m3u(text: &str) -> Vec<PlaylistItem> {
    let re = regex::Regex::new(r#"group-title="([^"]*)""#).ok();
    let mut out = Vec::new();
    let mut name = String::new();
    let mut group = String::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(rest) = l.strip_prefix("#EXTINF:") {
            group.clear();
            if let Some(r) = &re {
                if let Some(c) = r.captures(rest) {
                    group = c[1].to_string();
                }
            }
            name = match rest.rfind(',') {
                Some(i) if i + 1 < rest.len() => rest[i + 1..].trim().to_string(),
                _ => "未知频道".to_string(),
            };
        } else if is_stream_line(l) {
            out.push(PlaylistItem {
                name: if name.is_empty() { l.to_string() } else { name.clone() },
                url: l.to_string(),
                group: group.clone(),
            });
            name.clear();
            group.clear();
        }
    }
    out
}

fn parse_txt(text: &str) -> Vec<PlaylistItem> {
    let mut out = Vec::new();
    let mut group = String::new();
    for line in text.lines() {
        let l = line.trim().trim_start_matches('\u{feff}');
        if l.is_empty() || l.starts_with('#') && !l.contains("#genre#") {
            continue;
        }
        if l.ends_with("#genre#") {
            group = l.split(',').next().unwrap_or("").trim().to_string();
            continue;
        }
        if let Some((name, url)) = l.split_once(',') {
            let url = url.trim();
            if is_stream_line(url) {
                out.push(PlaylistItem {
                    name: name.trim().to_string(),
                    url: url.to_string(),
                    group: group.clone(),
                });
            }
        }
    }
    out
}

fn parse_pls(text: &str) -> Vec<PlaylistItem> {
    use std::collections::HashMap;
    let mut urls: HashMap<usize, String> = HashMap::new();
    let mut titles: HashMap<usize, String> = HashMap::new();
    for line in text.lines() {
        let l = line.trim();
        if let Some(v) = l.strip_prefix("File") {
            if let Some((idx, url)) = v.split_once('=') {
                if let Ok(i) = idx.parse::<usize>() {
                    urls.insert(i, url.trim().to_string());
                }
            }
        } else if let Some(v) = l.strip_prefix("Title") {
            if let Some((idx, title)) = v.split_once('=') {
                if let Ok(i) = idx.parse::<usize>() {
                    titles.insert(i, title.trim().to_string());
                }
            }
        }
    }
    let mut keys: Vec<usize> = urls.keys().cloned().collect();
    keys.sort_unstable();
    keys.into_iter()
        .filter_map(|i| {
            urls.get(&i).map(|u| PlaylistItem {
                name: titles.get(&i).cloned().unwrap_or_else(|| u.clone()),
                url: u.clone(),
                group: String::new(),
            })
        })
        .collect()
}
