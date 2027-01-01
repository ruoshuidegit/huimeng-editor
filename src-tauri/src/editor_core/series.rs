//! 固定计划按叙事顺序计算；本集采纳不写其他集，也不取“最后完成”的片尾。
use super::{media_index::required, model::*, workspace as ws};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, EditorError>;
fn invalid() -> EditorError {
    EditorError::invalid_input("请核对剧集身份、集序、镜头、规则来源、适用范围和版本")
}
fn scope(p: &ProjectFile, key: &str, local: &str) -> Result<String> {
    if let Some(b) = &p.cloud_binding {
        let (url, user) = super::review_windows::owner().ok_or_else(ws::conflict)?;
        if !super::cloud::is_same_origin(&url, &b.base_url)
            || b.episode_ids.len() != 1
            || p.workspace
                .episodes
                .get(&b.episode_ids[0].to_string())
                .is_none_or(|v| v["account"] != user)
        {
            return Err(ws::conflict());
        }
        ws::digest(&("site", url, user, b.project_id, key))
    } else {
        if local.trim().is_empty() {
            return Err(invalid());
        }
        ws::digest(&("local", local, key))
    }
}
fn ep_id(p: &ProjectFile) -> String {
    p.cloud_binding
        .as_ref()
        .and_then(|b| b.episode_ids.first())
        .map(ToString::to_string)
        .unwrap_or_else(|| p.project_id.clone())
}
fn checked(p: &ProjectFile) -> Result<&Value> {
    let plan = p
        .workspace
        .sound_style
        .series
        .as_ref()
        .ok_or_else(invalid)?;
    if plan["project_id"] != p.project_id
        || plan["episode_id"] != ep_id(p)
        || plan["scope"]
            != scope(
                p,
                required(plan, "series_key")?,
                plan["local_series_id"].as_str().unwrap_or(""),
            )?
    {
        return Err(ws::conflict());
    }
    Ok(plan)
}
fn policy(rule: &Value, ep: &str, id: &str) -> Option<u8> {
    let rank = match rule["scope"].as_str()? {
        "default" => 0,
        "series" => 1,
        "episode" if rule["episode_id"] == ep => 2,
        "shot" if rule["episode_id"] == ep && rule["clip_id"] == id => 3,
        _ => return None,
    };
    Some(rank + if rule["locked"] == true { 4 } else { 0 })
}
fn resolve(rules: &[Value], ep: &str, id: &str, conflicts: &mut Vec<Value>) -> Value {
    // 样式按参数继承。单镜改字体时仍保留整剧字号、颜色等未覆盖的值。
    let mut expanded = vec![];
    for rule in rules {
        if rule["field"] == "subtitle_style" {
            for (name, value) in rule["value"].as_object().into_iter().flatten() {
                let mut sub = rule.clone();
                sub["field"] = json!(format!("subtitle_style.{name}"));
                sub["value"] = value.clone();
                expanded.push(sub);
            }
        } else {
            expanded.push(rule.clone())
        }
    }
    let rules = &expanded;
    let mut winners: BTreeMap<String, (u8, Vec<Value>)> = BTreeMap::new();
    for rule in rules {
        if rule["confirmed"] != true {
            continue;
        }
        let Some(rank) = policy(rule, ep, id) else {
            continue;
        };
        let field = rule["field"].as_str().unwrap_or("");
        let (weight, values) = winners.entry(field.into()).or_default();
        if *weight < rank {
            values.clear();
            *weight = rank
        }
        if *weight == rank
            && !values
                .iter()
                .any(|v| v["value"] == rule["value"] && v["range"] == rule["range"])
        {
            values.push(rule.clone())
        }
    }
    let mut result = json!({});
    for (name, (_, values)) in winners {
        if values.len() == 1 {
            if let Some(property) = name.strip_prefix("subtitle_style.") {
                result["subtitle_style"]["value"][property] = values[0]["value"].clone();
                result["subtitle_style"]["fields"][property] = values[0].clone();
            } else {
                result[name] = values[0].clone()
            }
        } else {
            conflicts.push(json!({"episode_id":ep,"clip_id":id,"field":name,"choices":values}))
        }
    }
    result
}
fn validate_rule(r: &Value) -> Result<()> {
    for k in ["reason", "source", "field", "scope"] {
        required(r, k)?;
    }
    if !matches!(
        r["scope"].as_str(),
        Some("default" | "series" | "episode" | "shot")
    ) || r["version"].as_u64().is_none_or(|n| n == 0)
        || r["value"].is_null()
        || r["confirmed"] != true
        || r["locked"] == true && r["source"] != "manual"
    {
        return Err(invalid());
    }
    match required(r, "field")? {
        "pack_code" => {
            super::styles::config(required(r, "value")?)?;
        }
        "subtitle_style" => {
            let props = r["value"].as_object().ok_or_else(invalid)?;
            if props.is_empty()
                || props.keys().any(|s| {
                    !matches!(
                        s.as_str(),
                        "subtitle_font"
                            | "subtitle_color"
                            | "subtitle_size_ratio"
                            | "emphasis_color"
                            | "outline"
                            | "shadow"
                    )
                })
            {
                return Err(invalid());
            }
            let overrides: super::styles::Overrides =
                serde_json::from_value(r["value"].clone()).map_err(|_| invalid())?;
            super::styles::Packaging {
                theme_overrides: overrides,
                ..Default::default()
            }
            .validate()?;
        }
        "anchor" => {
            let _: NineGridAnchor =
                serde_json::from_value(r["value"].clone()).map_err(|_| invalid())?;
        }
        "music_cooldown" | "location_interval" => {
            if r["scope"] == "shot" && r["field"] == "music_cooldown" {
                return Err(invalid());
            }
            if r["value"].as_u64().is_none_or(|v| v > 80) {
                return Err(invalid());
            }
        }
        "pause" => {
            if r["range"].as_array().is_none_or(|v| v.len() != 2) || r["scope"] != "shot" {
                return Err(invalid());
            }
        }
        "best_take" | "intro" | "motif" | "flashback_tone" | "system_sound" => {
            required(r, "value")?;
        }
        _ => return Err(invalid()),
    }
    Ok(())
}
fn music(p: &ProjectFile) -> Result<Vec<Value>> {
    let mut clips = vec![];
    let (mute, gain, _) = effective_audio_track_export_state(p, "a3");
    if mute || gain <= 0.001 {
        return Ok(clips);
    }
    for c in p
        .audio_clips
        .iter()
        .filter(|c| c.track_id == "a3" && !c.muted && c.volume > 0.001)
    {
        let sha = super::delivery::fingerprint(Path::new(&c.path))?;
        clips.push(json!({"digest":sha,"clip_id":c.clip_id,"start":c.start_ms,"end":c.end_ms(),
            "source_in":c.source_in_ms,"speed":c.speed,"volume":c.volume,"gain":gain,"envelope":c.gain_points,
            "fade_in":c.fade_in_ms,"fade_out":c.fade_out_ms}));
    }
    clips.sort_by_key(|v| v["start"].as_u64());
    Ok(clips)
}
fn facts(p: &ProjectFile, row: &Value) -> Result<Value> {
    let id = ep_id(p);
    let number = row["number"]
        .as_u64()
        .filter(|n| *n > 0 && *n <= 100000)
        .ok_or_else(invalid)?;
    if row["episode_id"] != id
        || p.cloud_binding
            .as_ref()
            .is_some_and(|b| b.episode_numbers.as_slice() != [number as i64])
    {
        return Err(invalid());
    }
    if row.get("role_ids").is_some_and(|v| {
        !v.is_object()
            || v.as_object()
                .unwrap()
                .values()
                .any(|id| id.as_str().is_none_or(|s| s.trim().is_empty()))
    }) {
        return Err(invalid());
    }
    let mut shots = vec![];
    for c in &p.primary_video_track().ok_or_else(invalid)?.clips {
        let r = c.cloud_ref.as_ref();
        let supplied = &row["facts"][&c.clip_id];
        let names: Vec<String> = if supplied["characters"].is_array() {
            serde_json::from_value(supplied["characters"].clone()).map_err(|_| invalid())?
        } else {
            let mut names = r.map(|v| v.characters.clone()).unwrap_or_default();
            for card in p.overlays.iter().filter(|v| {
                v.slot_type == "character_intro"
                    && c.start_ms <= v.start_ms
                    && v.start_ms < c.end_ms()
            }) {
                if !names.contains(&card.text) {
                    names.push(card.text.clone());
                }
            }
            names
        };
        let mut roles = vec![];
        for name in names {
            let name = name.trim();
            if name.is_empty() {
                return Err(invalid());
            }
            let role = row["role_ids"][name]
                .as_str()
                .map(str::to_string)
                .or_else(|| {
                    p.cloud_characters
                        .iter()
                        .find(|v| v.name == name)
                        .and_then(|v| v.character_id.map(|n| n.to_string()))
                });
            // 不按同名跨工程合并。缺少共同角色 ID 只在当前集内推断。
            if role.as_deref().is_some_and(|v| v.trim().is_empty()) {
                return Err(invalid());
            }
            roles.push(json!({"id":role.map(|s|format!("role:{s}")).unwrap_or_else(||format!("unlinked:{id}:{name}")),"name":name}));
        }
        let loc = supplied["location"]
            .as_str()
            .or_else(|| r.and_then(|v| v.scene_location.as_deref()))
            .or_else(|| {
                p.overlays
                    .iter()
                    .find(|v| {
                        v.slot_type == "plot_caption"
                            && c.start_ms <= v.start_ms
                            && v.start_ms < c.end_ms()
                    })
                    .map(|v| v.text.as_str())
            });
        shots.push(json!({"clip_id":c.clip_id,"range":[c.start_ms,c.end_ms()],"characters":roles,"location":loc,"media_id":c.media_id,
        "take_id":r.map(|v|&v.take_id),"source_in_ms":c.source_in_ms,"speed":c.speed}));
    }
    if row["facts"].as_object().is_some_and(|m| {
        m.keys()
            .any(|id| !shots.iter().any(|s| s["clip_id"] == *id))
    }) {
        return Err(invalid());
    }
    let sources = super::media_index::sources(p)?;
    Ok(
        json!({"project_id":p.project_id,"episode_id":id,"number":number,"shots":shots,"music":music(p)?,"sources":sources}),
    )
}
fn calculate(rows: &[Value], rules: &[Value], selected: &BTreeSet<String>) -> Result<Value> {
    let mut first = BTreeSet::new();
    let mut locations = BTreeMap::<String, u64>::new();
    let mut used = BTreeMap::<String, u64>::new();
    let mut outputs = vec![];
    let mut conflicts = vec![];
    for row in rows {
        let ep = required(row, "episode_id")?;
        let n = row["number"].as_u64().ok_or_else(invalid)?;
        let mut shots = vec![];
        let mut shown = vec![];
        let mut blocked = vec![];
        let global = resolve(rules, ep, "", &mut conflicts);
        let cooldown = global["music_cooldown"]["value"].as_u64().unwrap_or(2);
        let cooling: Vec<_> = used
            .iter()
            .filter(|(_, last)| n.saturating_sub(**last) <= cooldown)
            .map(|(s, _)| s.clone())
            .collect();
        for shot in row["shots"].as_array().ok_or_else(invalid)? {
            let id = required(shot, "clip_id")?;
            let chosen = resolve(rules, ep, id, &mut conflicts);
            let mut debut = vec![];
            for actor in shot["characters"].as_array().ok_or_else(invalid)? {
                let key = required(actor, "id")?.to_owned();
                let name = required(actor, "name")?.to_owned();
                if first.insert(key) {
                    debut.push(name)
                } else if !shown.contains(&name) {
                    shown.push(name)
                }
            }
            let mut show_location = false;
            if let Some(place) = shot["location"].as_str().filter(|s| !s.trim().is_empty()) {
                let interval = chosen["location_interval"]["value"].as_u64().unwrap_or(1);
                if locations
                    .get(place)
                    .is_none_or(|v| n.saturating_sub(*v) > interval)
                {
                    show_location = true;
                    locations.insert(place.into(), n);
                } else if !blocked.iter().any(|s| s == place) {
                    blocked.push(place.to_string());
                }
            }
            shots.push(json!({"clip_id":id,"range":shot["range"],"first":debut,"location":shot["location"],"show_location":show_location,"rules":chosen}));
        }
        shown.retain(|name| {
            !shots.iter().any(|s| {
                s["first"]
                    .as_array()
                    .is_some_and(|v| v.iter().any(|a| a == name))
            })
        });
        let repeated: Vec<_> = row["music"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| cooling.iter().any(|v| m["digest"] == *v))
            .collect();
        for m in row["music"].as_array().into_iter().flatten() {
            used.insert(required(m, "digest")?.into(), n);
        }
        outputs.push(json!({"episode_id":ep,"number":n,"project_id":row["project_id"],"selected":selected.contains(ep),
      "introduced":shown,"blocked_locations":blocked,"cooling":cooling,"repeated_music":repeated,"shots":shots,"rules":global}));
    }
    Ok(json!({"episodes":outputs,"conflicts":conflicts}))
}
fn plan(p: &ProjectFile, path: &Path, args: &Value) -> Result<Value> {
    let key = required(args, "series_key")?;
    let local = args["local_series_id"].as_str().unwrap_or("");
    let scope_id = scope(p, key, local)?;
    let selected: BTreeSet<String> =
        serde_json::from_value(args["selected"].clone()).map_err(|_| invalid())?;
    if selected.is_empty() {
        return Err(invalid());
    }
    let episodes = args["episodes"]
        .as_array()
        .filter(|v| !v.is_empty() && v.len() <= 80)
        .ok_or_else(invalid)?;
    let mut rows = vec![];
    let mut ids = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    let mut projects = BTreeSet::new();
    for row in episodes {
        let other;
        let current = if row["episode_id"] == ep_id(p) {
            p
        } else {
            let file = Path::new(required(row, "path")?);
            if file == path || file.is_symlink() {
                return Err(invalid());
            }
            other = load_project(file)?;
            &other
        };
        if current.cloud_binding.is_some() != p.cloud_binding.is_some()
            || scope(current, key, local)? != scope_id
            || !projects.insert(current.project_id.clone())
            || !ids.insert(ep_id(current))
            || !numbers.insert(row["number"].as_u64().ok_or_else(invalid)?)
        {
            return Err(invalid());
        }
        rows.push(facts(current, row)?)
    }
    if !selected.is_subset(&ids) || !ids.contains(&ep_id(p)) {
        return Err(invalid());
    }
    rows.sort_by_key(|v| v["number"].as_u64());
    let rules = args["rules"]
        .as_array()
        .filter(|v| v.len() <= 512)
        .ok_or_else(invalid)?;
    let mut approved = rules
        .iter()
        .filter(|r| r["confirmed"] == true)
        .cloned()
        .collect::<Vec<_>>();
    for rule in &approved {
        validate_rule(rule)?;
        if matches!(rule["scope"].as_str(), Some("episode" | "shot"))
            && !rows.iter().any(|v| {
                v["episode_id"] == rule["episode_id"]
                    && (rule["scope"] != "shot"
                        || v["shots"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|c| c["clip_id"] == rule["clip_id"]))
            })
        {
            return Err(invalid());
        }
    }
    approved.sort_by_cached_key(Value::to_string);
    approved.dedup();
    let mut output = calculate(&rows, &approved, &selected)?;
    // 已确认的人工锁不能因下一份计划漏传而解除。
    if let Some(previous) = p.workspace.sound_style.series.as_ref() {
        for rule in previous["approved_rules"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v["locked"] == true)
        {
            if approved.contains(rule) {
                continue;
            }
            let id = ws::digest(rule)?;
            if args["unlock_rules"]
                .as_array()
                .is_some_and(|v| v.contains(&json!(id)))
                && args["manual"] == true
            {
                continue;
            }
            output["conflicts"].as_array_mut().unwrap().push(json!({"episode_id":ep_id(p),"field":rule["field"],"locked_rule":rule,"rule_id":id}));
        }
    }
    // 选择哪些集提交是本次事务的范围，不应改变同一叙事计划的版本号。
    let hash = ws::digest(&(&scope_id, &rows, &approved))?;
    output["scope"] = json!(scope_id);
    output["series_key"] = json!(key);
    output["local_series_id"] = json!(local);
    output["version"] = json!(hash);
    output["approved_rules"] = json!(approved);
    output["limited"] = json!(rows.len() < 2 || numbers.iter().copied().ne(1..=rows.len() as u64));
    output["drafts"] = json!(output["episodes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|v| v["selected"] == true)
        .collect::<Vec<_>>());
    Ok(output)
}
pub fn inspect(p: &ProjectFile, path: &Path, args: &Value) -> Result<Value> {
    if let Some(file) = args["add_path"].as_str() {
        let other = load_project(Path::new(file))?;
        if other.project_id == p.project_id
            || p.cloud_binding.is_some() != other.cloud_binding.is_some()
            || scope(p, "check", "check")? != scope(&other, "check", "check")?
        {
            return Err(ws::conflict());
        }
        return Ok(
            json!({"episode_id":ep_id(&other),"number":other.cloud_binding.as_ref().and_then(|b|b.episode_numbers.first()),
        "project_id":other.project_id,"name":other.name,"path":file}),
        );
    }
    if args["episodes"].is_array() {
        return plan(p, path, args);
    }
    Ok(match &p.workspace.sound_style.series {
        Some(_) => checked(p)?.clone(),
        None => json!({"limited":true,"reason":"独立工程尚未关联整剧计划"}),
    })
}
pub fn apply(p: &mut ProjectFile, path: &Path, args: &Value) -> Result<Value> {
    let before = p.clone();
    let mut proposal = plan(p, path, args)?;
    let ep = ep_id(p);
    let current = proposal["drafts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["episode_id"] == ep)
        .cloned()
        .ok_or_else(|| EditorError::invalid_input("当前集不在本次选定范围"))?;
    let blocked = proposal["conflicts"].as_array().unwrap().iter().any(|v| {
        args["selected"]
            .as_array()
            .unwrap()
            .contains(&v["episode_id"])
            || proposal["episodes"].as_array().unwrap().iter().any(|r| {
                r["episode_id"] == v["episode_id"]
                    && r["number"].as_u64() <= current["number"].as_u64()
            })
    });
    if blocked && args["confirm"] == true {
        return Err(EditorError::invalid_input("存在同级规则冲突，请先选择"));
    }
    let mut changes = vec![];
    let mut managed_pauses = vec![];
    if let Some(old) = before.workspace.sound_style.series.as_ref() {
        if let Some(owned) = old["managed_pauses"].as_array() {
            p.workspace
                .edits
                .protected
                .retain(|e| !owned.iter().any(|id| *id == e.id));
        }
    }
    let global = &current["rules"];
    if let Some(code) = global["pack_code"]["value"].as_str() {
        if p.packaging.pack_code != code {
            for item in &mut p.overlays {
                if p.workspace
                    .sound_style
                    .manual
                    .get(&item.overlay_id)
                    .is_some_and(|l| l.iter().any(|v| v == "pack_code"))
                {
                    let d = item.design.get_or_insert_with(Default::default);
                    d.pack_code
                        .get_or_insert_with(|| p.packaging.pack_code.clone());
                }
            }
            if p.tracks
                .iter()
                .any(|t| t.locked && matches!(t.kind.as_str(), "overlay" | "subtitle"))
            {
                return Err(EditorError::locked_target("整剧主题不能覆盖锁定轨"));
            }
            changes.push(json!({"pack_code":[p.packaging.pack_code,code]}));
            p.packaging.pack_code = code.into();
        }
    }
    if let Some(style) = global["subtitle_style"]["value"].as_object() {
        if p.tracks.iter().any(|t| t.kind == "subtitle" && t.locked) {
            return Err(EditorError::locked_target("字幕轨已锁定"));
        }
        let previous = json!(p.packaging.theme_overrides);
        let mut target = previous.clone();
        for (key, v) in style {
            if !matches!(
                key.as_str(),
                "subtitle_font"
                    | "subtitle_color"
                    | "subtitle_size_ratio"
                    | "emphasis_color"
                    | "outline"
                    | "shadow"
            ) {
                return Err(invalid());
            }
            if !p
                .workspace
                .sound_style
                .manual
                .get("@subtitles")
                .is_some_and(|keys| keys.contains(key))
            {
                match key.as_str() {
                    "outline" => {
                        p.packaging.subtitle_outline =
                            serde_json::from_value(v.clone()).map_err(|_| invalid())?
                    }
                    "shadow" => {
                        p.packaging.subtitle_shadow =
                            serde_json::from_value(v.clone()).map_err(|_| invalid())?
                    }
                    _ => target[key] = v.clone(),
                }
            }
        }
        p.packaging.theme_overrides = serde_json::from_value(target).map_err(|_| invalid())?;
        // 按实际写入的 f32 字段比较，否则 0.06 等值重开后会产生虚假差异。
        let prev = super::templates::subtitle_fields(&before.packaging);
        let after = super::templates::subtitle_fields(&p.packaging);
        if prev != after {
            changes.push(json!({"id":"@subtitles","before":prev,"after":after}))
        }
    }
    p.packaging.validate()?;
    let locks = p.workspace.sound_style.manual.get("@subtitles");
    // 只清除未锁定的旧分镜覆盖，整剧样式继续由主题提供。
    for style in p.packaging.cue_styles.values_mut() {
        let mut fields = json!(style);
        fields
            .as_object_mut()
            .unwrap()
            .retain(|name, v| !v.is_null() && locks.is_some_and(|l| l.contains(name)));
        *style = serde_json::from_value(fields).map_err(|_| invalid())?;
    }
    p.packaging.cue_styles.retain(|_, v| {
        json!(v)
            .as_object()
            .unwrap()
            .values()
            .any(|value| !value.is_null())
    });
    for s in current["shots"].as_array().unwrap() {
        let rule = &s["rules"];
        if let Some(fields) = rule["subtitle_style"]["fields"].as_object() {
            for cue in p.subtitles.iter().filter(|c| {
                s["range"][0].as_u64().unwrap() <= c.start_ms
                    && c.start_ms < s["range"][1].as_u64().unwrap()
            }) {
                let mut local = p
                    .packaging
                    .cue_styles
                    .get(&cue.cue_id)
                    .map(|v| json!(v))
                    .unwrap_or(json!({}));
                for (name, record) in fields {
                    if record["scope"] == "shot" && !locks.is_some_and(|l| l.contains(name)) {
                        local[name] = record["value"].clone();
                    }
                }
                if !local.as_object().unwrap().is_empty() {
                    p.packaging.cue_styles.insert(
                        cue.cue_id.clone(),
                        serde_json::from_value(local).map_err(|_| invalid())?,
                    );
                    p.packaging.subtitle_for(cue)?;
                }
            }
        }
        if let Some(pair) = rule["pause"]["range"].as_array() {
            let (a, b) = (
                pair[0].as_u64().ok_or_else(invalid)?,
                pair[1].as_u64().ok_or_else(invalid)?,
            );
            if a >= b || a < s["range"][0].as_u64().unwrap() || b > s["range"][1].as_u64().unwrap()
            {
                return Err(invalid());
            }
            let id = format!("series-{}", ws::digest(&(s["clip_id"].clone(), a, b))?);
            if !p.workspace.edits.protected.iter().any(|v| v.id == id) {
                managed_pauses.push(id.clone());
                p.workspace.edits.protected.push(super::editorial::Event {
                    id,
                    clip_id: required(s, "clip_id")?.into(),
                    kind: "pause".into(),
                    start_ms: a,
                    end_ms: b,
                    reason: required(&rule["pause"], "reason")?.into(),
                })
            }
        }
        for item in &mut p.overlays {
            if !(s["range"][0].as_u64().unwrap() <= item.start_ms
                && item.start_ms < s["range"][1].as_u64().unwrap())
            {
                continue;
            }
            let locks = p.workspace.sound_style.manual.get(&item.overlay_id);
            let old = json!(item);
            if let Some(anchor) = rule["anchor"]
                .get("value")
                .filter(|_| !locks.is_some_and(|v| v.iter().any(|x| x == "anchor")))
            {
                item.anchor = serde_json::from_value(anchor.clone()).map_err(|_| invalid())?;
            }
            if rule["pack_code"]["scope"] == "shot"
                && !locks.is_some_and(|v| v.iter().any(|x| x == "pack_code"))
            {
                item.design.get_or_insert_with(Default::default).pack_code =
                    Some(required(&rule["pack_code"], "value")?.to_owned())
            }
            if old != json!(item) {
                changes.push(json!({"id":item.overlay_id,"before":old,"after":item}))
            }
        }
    }
    if json!(before.packaging.cue_styles) != json!(p.packaging.cue_styles) {
        if p.tracks.iter().any(|t| t.kind == "subtitle" && t.locked) {
            return Err(EditorError::locked_target("字幕轨已锁定"));
        }
        changes.push(json!({"id":"@cue_styles","before":before.packaging.cue_styles,"after":p.packaging.cue_styles}));
    }
    if before.workspace.edits.protected != p.workspace.edits.protected {
        changes.push(json!({"id":"@pauses","before":before.workspace.edits.protected,"after":p.workspace.edits.protected}));
    }
    if json!(before.packaging) != json!(p.packaging) || json!(before.overlays) != json!(p.overlays)
    {
        let layout = super::templates::inspect(p, &json!({}))?;
        let unsafe_cards = layout["rows"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|r| r["warnings"].as_array().is_some_and(|w| !w.is_empty()))
        });
        if unsafe_cards && args["confirm"] == true {
            return Err(EditorError::invalid_input(
                "应用整剧主题将引起遮挡或裁切，请先调整",
            ));
        }
        proposal["layout"] = layout;
    }
    super::templates::enforce(&before, p)?;
    super::editorial::validate(&before, p)?;
    let mut saved = current;
    saved["reviewer"] = args["reviewer"].clone();
    saved["managed_pauses"] = json!(managed_pauses);
    saved["music_key"] = json!(ws::digest(&music(p)?)?);
    saved["approved_rules"] = proposal["approved_rules"].clone();
    saved["picture"] = json!(super::editorial::picture_key(p)?);
    saved["scope"] = proposal["scope"].clone();
    saved["version"] = proposal["version"].clone();
    saved["limited"] = proposal["limited"].clone();
    saved["series_key"] = proposal["series_key"].clone();
    saved["local_series_id"] = proposal["local_series_id"].clone();
    saved["roster"]=json!(proposal["episodes"].as_array().unwrap().iter().map(|v|json!({"episode_id":v["episode_id"],"number":v["number"],"project_id":v["project_id"]})).collect::<Vec<_>>());
    p.workspace.sound_style.series = Some(saved);
    proposal["changes"] = json!(changes);
    proposal["blocked"] = json!(
        blocked
            || proposal["layout"]["rows"]
                .as_array()
                .is_some_and(|rows| rows
                    .iter()
                    .any(|r| r["warnings"].as_array().is_some_and(|w| !w.is_empty())))
    );
    proposal["reused"] = json!(
        before.workspace.sound_style.series == p.workspace.sound_style.series
            && json!(before.packaging) == json!(p.packaging)
            && proposal["changes"] == json!([])
    );
    Ok(proposal)
}
fn active(p: &ProjectFile) -> Option<&Value> {
    let s = checked(p).ok()?;
    (s["picture"] == super::editorial::picture_key(p).ok()?).then_some(s)
}
pub fn shot_rule<'a>(p: &'a ProjectFile, id: &str, field: &str) -> Option<&'a str> {
    let current = active(p)?;
    current["shots"]
        .as_array()?
        .iter()
        .find(|r| r["clip_id"] == id)?["rules"][field]["value"]
        .as_str()
}
pub fn introduced(p: &ProjectFile, name: &str) -> bool {
    active(p).is_some_and(|v| {
        v["introduced"]
            .as_array()
            .is_some_and(|a| a.iter().any(|s| s == name))
    })
}
pub fn avoid_location(p: &ProjectFile, loc: &str, t: u64) -> bool {
    active(p).is_some_and(|v| {
        v["shots"].as_array().is_some_and(|a| {
            a.iter().any(|s| {
                s["location"] == loc
                    && s["show_location"] == false
                    && s["range"][0].as_u64().is_some_and(|l| l <= t)
                    && s["range"][1].as_u64().is_some_and(|r| t < r)
            })
        })
    })
}
pub fn music_scope(p: &ProjectFile, key: &str) -> Result<String> {
    let local = p
        .workspace
        .sound_style
        .series
        .as_ref()
        .and_then(|v| v["local_series_id"].as_str())
        .unwrap_or(&p.project_id);
    scope(p, key, local)
}
pub fn cooling(p: &ProjectFile, path: &Path) -> bool {
    active(p).is_some_and(|v| {
        v["cooling"].as_array().is_some_and(|a| {
            !a.is_empty()
                && super::delivery::fingerprint(path).is_ok_and(|h| a.iter().any(|d| *d == h))
        })
    })
}

pub fn adjacent(p: &ProjectFile, args: &Value) -> Result<Value> {
    let plan = checked(p)?;
    if plan["limited"] == true {
        return Err(ws::conflict());
    }
    if plan["picture"] != super::editorial::picture_key(p)?
        || plan["music_key"] != ws::digest(&music(p)?)?
    {
        return Err(ws::conflict());
    }
    let number = plan["number"].as_u64().ok_or_else(invalid)?;
    let needed: BTreeSet<_> = plan["roster"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .filter(|v| {
            v["number"]
                .as_u64()
                .is_some_and(|n| n.abs_diff(number) == 1)
        })
        .filter_map(|v| v["project_id"].as_str())
        .collect();
    if needed.is_empty() {
        return Err(ws::conflict());
    }
    let mut versions = BTreeMap::new();
    for row in args["adjacent"].as_array().ok_or_else(invalid)? {
        let file = Path::new(required(row, "project_path")?);
        let other = load_project(file)?;
        let sibling = checked(&other)?;
        if sibling["picture"] != super::editorial::picture_key(&other)?
            || sibling["music_key"] != ws::digest(&music(&other)?)?
        {
            return Err(ws::conflict());
        }
        let v = super::review::version(&other, required(row, "version_id")?)?;
        if !needed.contains(other.project_id.as_str())
            || sibling["scope"] != plan["scope"]
            || sibling["version"] != plan["version"]
            || versions.contains_key(&other.project_id)
            || v.revision != other.revision
            || v.sources != super::media_index::sources(&other)?
        {
            return Err(ws::conflict());
        }
        super::review::movie(file, v)?;
        let receipt = super::delivery::inspect(&other);
        if receipt["artifact_id"] != v.artifact_id
            || receipt["sha256"] != v.sha256
            || receipt["audition_passed"] != true
            || receipt["music_passed"] != true
        {
            return Err(ws::conflict());
        }
        versions.insert(other.project_id.clone(),json!({"project_id":other.project_id,"version_id":v.id,"sha256":v.sha256,"number":sibling["number"],"audition":true}));
    }
    if versions.len() != needed.len() {
        return Err(ws::conflict());
    }
    Ok(
        json!({"status":"verified","versions":versions,"plan_version":plan["version"],"scope":plan["scope"]}),
    )
}
pub fn issues(p: &ProjectFile) -> Vec<Value> {
    let Some(plan) = p.workspace.sound_style.series.as_ref() else {
        return vec![];
    };
    let mut warnings = vec![];
    if active(p).is_none() {
        return vec![json!({"code":"series_stale"})];
    }
    for c in p.primary_video_track().into_iter().flat_map(|t| &t.clips) {
        for field in [
            "motif",
            "system_sound",
            "flashback_tone",
            "best_take",
            "intro",
        ] {
            let Some(value) = shot_rule(p, &c.clip_id, field) else {
                continue;
            };
            let matches = match field {
                "best_take" => c.cloud_ref.as_ref().is_some_and(|r| r.take_id == value),
                "intro" => p.overlays.iter().any(|o| {
                    o.slot_type == "character_intro"
                        && o.text == value
                        && o.start_ms >= c.start_ms
                        && o.start_ms < c.end_ms()
                }),
                "flashback_tone" => c.visual_effect.as_deref() == Some(value),
                _ => p.audio_clips.iter().any(|a| {
                    a.track_id == if field == "motif" { "a3" } else { "a6" }
                        && !a.muted
                        && a.start_ms < c.end_ms()
                        && c.start_ms < a.end_ms()
                        && (a.label == value
                            || super::delivery::fingerprint(Path::new(&a.path))
                                .is_ok_and(|sha| sha == value))
                }),
            };
            if !matches {
                warnings.push(json!({"clip_id":c.clip_id,"code":field,"expected":value,"range":[c.start_ms,c.end_ms()]}))
            }
        }
    }
    for o in &p.overlays {
        let code = if o.slot_type == "character_intro" && introduced(p, &o.text) {
            "repeat_intro"
        } else if o.slot_type == "plot_caption" && avoid_location(p, &o.text, o.start_ms) {
            "repeat_location"
        } else {
            continue;
        };
        warnings.push(json!({"code":code,"overlay_id":o.overlay_id,"range":[o.start_ms,o.end_ms]}));
    }
    if let Ok(tracks) = music(p) {
        if ws::digest(&tracks).ok().as_deref() != plan["music_key"].as_str() {
            warnings.push(json!({"code":"series_music_stale"}))
        }
        for c in tracks {
            if plan["cooling"]
                .as_array()
                .is_some_and(|v| v.contains(&c["digest"]))
            {
                warnings.push(json!({"code":"music_cooldown","clip_id":c["clip_id"],"range":[c["start"],c["end"]]}))
            }
        }
    }
    warnings
}

pub(super) fn context(p: &ProjectFile) -> Value {
    if p.workspace.sound_style.series.is_none() {
        return json!({"status":"unbound","limited":true});
    }
    let Some(plan) = active(p) else {
        return json!({"status":"stale","limited":true});
    };
    json!({"status":"current","version":plan["version"],"introduced":plan["introduced"],"limited":plan["limited"]})
}
