//! 声音、模板与整剧规则均在副本上预演。只有确认的结果进入工程历史。
use super::{beat_evidence as beat, model::*, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};
type Result<T> = std::result::Result<T, EditorError>;
#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct State {
    pub beats: BTreeMap<String, beat::Grid>,
    pub series: Option<Value>,
    pub manual: BTreeMap<String, Vec<String>>,
}
impl State {
    pub fn empty(&self) -> bool {
        self == &Self::default()
    }
}
pub(super) fn used(p: &ProjectFile) -> bool {
    let advanced = |v: &super::styles::Overrides| {
        v.enter_ms.is_some()
            || v.exit_ms.is_some()
            || v.shadow.is_some()
            || v.outline.is_some()
            || v.emphasis_color.is_some()
    };
    !p.workspace.sound_style.empty()||!p.packaging.cue_styles.is_empty()||p.packaging.subtitle_outline.is_some()||p.packaging.subtitle_shadow.is_some()
        || p.audio_mix.denoise_backend.is_some()
        || advanced(&p.packaging.theme_overrides)
        || p.overlays.iter().any(|v| {
            v.design
                .as_ref()
                .is_some_and(|d| advanced(&d.theme_overrides))
        })
}
pub(super) fn mark(p: &mut ProjectFile) {
    if !p.workspace.required.iter().any(|s| s == "sound-style-v1") {
        p.workspace.required.push("sound-style-v1".into())
    }
}
pub fn handle(p: &mut ProjectFile, path: &Path, method: &str, args: &Value) -> Result<Value> {
    match method {
        "beat.evaluate" => return beat::evaluate(args),
        "beat.query" => return beat::query(p),
        "audio.compare" => return super::dialogue_finish::compare(p, args),
        "template.inspect" => return super::templates::inspect(p, args),
        "series.inspect" => return super::series::inspect(p, path, args),
        _ => (),
    }
    let mut next = p.clone();
    push_project_snapshot(&mut next, "声音与整剧风格");
    let mut result = match method {
        "audio.denoise" => super::dialogue_finish::configure(&mut next, args)?,
        "beat.record" | "beat.detect" => beat::record(&mut next, args, method == "beat.record")?,
        "template.apply" => super::templates::apply(&mut next, args)?,
        "series.plan" => super::series::apply(&mut next, path, args)?,
        _ => return Err(EditorError::invalid_input("未知风格操作")),
    };
    check_project_capacity(&next)?;
    let digest = ws::digest(&(
        method,
        &p.project_id,
        p.revision,
        p.write_seq.get(),
        &p.workspace.sound_style,
        &result,
        &next.workspace.sound_style,
        &next.audio_mix,
        &next.overlays,
        &next.packaging,
    ))?;
    if args["confirm"] == true {
        if args["plan"] != digest {
            return Err(ws::conflict());
        }
        if result["reused"] != true {
            mark(&mut next);
            next.revision += 1;
            next.touch();
            if !method.starts_with("beat.") {
                next.last_render = None;
                next.last_jianying_export = None;
                next.last_stems_export = None;
                next.last_clips_zip_export = None;
            }
            *p = next;
        }
    }
    result["plan"] = json!(digest);
    result["revision"] = json!(p.revision);
    Ok(result)
}
