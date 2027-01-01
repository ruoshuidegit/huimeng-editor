use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Obstacle {
    pub media_id: String,
    pub source_version: String,
    pub transform: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub rect: super::review::Rect,
    pub kind: String,
    pub samples: u32,
    pub backend: String,
    /// 已存在的静态框只保存并集。移动时按源时码保留实际占用区间。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spans: Vec<(u64, u64, Rect)>,
}

use super::{intro_faces::Bounds, media_index::required, model::*, review::Rect, workspace as ws};
use serde_json::{json, Value};
type Result<T> = std::result::Result<T, EditorError>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Sample {
    pub at_ms: u64,
    pub rect: Rect,
    #[serde(default)]
    pub face: bool,
}
fn key(p: &ProjectFile, c: &TrackClip) -> String {
    format!(
        "{}x{}-{}-{}",
        p.width, p.height, c.rotation, c.flip_horizontal
    )
}
fn edges(r: &Rect) -> [u16; 4] {
    [r.x, r.y, r.x + r.w, r.y + r.h]
}
fn union(a: &Rect, b: &Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    Rect {
        x,
        y,
        w: (a.x + a.w).max(b.x + b.w) - x,
        h: (a.y + a.h).max(b.y + b.h) - y,
    }
}
fn similar(a: &Rect, b: &Rect) -> bool {
    let vertical = a.y.abs_diff(b.y) < 350 && a.h.abs_diff(b.h) < 450;
    let horizontal = a.x.abs_diff(b.x) < a.w.max(b.w).max(450);
    vertical && horizontal
}
pub fn track(
    mut samples: Vec<Sample>,
    media: &MediaAsset,
    transform: String,
    backend: &str,
    step: u64,
) -> Result<Vec<Obstacle>> {
    if samples.len() > 4096 || !(1..=1000).contains(&step) {
        return Err(EditorError::invalid_input("采样超出单次预算"));
    }
    samples.sort_by_key(|s| s.at_ms);
    let mut rows: Vec<(Obstacle, Rect, u64, u16)> = vec![];
    for s in samples {
        if !s.rect.valid() || s.at_ms >= media.duration_ms {
            return Err(EditorError::invalid_input("检测框或采样时间越界"));
        }
        let end = s.at_ms.saturating_add(step).min(media.duration_ms);
        if let Some((o, last, time, movement)) = rows.iter_mut().rev().find(|(o, last, t, _)| {
            (o.kind == "face") == s.face
                && s.at_ms > *t
                && s.at_ms - *t <= step * 2
                && similar(last, &s.rect)
        }) {
            *movement = (*movement).max(s.rect.x.abs_diff(last.x));
            if let Some((_, stop, _)) = o.spans.last_mut() {
                *stop = s.at_ms
            }
            o.spans.push((s.at_ms, end, s.rect.clone()));
            o.rect = union(&o.rect, &s.rect);
            o.samples += 1;
            o.end_ms = end;
            *last = s.rect;
            *time = s.at_ms;
        } else {
            rows.push((
                Obstacle {
                    media_id: media.media_id.clone(),
                    source_version: media.sha256_prefix.clone(),
                    transform: transform.clone(),
                    start_ms: s.at_ms,
                    end_ms: end,
                    rect: s.rect.clone(),
                    kind: if s.face { "face" } else { "text" }.into(),
                    samples: 1,
                    backend: backend.into(),
                    spans: vec![(s.at_ms, end, s.rect.clone())],
                },
                s.rect,
                s.at_ms,
                0,
            ));
        }
    }
    Ok(rows
        .into_iter()
        .map(|(mut r, last, _, delta)| {
            if r.kind != "face" {
                r.kind = if r.samples < 2 {
                    "transient"
                } else if delta > 400 || r.rect.w > last.w.saturating_add(900) {
                    "scrolling"
                } else if r.rect.y > 6200 && r.rect.w >= 1800 {
                    "hard_subtitle"
                } else {
                    "sign"
                }
                .into()
            }
            if r.spans.iter().all(|(_, _, r)| *r == last) {
                r.spans.clear();
            }
            r
        })
        .collect())
}
pub fn obstacles(p: &ProjectFile, clip: &TrackClip, start: u64, end: u64) -> Vec<Bounds> {
    let Some(media) = p.find_media(&clip.media_id) else {
        return vec![];
    };
    let transform = key(p, clip);
    let a = clip.source_in_ms
        + ((start.saturating_sub(clip.start_ms)) as f64 * clip.speed).floor() as u64;
    let b =
        clip.source_in_ms + ((end.saturating_sub(clip.start_ms)) as f64 * clip.speed).ceil() as u64;
    p.workspace
        .guidance
        .obstacles
        .iter()
        .filter_map(|o| {
            let src = p.find_media(&o.media_id)?;
            if !o.rect.valid() || src.sha256_prefix != o.source_version || o.transform != transform
            {
                return None;
            }
            let (s, e) = super::words::project_source_range(
                &p.workspace.guidance,
                &o.media_id,
                &media.media_id,
                o.start_ms,
                o.end_ms,
                0,
            )?;
            if s >= b || a >= e {
                return None;
            }
            let occupied = if o.spans.is_empty() {
                o.rect.clone()
            } else {
                o.spans
                    .iter()
                    .filter_map(|(from, to, rect)| {
                        if !rect.valid() {
                            return None;
                        }
                        let start = (*from).max(o.start_ms);
                        let stop = (*to).min(o.end_ms);
                        if stop <= start {
                            return None;
                        }
                        let (first, last) = super::words::project_source_range(
                            &p.workspace.guidance,
                            &o.media_id,
                            &media.media_id,
                            start,
                            stop,
                            0,
                        )?;
                        (first < b && a < last).then_some(rect.clone())
                    })
                    .reduce(|left, right| union(&left, &right))?
            };
            let [x, y, r, d] = edges(&occupied);
            let extra = if o.kind == "face" { 25 } else { 8 };
            Some([
                (x / 10).saturating_sub(extra),
                (y / 10).saturating_sub(extra),
                (r.div_ceil(10) + extra).min(1000),
                (d.div_ceil(10) + extra).min(1000),
            ])
        })
        .collect()
}

fn choose(
    base: u16,
    height: u16,
    left: u16,
    right: u16,
    prev: Option<u16>,
    blocked: &[Bounds],
) -> Option<u16> {
    let free = |bottom: u16| {
        if bottom < base || bottom.saturating_add(height) > 940 {
            return false;
        }
        let r = [left, 1000 - bottom - height, right, 1000 - bottom];
        !blocked.iter().any(|v| super::intro_faces::overlaps(r, *v))
    };
    if let Some(p) = prev.filter(|v| free(*v)) {
        return Some(p);
    }
    (base..=940).step_by(10).find(|v| free(*v))
}
pub fn plan(p: &ProjectFile) -> Result<(Vec<Option<u16>>, Vec<String>)> {
    let frame = super::styles::Frame::from(p);
    frame.validate()?;
    let mut warnings = vec![];
    let mut checked = std::collections::BTreeSet::new();
    let mut invalidated = vec![];
    for clip in p.primary_video_track().into_iter().flat_map(|t| &t.clips) {
        let mut path = vec![clip.media_id.as_str()];
        while let Some(d) = p.workspace.guidance.derived.get(*path.last().unwrap()) {
            if path.len() > 32 || path.contains(&d.parent.as_str()) {
                return Err(ws::conflict());
            }
            path.push(&d.parent);
        }
        let transform = key(p, clip);
        let related: Vec<_> = p
            .workspace
            .guidance
            .obstacles
            .iter()
            .filter(|o| path.contains(&o.media_id.as_str()))
            .collect();
        if !related.is_empty() && !related.iter().any(|o| o.transform == transform) {
            invalidated.push((clip.start_ms, clip.end_ms()));
        }
        // 已删镜的历史标注只供撤销使用，不能阻断当前主轨。相关派生链必须全部核验。
        for row in &p.workspace.guidance.obstacles {
            if row.transform != transform || !path.contains(&row.media_id.as_str()) {
                continue;
            }
            if p.find_media(&row.media_id)
                .is_none_or(|m| m.sha256_prefix != row.source_version)
            {
                return Err(ws::conflict());
            }
            for &id in &path {
                if checked.insert(id) {
                    let m = p.find_media(id).ok_or_else(ws::conflict)?;
                    super::media_index::identity(p, m)?;
                }
            }
        }
    }
    let mut margins = vec![];
    let mut last = None;
    for cue in &p.subtitles {
        if invalidated
            .iter()
            .any(|&(a, b)| a < cue.end_ms && b > cue.start_ms)
        {
            warnings.push(format!(
                "{}：画幅、旋转或镜像已变化，请复核标注框",
                cue.cue_id
            ));
            margins.push(cue.avoid_margin_bp);
            last = None;
            continue;
        }
        let mut blocked: Vec<_> = p
            .primary_video_track()
            .into_iter()
            .flat_map(|v| &v.clips)
            .filter(|c| c.start_ms < cue.end_ms && c.end_ms() > cue.start_ms)
            .flat_map(|c| {
                obstacles(
                    p,
                    c,
                    cue.start_ms.max(c.start_ms),
                    cue.end_ms.min(c.end_ms()),
                )
            })
            .collect();
        for o in &p.overlays {
            if o.start_ms < cue.end_ms && o.end_ms > cue.start_ms {
                if let Some(r) = super::cast_intro::overlay_norm_rect(p, o) {
                    blocked.push(r)
                } else {
                    blocked.push([0, 0, 1000, 1000])
                }
            }
        }
        let style = p.packaging.subtitle_for(&cue)?;
        let (px, margin, cap) = frame.metrics(&style);
        let h = ((px * 1.65 + 6.) * 1000. / frame.height as f32).ceil() as u16;
        let base = (margin * 1000).div_ceil(frame.height) as u16;
        let chars = super::styles::pages(cue, cap)
            .iter()
            .map(|line| line.text.chars().count())
            .max()
            .unwrap_or(cap);
        let half = ((chars as f32 + 1.) * px * 500. / frame.width as f32)
            .ceil()
            .min(490.) as u16;
        let previous = last.and_then(|(end, m): (u64, u16)| {
            (cue.start_ms <= end.saturating_add(500)).then_some(m)
        });
        let chosen = choose(base, h, 500 - half, 500 + half, previous, &blocked);
        if p.packaging.subtitle_anchor_lock == Some(true) {
            margins.push(cue.avoid_margin_bp);
            let fixed = cue
                .avoid_margin_bp
                .map(|m| m / 10)
                .unwrap_or(base)
                .max(base);
            if choose(fixed, h, 500 - half, 500 + half, Some(fixed), &blocked) != Some(fixed) {
                warnings.push(format!("{}：字幕位置已锁定，请人工处理遮挡", cue.cue_id));
            }
        } else if let Some(m) = chosen {
            last = Some((cue.end_ms, m));
            margins.push((m != base).then_some(m * 10));
        } else {
            margins.push(cue.avoid_margin_bp);
            warnings.push(format!(
                "{}：无安全空位，请缩短、换时段或手动放置",
                cue.cue_id
            ));
        }
    }
    Ok((margins, warnings))
}
pub fn record(
    p: &mut ProjectFile,
    id: &str,
    frames: Vec<Sample>,
    step: u64,
    backend: &str,
    range: (u64, u64),
) -> Result<Value> {
    let c = p
        .primary_video_track()
        .and_then(|v| v.clips.iter().find(|c| c.clip_id == id))
        .ok_or_else(ws::conflict)?;
    let m = p.find_media(&c.media_id).ok_or_else(ws::conflict)?;
    if range.0 >= range.1
        || range.0 < c.source_in_ms
        || range.1 > c.source_in_ms.saturating_add(c.source_used_ms())
        || range.1 > m.duration_ms
        || frames
            .iter()
            .any(|s| s.at_ms < range.0 || s.at_ms >= range.1)
    {
        return Err(ws::conflict());
    }
    let transform = key(p, c);
    let media_id = m.media_id.clone();
    let version = m.sha256_prefix.clone();
    let mut added = track(frames, m, transform.clone(), backend, step)?;
    for row in &mut added {
        row.end_ms = row.end_ms.min(range.1)
    }
    if backend == "manual" {
        push_project_snapshot(p, "更新画面遮挡区");
    }
    fn keep_piece(old: &Obstacle, a: u64, b: u64) -> Option<Obstacle> {
        let mut piece = Obstacle {
            start_ms: a,
            end_ms: b,
            ..old.clone()
        };
        if !piece.spans.is_empty() {
            piece.spans.retain_mut(|(s, e, _)| {
                *s = (*s).max(a);
                *e = (*e).min(b);
                *s < *e
            });
            piece.samples = piece.spans.len() as u32;
            piece.rect = piece
                .spans
                .iter()
                .map(|v| v.2.clone())
                .reduce(|r, s| union(&r, &s))?;
        }
        Some(piece)
    }
    let mut replacement = vec![];
    for old in &p.workspace.guidance.obstacles {
        if old.media_id != media_id
            || old.source_version != version
            || old.transform != transform
            || old.backend != backend
            || old.end_ms <= range.0
            || old.start_ms >= range.1
        {
            replacement.push(old.clone());
            continue;
        }
        if old.start_ms < range.0 {
            replacement.extend(keep_piece(old, old.start_ms, range.0))
        }
        if old.end_ms > range.1 {
            replacement.extend(keep_piece(old, range.1, old.end_ms))
        }
    }
    replacement.extend_from_slice(&added);
    if replacement.len() > 10000 || replacement.iter().map(|r| r.spans.len()).sum::<usize>() > 50000
    {
        return Err(EditorError::invalid_input("检测记录超限，请缩小范围"));
    }
    p.workspace.guidance.obstacles = replacement;
    if backend == "manual" {
        p.revision += 1;
    }
    super::words::mark_required(p);
    p.touch();
    Ok(
        json!({"revision":p.revision,"coverage":"sampled","source_range":range,"tracks":added,"backend":backend}),
    )
}
pub fn handle(p: &mut ProjectFile, method: &str, args: &Value) -> Result<Value> {
    if method == "layout.record" {
        let id = required(args, "clip_id")?;
        let clip = p
            .primary_video_track()
            .and_then(|v| v.clips.iter().find(|c| c.clip_id == id))
            .ok_or_else(ws::conflict)?;
        let m = p.find_media(&clip.media_id).ok_or_else(ws::conflict)?;
        if required(args, "source_version")? != super::media_index::identity(p, m)? {
            return Err(ws::conflict());
        }
        let frames: Vec<Sample> = serde_json::from_value(args["samples"].clone())
            .map_err(|_| EditorError::invalid_input("请提供画布万分比标注框"))?;
        if ["start_ms", "end_ms", "step_ms"]
            .iter()
            .any(|k| args.get(k).is_some_and(|v| !v.is_u64()))
            || frames.is_empty()
        {
            return Err(EditorError::invalid_input(
                "请明确提供非负毫秒数和至少一个标注框",
            ));
        }
        let step = args["step_ms"].as_u64().unwrap_or(200);
        let a = args["start_ms"].as_u64().unwrap_or(clip.source_in_ms);
        let b = args["end_ms"].as_u64().unwrap_or(
            m.duration_ms
                .min(clip.source_in_ms.saturating_add(clip.source_used_ms())),
        );
        if args["confirm"] != true {
            return Err(EditorError::invalid_input("请确认本次人工标注范围"));
        }
        return record(p, id, frames, step, "manual", (a, b));
    }
    let (margins, warnings) = plan(p)?;
    let plan = ws::digest(&(
        p.project_id.clone(),
        p.write_seq.get(),
        p.revision,
        &p.workspace.guidance.obstacles,
        &margins,
        &warnings,
    ))?;
    if method == "layout.apply" {
        if args["confirm"] != true || required(args, "plan")? != plan {
            return Err(ws::conflict());
        }
        if p.tracks.iter().any(|t| t.kind == "subtitle" && t.locked) {
            return Err(EditorError::locked_target("字幕已锁定"));
        }
        push_project_snapshot(p, "应用字幕避让");
        for (cue, m) in p.subtitles.iter_mut().zip(&margins) {
            cue.avoid_margin_bp = *m;
        }
        p.workspace.guidance.layout_warnings = warnings.clone();
        p.revision += 1;
        p.touch();
    }
    Ok(
        json!({"plan":plan,"revision":p.revision,"margins_bp":margins,"warnings":warnings,"tracks":p.workspace.guidance.obstacles}),
    )
}

/// 使用人工逐帧标注核实检测及布局。检测与遮挡分开计数，跳过的帧不计为通过。
#[derive(Deserialize)]
struct Mark {
    frame: u64,
    truth: Vec<Rect>,
    detected: Vec<Rect>,
    baseline: Rect,
    placed: Rect,
}
fn area(r: &Rect) -> u64 {
    u64::from(r.w) * u64::from(r.h)
}
fn common(a: &Rect, b: &Rect) -> u64 {
    let w = (a.x + a.w).min(b.x + b.w).saturating_sub(a.x.max(b.x));
    let h = (a.y + a.h).min(b.y + b.h).saturating_sub(a.y.max(b.y));
    u64::from(w) * u64::from(h)
}
// 按 IoU >= 0.5 建立一对一最大匹配，不能因标注列表顺序不同多算一次漏检。
fn matches(row: &Mark) -> usize {
    fn visit(
        i: usize,
        edges: &[Vec<usize>],
        owner: &mut [Option<usize>],
        seen: &mut [bool],
    ) -> bool {
        for &j in &edges[i] {
            if seen[j] {
                continue;
            }
            seen[j] = true;
            if owner[j].is_none_or(|prev| visit(prev, edges, owner, seen)) {
                owner[j] = Some(i);
                return true;
            }
        }
        false
    }
    let edges: Vec<Vec<_>> = row
        .truth
        .iter()
        .map(|r| {
            row.detected
                .iter()
                .enumerate()
                .filter_map(|(j, p)| {
                    let intersection = common(r, p);
                    (3 * intersection >= area(r) + area(p)).then_some(j)
                })
                .collect()
        })
        .collect();
    let mut owner = vec![None; row.detected.len()];
    (0..edges.len())
        .filter(|i| visit(*i, &edges, &mut owner, &mut vec![false; row.detected.len()]))
        .count()
}
pub fn evaluate(args: &Value) -> Result<Value> {
    let rows: Vec<Mark> = serde_json::from_value(args["frames"].clone())
        .map_err(|_| EditorError::invalid_input("需要逐帧人工标注和实际位置"))?;
    if rows.is_empty() || rows.len() > 30000 || rows.windows(2).any(|p| p[0].frame >= p[1].frame) {
        return Err(EditorError::invalid_input(
            "请按帧号顺序提供 1–30000 帧标注",
        ));
    }
    let (
        mut total,
        mut missed,
        mut extra,
        mut moved,
        mut unnecessary,
        mut blocked,
        mut run,
        mut longest,
        mut jumps,
        mut gaps,
    ) = (0, 0, 0, 0, 0, 0, 0, 0, 0, 0u64);
    let mut last: Option<&Mark> = None;
    for row in &rows {
        if row.truth.len() > 256
            || row.detected.len() > 256
            || row
                .truth
                .iter()
                .chain(&row.detected)
                .chain([&row.placed, &row.baseline])
                .any(|r| !r.valid())
        {
            return Err(EditorError::invalid_input("标注矩形格式或数量错误"));
        }
        let count = matches(row);
        total += row.truth.len();
        missed += row.truth.len() - count;
        extra += row.detected.len() - count;
        if row.placed != row.baseline {
            moved += 1;
            if !row.truth.iter().any(|r| common(r, &row.baseline) > 0) {
                unnecessary += 1
            }
        }
        if let Some(prev) = last {
            let gap = row.frame - prev.frame - 1;
            gaps += gap;
            if gap > 0 {
                run = 0
            } else if row.placed.x.abs_diff(prev.placed.x) > 100
                || row.placed.y.abs_diff(prev.placed.y) > 100
            {
                jumps += 1
            }
        }
        if row.truth.iter().any(|r| common(r, &row.placed) > 0) {
            blocked += 1;
            run += 1;
            longest = longest.max(run)
        } else {
            run = 0
        }
        last = Some(row);
    }
    Ok(
        json!({"frames":rows.len(),"missing_frames":gaps,"truth_boxes":total,"missed_boxes":missed,"extra_boxes":extra,
    "moved_frames":moved,"false_avoidance_frames":unnecessary,"occluded_frames":blocked,"longest_occlusion_frames":longest,
    "position_jumps":jumps,"coverage":if gaps==0{"continuous"}else{"sampled"},"model_validated":false}),
    )
}
