//! 转写按 CTC 连续非空白帧解码。指定文本走独立的单调路径，不能以文本均分伪装实听。
use super::{model::EditorError, words::Word};
use serde_json::{json, Value};
use std::collections::BTreeMap;
type Result<T> = std::result::Result<T, EditorError>;
fn bad() -> EditorError {
    EditorError::invalid_input("对齐输入或声学输出无效，保留原字幕")
}
fn token(logits: &[f32]) -> usize {
    logits
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map(|v| v.0)
        .unwrap_or(0)
}
fn normalized(s: &str) -> String {
    s.chars()
        .filter_map(|c| {
            if c == '▁' || c.is_whitespace() || "。，、！？,.!?:：；;“”‘’".contains(c)
            {
                return None;
            }
            Some(match c {
                '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32)?,
                '零' | '〇' => '0',
                '一' => '1',
                '二' => '2',
                '三' => '3',
                '四' => '4',
                '五' => '5',
                '六' => '6',
                '七' => '7',
                '八' => '8',
                '九' => '9',
                _ => c.to_ascii_lowercase(),
            })
        })
        .collect()
}
pub(super) fn tokenize(text: &str, vocab: &[String]) -> Result<Vec<usize>> {
    if text.chars().count() > 2048 {
        return Err(bad());
    }
    let mut table = BTreeMap::<String, usize>::new();
    for (i, t) in vocab.iter().enumerate().skip(1) {
        if t.is_empty() || t.starts_with('<') || t.len() > 96 {
            continue;
        }
        table.entry(t.to_ascii_lowercase()).or_insert(i);
    }
    let mut ids = vec![];
    for part in text.split(|c: char| c.is_whitespace() || "。，、！？,.!?:：；;“”‘’".contains(c))
    {
        if part.is_empty() {
            continue;
        }
        let part: String = part
            .chars()
            .map(|c| match c {
                '０'..='９' => char::from_u32(c as u32 - '０' as u32 + '0' as u32).unwrap_or(c),
                _ => c.to_ascii_lowercase(),
            })
            .collect();
        // 从后向前选择能完整覆盖后缀的切分。人名重叠前缀不能导致合法路径漏词。
        let mut next = vec![None; part.len() + 1];
        let mut cost = vec![usize::MAX; part.len() + 1];
        cost[part.len()] = 0;
        for (start, _) in part.char_indices().rev() {
            for (i, c) in part[start..].char_indices() {
                let end = start + i + c.len_utf8();
                if end - start > 96 {
                    break;
                }
                if cost[end] == usize::MAX {
                    continue;
                }
                let key = &part[start..end];
                let id = if start == 0 {
                    table.get(&format!("▁{key}")).or_else(|| table.get(key))
                } else {
                    table.get(key)
                };
                if let Some(&id) = id {
                    if cost[end] + 1 <= cost[start] {
                        cost[start] = cost[end] + 1;
                        next[start] = Some((id, end));
                    }
                }
            }
        }
        let mut pos = 0;
        while pos < part.len() {
            let Some((id, end)) = next[pos] else {
                return Err(EditorError::invalid_input(
                    "指定文本含词表外字符，请逐项核对后再对齐",
                ));
            };
            ids.push(id);
            pos = end;
            if ids.len() > 512 {
                return Err(bad());
            }
        }
    }
    if ids.is_empty() {
        return Err(bad());
    }
    Ok(ids)
}
/// 以空白分隔重复词。只累计合法的停留、前进一步和跨空白转移。
fn force(frames: &[f32], width: usize, target: &[usize]) -> Result<Vec<(usize, usize)>> {
    let n = frames.len() / width;
    if target.is_empty() || target.len() > n || target.iter().any(|&k| k == 0 || k >= width) {
        return Err(bad());
    }
    let states = target.len() * 2 + 1;
    let sym = |s: usize| if s % 2 == 0 { 0 } else { target[s / 2] };
    let mut prev = vec![f32::NEG_INFINITY; states];
    prev[0] = 0.;
    let mut parent = vec![0u8; states * n];
    for (t, frame) in frames.chunks_exact(width).enumerate() {
        let mut row = vec![f32::NEG_INFINITY; states];
        for s in 0..states {
            let mut from = s;
            if s > 0 && prev[s - 1] > prev[from] {
                from = s - 1
            }
            if s > 1 && s % 2 == 1 && sym(s - 2) != sym(s) && prev[s - 2] > prev[from] {
                from = s - 2
            }
            row[s] = prev[from] + frame[sym(s)];
            parent[t * states + s] = (s - from) as u8;
        }
        prev = row;
    }
    let mut state = states - 1;
    if prev[state - 1] > prev[state] {
        state -= 1
    }
    if !prev[state].is_finite() {
        return Err(bad());
    }
    let mut spans = vec![(usize::MAX, 0); target.len()];
    for t in (0..n).rev() {
        if state % 2 != 0 {
            let span = &mut spans[state / 2];
            span.0 = t;
            span.1 = span.1.max(t + 1);
        }
        state -= parent[t * states + state] as usize;
    }
    if spans.iter().any(|(a, b)| a >= b) {
        return Err(bad());
    }
    Ok(spans)
}
pub(super) fn differences(heard: &[String], expected: &[String]) -> Vec<Value> {
    let (m, n) = (heard.len(), expected.len());
    let mut costs = vec![vec![0usize; n + 1]; m + 1];
    for i in 0..=m {
        for j in 0..=n {
            costs[i][j] = if i == 0 || j == 0 {
                i + j
            } else {
                (costs[i - 1][j - 1]
                    + usize::from(normalized(&heard[i - 1]) != normalized(&expected[j - 1])))
                .min(costs[i - 1][j] + 1)
                .min(costs[i][j - 1] + 1)
            }
        }
    }
    let (mut i, mut j) = (m, n);
    let mut out = vec![];
    while i + j > 0 {
        if i > 0
            && j > 0
            && costs[i][j]
                == costs[i - 1][j - 1]
                    + usize::from(normalized(&heard[i - 1]) != normalized(&expected[j - 1]))
        {
            i -= 1;
            j -= 1;
            if heard[i] != expected[j] {
                out.push(json!({"heard":heard[i],"script":expected[j],"at":j,"kind":if normalized(&heard[i])==normalized(&expected[j]){"normalized"}else{"substitution_review"}}))
            }
        } else if i > 0 && costs[i][j] == costs[i - 1][j] + 1 {
            i -= 1;
            out.push(json!({"kind":"extra","heard":heard[i],"at":i}))
        } else {
            j -= 1;
            out.push(json!({"kind":"missing","script":expected[j],"at":j}))
        }
    }
    out.reverse();
    out
}
pub(super) fn decode(
    logits: &[f32],
    vocab: &[String],
    target: Option<&[usize]>,
    start: u64,
    end: u64,
    step: u64,
) -> Result<(Vec<Word>, Value)> {
    let width = vocab.len();
    if width < 2
        || logits.is_empty()
        || logits.len() % width != 0
        || logits.len() / width > 1500
        || step == 0
        || step > 1000
        || start >= end
        || logits.iter().any(|v| !v.is_finite())
    {
        return Err(bad());
    }
    let mut raw = vec![];
    let mut spans: Vec<(usize, usize)> = vec![];
    let mut prev = 0;
    for (t, row) in logits.chunks_exact(width).enumerate() {
        let id = token(row);
        if id != 0 {
            if id == prev {
                spans.last_mut().unwrap().1 = t + 1;
            } else {
                raw.push(id);
                spans.push((t, t + 1));
            }
        }
        prev = id;
    }
    let heard: Vec<_> = raw.iter().map(|&id| vocab[id].clone()).collect();
    // 保存独立实听的帧区间。指定文本路径产生的时间不能覆盖原始证据。
    let heard_words:Vec<_>=heard.iter().zip(&spans).map(|(word,&(a,b))|json!({
        "text":word,"start_pts":a,"end_pts":b,
        "start_ms":start.saturating_add(a as u64*step),"end_ms":end.min(start.saturating_add(b as u64*step))
    })).collect();
    let (ids, spans) = if let Some(ids) = target {
        (ids, force(logits, width, ids)?)
    } else {
        (raw.as_slice(), spans)
    };
    let script: Vec<_> = ids.iter().map(|&id| vocab[id].clone()).collect();
    let mut words = vec![];
    let mut boundaries = vec![];
    for (index, (&id, (a, b))) in ids.iter().zip(spans).enumerate() {
        let mut prob = 0.;
        for t in a..b {
            let row = &logits[t * width..(t + 1) * width];
            let max = row[token(row)];
            prob += (row[id] - max).exp() / row.iter().map(|v| (v - max).exp()).sum::<f32>();
        }
        let confidence = (10000. * prob / (b - a) as f32).round() as u16;
        let text = vocab[id].replace('▁', " ");
        if text.trim().is_empty() {
            continue;
        }
        let s = start.saturating_add(a as u64 * step);
        let e = end.min(start.saturating_add(b as u64 * step));
        if e <= s {
            return Err(bad());
        }
        boundaries.push(json!({"word_id":format!("w{index}"),"start_pts":a,"end_pts":b}));
        words.push(Word {
            word_id: format!("w{index}"),
            text,
            start_ms: s,
            end_ms: e,
            speaker: None,
            confidence_bp: Some(confidence),
            start_reliable: false,
            end_reliable: false,
            overlapping: false,
        });
    }
    let mismatch = differences(&heard, &script);
    Ok((
        words,
        json!({"heard":heard.concat(),"heard_words":heard_words,"target":target.map(|_|script.concat()),"differences":mismatch,
    "frame_step_ms":step,"origin_ms":start,"pts_time_base":[step,1000],"boundaries":boundaries,"boundary_source":"ctc_nonblank","calibrated":false,"automatic_cut":false}),
    ))
}

/// 首尾误差分别做最近秩统计。漏词、错配与估算仍保留在总数中。
pub fn evaluate(args: &Value) -> Result<Value> {
    let min = args["min_samples"]
        .as_u64()
        .filter(|v| *v > 0)
        .ok_or_else(bad)?;
    let threshold = args["min_coverage_bp"]
        .as_u64()
        .filter(|v| (1..=10000).contains(v))
        .ok_or_else(bad)?;
    let groups = args["groups"].as_array().ok_or_else(bad)?;
    if groups.is_empty() {
        return Err(bad());
    }
    let rows = args["labels"].as_array().ok_or_else(bad)?;
    let mut result = vec![];
    let mut pass = true;
    let modes: std::collections::BTreeSet<_> = rows
        .iter()
        .filter_map(|v| v["timing_source"].as_str())
        .filter(|v| matches!(*v, "model_native" | "forced_aligned"))
        .collect();
    if modes.len() > 1 {
        return Err(EditorError::invalid_input(
            "原生转写与指定文本对齐须分别评测",
        ));
    }
    let mut seen = std::collections::BTreeSet::new();
    for group in groups {
        if group
            .as_str()
            .is_none_or(|name| name.trim().is_empty() || !seen.insert(name))
        {
            return Err(bad());
        }
        let mut total = 0;
        let mut reliable = 0u64;
        let mut left = vec![];
        let mut right = vec![];
        for v in rows.iter().filter(|v| v["group"] == *group) {
            total += 1u64;
            if v["matched"] != true
                || !matches!(
                    v["timing_source"].as_str(),
                    Some("model_native" | "forced_aligned")
                )
            {
                continue;
            }
            let (Some(a), Some(b), Some(s), Some(e)) = (
                v["start_ms"].as_u64(),
                v["end_ms"].as_u64(),
                v["expected_start_ms"].as_u64(),
                v["expected_end_ms"].as_u64(),
            ) else {
                continue;
            };
            if a >= b || s >= e {
                continue;
            }
            // 全部正确匹配的实测词都参与误差统计，可靠覆盖率另算。
            if v["reliable"] == true
                && v["overlapping"] != true
                && (v["confidence_bp"].is_null()
                    || v["confidence_bp"]
                        .as_u64()
                        .is_some_and(|v| (9000..=10000).contains(&v)))
            {
                reliable += 1;
            }
            left.push(a.abs_diff(s));
            right.push(b.abs_diff(e));
        }
        left.sort();
        right.sort();
        let n = left.len();
        let i = (n * 95).div_ceil(100).saturating_sub(1);
        let coverage = reliable * 10000 / total.max(1);
        let ok = reliable >= min && coverage >= threshold && left[i] <= 150 && right[i] <= 150;
        pass &= ok;
        result.push(json!({"group":group,"total":total,"matched":n,"matched_reliable":reliable,"coverage_bp":coverage,"start_p95_ms":left.get(i),"end_p95_ms":right.get(i),"passed":ok}));
    }
    Ok(json!({"groups":result,"passed":pass,"grants_trust":false}))
}
