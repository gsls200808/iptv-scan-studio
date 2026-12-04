use anyhow::{bail, Result};
use regex::Regex;

/// 盲扫表达式展开：把每个 (start-end) 依次替换成数字。
/// 仅当起止位数相同且起始以 0 开头时补零（与参考实现一致）。
pub fn expand(expression: &str, max: usize) -> Result<Vec<String>> {
    let re = Regex::new(r"\((\d+)-(\d+)\)")?;
    let mut ranges: Vec<(u64, u64, usize)> = Vec::new();
    for cap in re.captures_iter(expression) {
        let s = &cap[1];
        let e = &cap[2];
        let start: u64 = s.parse().unwrap_or(0);
        let end: u64 = e.parse().unwrap_or(0);
        if end < start {
            bail!("区间非法：{s}-{e}");
        }
        let pad = if s.len() == e.len() && s.starts_with('0') { s.len() } else { 0 };
        ranges.push((start, end, pad));
    }
    if ranges.is_empty() {
        bail!("表达式中未找到 (start-end) 区间");
    }
    let mut urls: Vec<String> = vec![expression.to_string()];
    for (start, end, pad) in ranges {
        let mut next = Vec::new();
        for base in &urls {
            for i in start..=end {
                let num = if pad > 0 && (i.to_string().len() <= pad) {
                    format!("{i:0width$}", width = pad)
                } else {
                    i.to_string()
                };
                next.push(replace_first(base, &re, &num));
                if next.len() > max {
                    bail!("展开数量超过上限 {max}，请缩小范围");
                }
            }
        }
        urls = next;
    }
    Ok(urls)
}

pub fn estimate(expression: &str) -> usize {
    let re = match Regex::new(r"\((\d+)-(\d+)\)") {
        Ok(r) => r,
        Err(_) => return 0,
    };
    let mut total: usize = 1;
    let mut found = false;
    for cap in re.captures_iter(expression) {
        let s: i64 = cap[1].parse().unwrap_or(0);
        let e: i64 = cap[2].parse().unwrap_or(0);
        if e < s {
            continue;
        }
        total = total.saturating_mul((e - s + 1) as usize);
        found = true;
    }
    if found {
        total
    } else {
        0
    }
}

fn replace_first(s: &str, re: &Regex, value: &str) -> String {
    if let Some(m) = re.find(s) {
        format!("{}{}{}", &s[..m.start()], value, &s[m.end()..])
    } else {
        s.to_string()
    }
}
