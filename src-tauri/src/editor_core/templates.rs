//! 在实际字体栅格化后评估整段动效，整张卡只选一次锚点。
use super::{
    artwork,
    intro_faces::{overlaps, Bounds},
    model::*,
    styles::Frame,
    workspace as ws,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
type Result<T> = std::result::Result<T, EditorError>;
fn bad(s: &str) -> EditorError {
    EditorError::invalid_input(s)
}
fn rect(layer: &artwork::Layer, t: u64) -> [i32; 4] {
    let m = layer.motion;
    let progress = if m.fade_in_ms > 0. {
        (t.saturating_sub(layer.start_ms) as f64 / m.fade_in_ms).min(1.)
    } else {
        1.
    };
    let offset = (1. - progress).powi(2);
    let x = layer.x + (m.dx * offset).round() as i32;
    let y = layer.y + (m.dy * offset).round() as i32;
    [
        x,
        y,
        x + layer.image.width as i32,
        y + layer.image.height as i32,
    ]
}
fn envelope(l: &artwork::Layer) -> [i32; 4] {
    let a = rect(l, l.start_ms);
    let b = rect(l, l.end_ms);
    [
        a[0].min(b[0]),
        a[1].min(b[1]),
        a[2].max(b[2]),
        a[3].max(b[3]),
    ]
}
fn ratio(r: [i32; 4], frame: &Frame) -> Bounds {
    let x = |v: i32| ((v.max(0) as u64 * 1000 / frame.width.max(1) as u64).min(1000)) as u16;
    let y = |v: i32| ((v.max(0) as u64 * 1000 / frame.height.max(1) as u64).min(1000)) as u16;
    [x(r[0]), y(r[1]), x(r[2]), y(r[3])]
}
fn layer(p: &ProjectFile, item: &OverlayItem) -> Result<artwork::Layer> {
    let sub = p
        .subtitles
        .iter()
        .any(|c| c.start_ms < item.end_ms && item.start_ms < c.end_ms);
    artwork::card(&Frame::from(p), item, sub)
}
fn check(
    p: &ProjectFile,
    item: &OverlayItem,
    l: &artwork::Layer,
    others: &[(String, u64, u64, Bounds)],
) -> Vec<String> {
    let mut warnings = vec![];
    let frame = Frame::from(p);
    let r = envelope(l);
    let b = ratio(r, &frame);
    let (left, right, top, bottom) =
        safe_zone_margins(frame.width, frame.height, &frame.platform_safe_zone);
    if r[0] < left
        || r[1] < top
        || r[2] > frame.width as i32 - right
        || r[3] > frame.height as i32 - bottom
    {
        warnings.push("动效超出平台安全区".into())
    }
    if l.truncated {
        warnings.push("文字超出模板容量，请缩短或换版式".into())
    }
    if item.end_ms > p.total_duration_ms() {
        warnings.push("超出片尾".into())
    }
    for c in p.primary_video_track().into_iter().flat_map(|t| &t.clips) {
        let (a, z) = (c.start_ms.max(item.start_ms), c.end_ms().min(item.end_ms));
        if a < z
            && super::hard_sub_detect::obstacles(p, c, a, z)
                .iter()
                .any(|o| overlaps(*o, b))
        {
            warnings.push("与已标注的人脸或画内文字重叠".into());
            break;
        }
    }
    for (id, s, e, other) in others {
        if id != &item.overlay_id && *s < item.end_ms && item.start_ms < *e && overlaps(*other, b) {
            warnings.push(format!("与 {id} 重叠"))
        }
    }
    warnings
}
fn obstacles(p: &ProjectFile) -> Result<Vec<(String, u64, u64, Bounds)>> {
    let f = Frame::from(p);
    let mut out = vec![];
    for o in &p.overlays {
        let l = layer(p, o)?;
        out.push((
            o.overlay_id.clone(),
            o.start_ms,
            o.end_ms,
            ratio(envelope(&l), &f),
        ));
    }
    if p.packaging.subtitle_enabled {
        for cue in &p.subtitles {
            let spec = p.packaging.subtitle_for(&cue)?;
            for line in super::styles::pages(cue, f.metrics(&spec).2) {
                let l = artwork::subtitle(&f, &line, &spec)?;
                out.push((
                    format!("字幕 {}", cue.cue_id),
                    l.start_ms,
                    l.end_ms,
                    ratio(envelope(&l), &f),
                ));
            }
        }
    }
    Ok(out)
}
pub fn inspect(p: &ProjectFile, args: &Value) -> Result<Value> {
    let frame = Frame::from(p);
    frame.validate()?;
    let others = obstacles(p)?;
    let mut rows = vec![];
    let time = args["at_ms"].as_u64();
    let mut selected = None;
    for o in &p.overlays {
        if args["overlay_id"]
            .as_str()
            .is_some_and(|v| v != o.overlay_id)
        {
            continue;
        }
        let l = layer(p, o)?;
        let start = l.start_ms;
        let end = l.end_ms;
        if end <= start {
            return Err(bad("包装区间无效"));
        }
        let mut samples = vec![];
        for at in [start, start + (end - start) / 2, end - 1] {
            let progress = |delta: u64, d: f64| {
                if d > 0. {
                    (delta as f64 / d).min(1.)
                } else {
                    1.
                }
            };
            samples.push(json!({"at_ms":at,"box":rect(&l,at),"alpha":progress(at-start,l.motion.fade_in_ms).min(progress(end-at,l.motion.fade_out_ms))}));
        }
        if let (Some(t), Some(x), Some(y)) = (time, args["x"].as_i64(), args["y"].as_i64()) {
            let [a, b, c, d] = rect(&l, t);
            if start <= t
                && t < end
                && (a as i64..c as i64).contains(&x)
                && (b as i64..d as i64).contains(&y)
            {
                selected = Some(o.overlay_id.clone())
            }
        }
        let warnings = check(p, o, &l, &others);
        rows.push(json!({"overlay_id":o.overlay_id,"slot":o.slot_type,"text":o.text,"anchor":o.anchor,
       "shots":p.primary_video_track().into_iter().flat_map(|v|&v.clips).filter(|c|c.start_ms<end&&start<c.end_ms()).map(|c|&c.clip_id).collect::<Vec<_>>(),
       "range":[start,end],"motion":l.motion,"samples":samples,"warnings":warnings,"locks":p.workspace.sound_style.manual.get(&o.overlay_id)}));
    }
    Ok(
        json!({"frame":[frame.width,frame.height],"rows":rows,"selected":selected,"packs":super::styles::pack_codes(),
 "coverage":if p.workspace.guidance.obstacles.is_empty(){"no_observations"}else{"annotated_ranges"}}),
    )
}
fn locked(p: &ProjectFile) -> bool {
    p.tracks
        .iter()
        .any(|t| t.locked && (t.kind == "overlay" || t.track_id == "t1"))
}
pub fn apply(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    if locked(p) && args["ids"].as_array().is_some_and(|v| !v.is_empty()) {
        return Err(EditorError::locked_target("包装轨已锁定"));
    }
    let before = p.clone();
    let mut changes = vec![];
    let mut kept = vec![];
    let ids: Vec<String> = serde_json::from_value(args.get("ids").cloned().unwrap_or(json!([])))
        .map_err(|_| ws::conflict())?;
    let fields = args["fields"]
        .as_object()
        .ok_or_else(|| bad("请提供模板参数"))?;
    if ids.is_empty() && args["subtitles"] != true {
        return Err(bad("请选择要更新的物件"));
    }
    if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(ws::conflict());
    }
    let manual = args["manual"] == true;
    let locks: Vec<String> = serde_json::from_value(args.get("lock").cloned().unwrap_or(json!([])))
        .map_err(|_| ws::conflict())?;
    let unlock: Vec<String> =
        serde_json::from_value(args.get("unlock").cloned().unwrap_or(json!([])))
            .map_err(|_| ws::conflict())?;
    if locks.iter().chain(&unlock).any(|v| {
        !matches!(
            v.as_str(),
            "anchor"
                | "text"
                | "pack_code"
                | "animation"
                | "fields"
                | "title_font"
                | "body_font"
                | "subtitle_color"
                | "subtitle_font"
                | "subtitle_size_ratio"
                | "primary_color"
                | "bg_color"
                | "accent_color"
                | "enter_ms"
                | "exit_ms"
                | "emphasis_color"
                | "scale"
                | "orientation"
                | "shadow"
                | "outline"
                | "bg_alpha"
                | "secondary_color"
                | "border_color"
        )
    }) {
        return Err(bad("未知的模板参数锁"));
    }
    if (!locks.is_empty() || !unlock.is_empty()) && !manual {
        return Err(bad("只有直接编辑可以设置或解除参数锁"));
    }
    let mut targets = ids.clone();
    if args["subtitles"] == true {
        if p.tracks.iter().any(|t| t.kind == "subtitle" && t.locked) {
            return Err(EditorError::locked_target("字幕轨已锁定"));
        }
        targets.push("@subtitles".into())
    }
    for id in &targets {
        let protections = p
            .workspace
            .sound_style
            .manual
            .entry(id.clone())
            .or_default();
        protections.retain(|k| !unlock.contains(k));
        let mut patch = fields.clone();
        patch.retain(|k, _| {
            let keep = protections.contains(k);
            if keep {
                kept.push(json!({"id":id,"field":k,"reason":"人工锁定"}))
            }
            !keep
        });
        if id == "@subtitles" {
            let mut overrides = json!(p.packaging.theme_overrides);
            for (k, v) in patch {
                if !matches!(
                    k.as_str(),
                    "subtitle_color"
                        | "subtitle_font"
                        | "subtitle_size_ratio"
                        | "outline"
                        | "shadow"
                        | "emphasis_color"
                ) {
                    return Err(bad("字幕模板参数无效"));
                }
                match k.as_str() {
                    "outline" => {
                        p.packaging.subtitle_outline =
                            serde_json::from_value(v).map_err(|_| bad("字幕描边参数无效"))?
                    }
                    "shadow" => {
                        p.packaging.subtitle_shadow =
                            serde_json::from_value(v).map_err(|_| bad("字幕阴影参数无效"))?
                    }
                    _ => overrides[k] = v,
                }
            }
            p.packaging.theme_overrides =
                serde_json::from_value(overrides).map_err(|_| bad("字幕参数无效"))?;
            p.packaging.validate()?;
            changes.push(json!({"id":id,"before":subtitle_fields(&before.packaging),"after":subtitle_fields(&p.packaging)}));
        } else {
            let item = p
                .overlays
                .iter_mut()
                .find(|o| o.overlay_id == *id)
                .ok_or_else(ws::conflict)?;
            let old = json!(item);
            for (k, v) in patch {
                match k.as_str() {
                    "anchor" => {
                        item.anchor = serde_json::from_value(v).map_err(|_| bad("不支持的锚点"))?
                    }
                    "text" => {
                        item.text = v
                            .as_str()
                            .filter(|s| !s.trim().is_empty())
                            .ok_or_else(|| bad("请输入包装文字"))?
                            .into()
                    }
                    _ => {
                        let mut design = json!(item.design.clone().unwrap_or_default());
                        match k.as_str() {
                            "pack_code" | "animation" | "fields" => design[k] = v,
                            _ => design["theme_overrides"][k] = v,
                        }
                        item.design = Some(
                            serde_json::from_value(design).map_err(|_| bad("模板参数类型无效"))?,
                        );
                    }
                }
            }
            changes.push(json!({"id":id,"before":old,"after":item}));
        }
        for k in &locks {
            if !protections.contains(k) {
                protections.push(k.clone())
            }
        }
    }
    if args["avoid"] == true {
        use NineGridAnchor::*;
        let mut others = obstacles(p)?;
        for id in &ids {
            if p.workspace.sound_style.manual[id]
                .iter()
                .any(|v| v == "anchor")
            {
                continue;
            }
            let i = p
                .overlays
                .iter()
                .position(|o| o.overlay_id == *id)
                .ok_or_else(ws::conflict)?;
            let mut candidate = p.overlays[i].clone();
            for anchor in [
                candidate.anchor,
                UpperLeft,
                UpperRight,
                MiddleLeft,
                MiddleRight,
                TopCenter,
                LowerLeft,
                LowerRight,
                BottomCenter,
                Center,
            ] {
                candidate.anchor = anchor;
                let probe = layer(p, &candidate)?;
                if check(p, &candidate, &probe, &others).is_empty() {
                    if let Some(item) = others.iter_mut().find(|v| v.0 == *id) {
                        item.3 = ratio(envelope(&probe), &Frame::from(&*p));
                    }
                    p.overlays[i].anchor = anchor;
                    break;
                }
            }
            if let Some(change) = changes.iter_mut().find(|v| v["id"] == *id) {
                change["after"] = json!(p.overlays[i]);
            }
        }
    }
    enforce(&before, p)?;
    let report = inspect(p, &json!({}))?;
    let unresolved = report["rows"].as_array().unwrap().iter().any(|r| {
        ids.iter().any(|id| r["overlay_id"] == *id)
            && r["warnings"].as_array().is_some_and(|v| !v.is_empty())
    });
    let unresolved = unresolved && !fields.is_empty();
    if unresolved && args["confirm"] == true {
        return Err(bad("所选包装存在遮挡、裁切或越界，请调整后重新预览"));
    }
    p.workspace.sound_style.manual.retain(|_, v| !v.is_empty());
    let reused = json!(before.packaging) == json!(p.packaging)
        && json!(before.overlays) == json!(p.overlays)
        && before.workspace.sound_style.manual == p.workspace.sound_style.manual;
    Ok(json!({"changes":changes,"kept":kept,"layout":report,"blocked":unresolved,"reused":reused}))
}
pub(super) fn subtitle_fields(p: &super::styles::Packaging) -> Value {
    let mut raw = json!(p.theme_overrides);
    raw["outline"] = json!(p.subtitle_outline.or(p.theme_overrides.outline));
    raw["shadow"] = json!(p.subtitle_shadow.or(p.theme_overrides.shadow));
    raw
}
pub fn enforce(before: &ProjectFile, p: &ProjectFile) -> Result<()> {
    for (id, keys) in &before.workspace.sound_style.manual {
        if keys.is_empty() {
            continue;
        }
        let fields = |p: &ProjectFile| -> Result<Value> {
            if id == "@subtitles" {
                return Ok(subtitle_fields(&p.packaging));
            }
            let o = p
                .overlays
                .iter()
                .find(|o| o.overlay_id == *id)
                .ok_or_else(|| EditorError::locked_target("不能移除锁定模板"))?;
            let d = o.design.clone().unwrap_or_default();
            let mut v = json!(d.theme_overrides);
            let cfg = p.packaging.card(o)?;
            let effective = json!({"title_font":cfg.typography.title_font,"body_font":cfg.typography.body_font,
                "scale":cfg.slots[&o.slot_type].scale,"orientation":cfg.slots[&o.slot_type].orientation,
                "primary_color":cfg.palette.primary_color,"secondary_color":cfg.palette.secondary_color,
                "bg_color":cfg.palette.bg_color,"accent_color":cfg.palette.accent_color,
                "bg_alpha":cfg.palette.bg_alpha,"border_color":cfg.palette.border_color});
            for (k, value) in effective.as_object().unwrap() {
                v[k] = value.clone()
            }
            let global = json!(p.packaging.theme_overrides);
            for k in ["outline", "shadow", "enter_ms", "exit_ms"] {
                if v[k].is_null() {
                    v[k] = global[k].clone()
                }
            }
            v["text"] = json!(o.text);
            v["anchor"] = json!(o.anchor);
            v["animation"] = json!(cfg.animation_default);
            v["fields"] = json!(d.fields);
            v["pack_code"] = json!(d.pack_code.as_ref().unwrap_or(&p.packaging.pack_code));
            Ok(v)
        };
        let (old, next) = (fields(before)?, fields(p)?);
        if keys.iter().any(|k| {
            old[k] != next[k]
                && p.workspace
                    .sound_style
                    .manual
                    .get(id)
                    .is_some_and(|v| v.contains(k))
        }) {
            return Err(EditorError::locked_target("请先解除对应模板参数锁"));
        }
    }
    Ok(())
}
