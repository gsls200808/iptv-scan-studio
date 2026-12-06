use anyhow::{bail, Result};
use regex::Regex;

/// 一段区间的解析结果：起始、结束、是否十六进制、补零宽度。
struct RangeSpec {
    start: u64,
    end: u64,
    hex: bool,
    pad: usize,
}

fn range_regex() -> Result<Regex> {
    Ok(Regex::new(r"\(([0-9a-fA-F]+)-([0-9a-fA-F]+)\)")?)
}

/// 解析一段区间；两端无法按数字解析时返回 None（保留 URL 中的普通括号）。
/// 任一端含 a-f 字母按十六进制处理，两端都是纯数字时按十进制处理。
fn parse_range(s: &str, e: &str) -> Result<Option<RangeSpec>> {
    let hex = s.chars().chain(e.chars()).any(|c| c.is_ascii_alphabetic());
    let radix = if hex { 16 } else { 10 };
    let (start, end) = match (u64::from_str_radix(s, radix), u64::from_str_radix(e, radix)) {
        (Ok(a), Ok(b)) => (a, b),
        _ => return Ok(None),
    };
    if end < start {
        bail!("区间非法：{s}-{e}");
    }
    let pad = if s.len() == e.len() && s.starts_with('0') { s.len() } else { 0 };
    Ok(Some(RangeSpec { start, end, hex, pad }))
}

fn format_value(value: u64, hex: bool, pad: usize) -> String {
    if hex {
        if pad > 0 {
            format!("{:0width$x}", value, width = pad)
        } else {
            format!("{value:x}")
        }
    } else if pad > 0 {
        format!("{:0width$}", value, width = pad)
    } else {
        value.to_string()
    }
}

/// 盲扫表达式展开：把每个 (start-end) 依次替换成对应数字。
/// 支持多段区间（笛卡尔积，先匹配先展开）与 (0-f) 形式的十六进制循环。
/// 仅当起止位数相同且起始以 0 开头时补零（与参考实现一致）。
pub fn expand(expression: &str, max: usize) -> Result<Vec<String>> {
    let re = range_regex()?;
    let mut ranges: Vec<RangeSpec> = Vec::new();
    for cap in re.captures_iter(expression) {
        if let Some(r) = parse_range(&cap[1], &cap[2])? {
            ranges.push(r);
        }
    }
    if ranges.is_empty() {
        bail!("表达式中未找到 (start-end) 区间");
    }
    let mut urls: Vec<String> = vec![expression.to_string()];
    for r in ranges {
        let mut next = Vec::new();
        for base in &urls {
            for i in r.start..=r.end {
                let num = format_value(i, r.hex, r.pad);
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
    let re = match range_regex() {
        Ok(r) => r,
        Err(_) => return 0,
    };
    let mut total: usize = 1;
    let mut found = false;
    for cap in re.captures_iter(expression) {
        let spec = match parse_range(&cap[1], &cap[2]) {
            Ok(Some(s)) => s,
            _ => continue,
        };
        total = total.saturating_mul((spec.end - spec.start + 1) as usize);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_two_variables() {
        let urls = expand("http://h/(1-2)/(a-b)", 100).unwrap();
        assert_eq!(urls.len(), 4);
        assert_eq!(urls[0], "http://h/1/a");
        assert_eq!(urls[3], "http://h/2/b");
    }

    #[test]
    fn expands_decimal_and_hex() {
        let urls = expand("http://h/(0-1)/(0-f)", 100).unwrap();
        assert_eq!(urls.len(), 32);
        assert_eq!(urls[0], "http://h/0/0");
        assert_eq!(urls[31], "http://h/1/f");
    }

    #[test]
    fn pads_hex_and_decimal() {
        let urls = expand("http://h/(00-02)/(0a-0c)", 100).unwrap();
        assert_eq!(urls.len(), 9);
        assert_eq!(urls[0], "http://h/00/0a");
        assert_eq!(urls[8], "http://h/02/0c");
    }

    #[test]
    fn estimate_counts_both_variables() {
        assert_eq!(estimate("http://h/(1-2)/(a-b)"), 4);
        assert_eq!(estimate("http://h/(0-f)"), 16);
        assert_eq!(estimate("http://h/(1-10).m3u8"), 10);
    }
}
