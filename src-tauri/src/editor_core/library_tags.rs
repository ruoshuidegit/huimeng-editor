//! 曲库人工决定按完整内容身份单独保存，不允许目录重扫或旧探测任务覆盖。
use super::{
    beat_evidence::Grid,
    delivery,
    media_index::required,
    model::*,
    sound_library::{self as lib, SoundAssetEntry},
    workspace as ws,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};
type Result<T> = std::result::Result<T, EditorError>;
#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, deny_unknown_fields)]
struct Tags {
    mood_tags: BTreeSet<String>,
    instruments: BTreeSet<String>,
    intensity_bias: Option<String>,
}
impl Tags {
    fn parse(v: &Value) -> Result<Self> {
        let tags: Self = serde_json::from_value(v.clone())
            .map_err(|_| EditorError::invalid_input("标签格式无效"))?;
        if tags.mood_tags.len() + tags.instruments.len() > 100
            || tags
                .mood_tags
                .iter()
                .chain(&tags.instruments)
                .chain(&tags.intensity_bias)
                .any(|v| v.trim() != v || v.is_empty() || v.chars().count() > 48)
        {
            return Err(EditorError::invalid_input("单条标签需为 1–48 字"));
        }
        Ok(tags)
    }
    fn normalize(&mut self) {
        self.mood_tags = self.mood_tags.iter().map(|v| v.to_lowercase()).collect();
        self.instruments = self.instruments.iter().map(|v| v.to_lowercase()).collect();
        self.intensity_bias = self.intensity_bias.take().map(|v| v.to_lowercase());
    }
}
#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Revision {
    include: Tags,
    exclude: Tags,
    reviewer: String,
    reason: String,
}
#[derive(Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Notes {
    version: u64,
    manual: Revision,
    history: Vec<Revision>,
    suggested: Tags,
    model: Option<Value>,
    beats: Option<Grid>,
}
fn merge(e: &mut SoundAssetEntry, n: &Notes) {
    let mut rules = Tags {
        mood_tags: e.mood_tags.iter().cloned().collect(),
        instruments: e.instruments.iter().cloned().collect(),
        intensity_bias: e.intensity_bias.clone(),
    };
    rules.normalize();
    let m = &n.manual.include;
    let veto = &n.manual.exclude;
    let suggested = &n.suggested;
    let apply =
        |a: &BTreeSet<String>, b: &BTreeSet<String>, c: &BTreeSet<String>, d: &BTreeSet<String>| {
            a.iter()
                .chain(b)
                .chain(c)
                .filter(|v| !d.contains(*v))
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect::<Vec<_>>()
        };
    e.mood_tags = apply(
        &m.mood_tags,
        &rules.mood_tags,
        &suggested.mood_tags,
        &veto.mood_tags,
    );
    e.instruments = apply(
        &m.instruments,
        &rules.instruments,
        &suggested.instruments,
        &veto.instruments,
    );
    e.intensity_bias = [
        &m.intensity_bias,
        &rules.intensity_bias,
        &suggested.intensity_bias,
    ]
    .into_iter()
    .flatten()
    .find(|v| Some(*v) != veto.intensity_bias.as_ref())
    .cloned();
}
fn note_path(root: &Path, size: u64, sha: &str) -> PathBuf {
    root.join("sound-evidence-v1")
        .join(size.to_string())
        .join(format!("{sha}.json"))
}
fn lookup(root: &Path, file: &Path, size: u64) -> Result<Option<Notes>> {
    if !root
        .join("sound-evidence-v1")
        .join(size.to_string())
        .is_dir()
    {
        return Ok(None);
    }
    let sha = delivery::fingerprint(file)?;
    let path = note_path(root, size, &sha);
    if !path.is_file() {
        return Ok(None);
    }
    let mut n: Notes = ws::read(&path)?;
    if n.beats
        .as_ref()
        .is_some_and(|g| g.sha256 != sha || g.validate().is_err())
    {
        n.beats = None;
    }
    Ok(Some(n))
}
pub fn hydrate(root: &Path, entry: &mut SoundAssetEntry) {
    if !entry.online {
        return;
    }
    match lookup(root, Path::new(&entry.path), entry.size_bytes) {
        Ok(Some(notes)) => {
            merge(entry, &notes);
            if let Some(grid) = notes.beats {
                if !grid.ambiguous && grid.confidence_bp >= 8000 {
                    entry.bpm = Some(grid.bpm())
                }
            }
        }
        Ok(None) => {}
        Err(_) => entry.online = false,
    }
}
pub fn for_track(path: &Path) -> Option<Grid> {
    let root = editor_data_root().ok()?;
    lookup(&root, path, path.metadata().ok()?.len())
        .ok()??
        .beats
}
pub fn trusted_bpm(path: &Path) -> Option<f64> {
    let grid = for_track(path)?;
    (!grid.ambiguous && grid.confidence_bp >= 8000).then(|| grid.bpm())
}
pub fn filter_track(path: &Path, tags: &mut Vec<String>) {
    if let Ok(root) = editor_data_root() {
        if let Ok(Some(n)) = lookup(&root, path, path.metadata().map_or(0, |m| m.len())) {
            tags.retain(|v| !n.manual.exclude.mood_tags.contains(&v.to_lowercase()))
        }
    }
}
pub fn windows(duration: u64) -> Vec<[u64; 2]> {
    if duration == 0 {
        return vec![];
    }
    let count = (duration / 10000).clamp(1, 6);
    (0..count)
        .map(|i| {
            let start = if count == 1 {
                0
            } else {
                (duration - 10000) * i / (count - 1)
            };
            [start, (start + 10000).min(duration)]
        })
        .collect()
}
pub fn handle(root: &Path, args: &Value) -> Result<Value> {
    let id = args["bank_id"].as_u64().ok_or_else(ws::conflict)? as usize;
    let action = args["action"].as_str().unwrap_or("inspect");
    let entry = lib::raw_index_at(root)
        .entries
        .into_iter()
        .find(|e| e.bank_id == id && e.online && !e.user_removed)
        .ok_or_else(|| EditorError::not_found("曲库条目不存在或已离线"))?;
    let path = Path::new(&entry.path);
    let meta = path.metadata().map_err(ws::io_error)?;
    if entry.size_bytes != meta.len() || path.is_symlink() {
        return Err(ws::conflict());
    }
    let stamp = |m: &std::fs::Metadata| {
        m.modified()
            .ok()
            .and_then(|v| v.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
    };
    if stamp(&meta) != Some(entry.mtime_ms) {
        return Err(ws::conflict());
    }
    let sha = delivery::fingerprint(path)?;
    let file = note_path(root, entry.size_bytes, &sha);
    let _lock = ws::lock(&file.with_extension("lock"))?;
    let mut notes: Notes = if file.exists() {
        ws::read(&file)?
    } else {
        Notes::default()
    };
    if args
        .get("expected_version")
        .is_some_and(|v| v.as_u64() != Some(notes.version))
        || args
            .get("expected_sha256")
            .is_some_and(|v| v.as_str() != Some(&sha))
    {
        return Err(EditorError::invalid_input(
            "曲目或人工决定已更新，请重新读取标签",
        ));
    }
    let mut prior = entry.clone();
    merge(&mut prior, &notes);
    let previous = ws::digest(&notes)?;
    let mut votes = None;
    match action {
        "inspect" => {}
        "sample" => {
            let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
            let length = if entry.duration_ms > 0 {
                entry.duration_ms
            } else {
                lib::probe_duration_and_lyrics(&tools, path)
                    .ok_or_else(|| EditorError::invalid_input("无法取得音频时长"))?
                    .0
            };
            let mut samples = vec![];
            for [a, b] in windows(length) {
                let pcm = super::automix::decode_clip_pcm_16k(&tools, path, a, b - a);
                if pcm.is_empty() {
                    return Err(EditorError::invalid_input("曲库片段无法解码"));
                }
                let end = (a + pcm.len() as u64 / 16).min(b);
                let bytes = pcm.iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
                samples
                    .push(json!({"range":[a,end],"pcm_sha256":ws::hash(&bytes),"count":pcm.len()}));
            }
            if sha != delivery::fingerprint(path)? {
                return Err(ws::conflict());
            }
            return Ok(
                json!({"sha256":sha,"samples":samples,"sample_rate":16000,"model_used":false,"purpose":"覆盖与解码核对"}),
            );
        }
        "edit" => {
            // 缺字段表示未编辑，显式空数组才清空该维度。只改正标签不能抹去人工排除。
            let patch = |field: &str, prior: &Tags| -> Result<Tags> {
                let Some(change) = args.get(field) else {
                    return Ok(prior.clone());
                };
                let mut merged = json!(prior);
                for (k, v) in change.as_object().ok_or_else(ws::conflict)? {
                    merged[k] = v.clone();
                }
                Tags::parse(&merged)
            };
            let mut include = patch("include", &notes.manual.include)?;
            let mut exclude = patch("exclude", &notes.manual.exclude)?;
            include.normalize();
            exclude.normalize();
            // 新增排除可以直接撤销同一条旧确认，但反向操作需明确解除排除。
            if args.get("include").is_none() {
                include.mood_tags.retain(|v| !exclude.mood_tags.contains(v));
                include
                    .instruments
                    .retain(|v| !exclude.instruments.contains(v));
                if include.intensity_bias == exclude.intensity_bias {
                    include.intensity_bias = None;
                }
            }
            if !include.mood_tags.is_disjoint(&exclude.mood_tags)
                || !include.instruments.is_disjoint(&exclude.instruments)
                || include.intensity_bias.is_some()
                    && include.intensity_bias == exclude.intensity_bias
            {
                return Err(EditorError::invalid_input("相同标签不能同时确认和排除"));
            }
            if args.get("include").is_none() && args.get("exclude").is_none() {
                return Err(EditorError::invalid_input("请提供要编辑的标签"));
            }
            notes.history.push(notes.manual.clone());
            if notes.history.len() > 20 {
                notes.history.remove(0);
            }
            notes.manual = Revision {
                include,
                exclude,
                reviewer: required(args, "reviewer")?.into(),
                reason: required(args, "reason")?.into(),
            };
        }
        "undo" => {
            notes.manual = notes
                .history
                .pop()
                .ok_or_else(|| EditorError::invalid_input("没有可撤销的标签决定"))?
        }
        "beats" => notes.beats = Some(Grid::manual(args, sha.clone(), entry.duration_ms)?),
        "detect_beats" => {
            if notes.beats.is_some() {
                return Ok(json!({"bank_id":id,"reused":true,"beats":notes.beats}));
            }
            if entry.duration_ms == 0 {
                return Err(EditorError::invalid_input("请先完成曲目基础探测"));
            }
            let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
            let pcm =
                super::automix::decode_clip_pcm_16k(&tools, path, 0, entry.duration_ms.min(120000));
            notes.beats = Some(
                Grid::onsets(sha.clone(), &pcm, 0)
                    .ok_or_else(|| EditorError::invalid_input("节拍不足，请人工标注"))?,
            );
        }
        "suggestions" => {
            // 只接纳有来源证明的外部离线标注结果，不能由此启动推理。
            let data = &args["evidence"];
            if required(data, "sha256")? != sha
                || required(data, "origin")? != "imported"
                || entry.duration_ms == 0
            {
                return Err(ws::conflict());
            }
            for field in [
                "encoder_version",
                "vocabulary_version",
                "preprocess_version",
                "license",
            ] {
                required(data, field)?;
            }
            let covered: Vec<[u64; 2]> =
                serde_json::from_value(data["covered"].clone()).map_err(|_| ws::conflict())?;
            if covered.is_empty()
                || covered.len() > 6
                || covered
                    .iter()
                    .any(|[s, e]| s >= e || e - s > 10000 || *e > entry.duration_ms)
                || covered.windows(2).any(|v| v[0][1] > v[1][0])
            {
                return Err(ws::conflict());
            }
            let mut labels = Tags::parse(&data["suggestions"])?;
            labels.normalize();
            let scores: BTreeMap<String, f64> =
                serde_json::from_value(data["relative_scores"].clone())
                    .map_err(|_| ws::conflict())?;
            if scores.len() > 256
                || labels
                    .mood_tags
                    .iter()
                    .chain(&labels.instruments)
                    .chain(&labels.intensity_bias)
                    .any(|v| !scores.contains_key(v))
            {
                return Err(ws::conflict());
            }
            notes.suggested = labels;
            notes.model = Some(
                json!({"origin":"imported","covered":covered,"relative_scores":scores,"encoder_version":data["encoder_version"],
            "vocabulary_version":data["vocabulary_version"],"preprocess_version":data["preprocess_version"],"license":data["license"]}),
            );
        }
        _ => return Err(EditorError::invalid_input("无效的曲库标注操作")),
    }
    let mut effective = entry.clone();
    merge(&mut effective, &notes);
    let (mut accept, mut reject) = (0, 0);
    for (suggested, pos, neg) in [
        (
            &notes.suggested.mood_tags,
            &notes.manual.include.mood_tags,
            &notes.manual.exclude.mood_tags,
        ),
        (
            &notes.suggested.instruments,
            &notes.manual.include.instruments,
            &notes.manual.exclude.instruments,
        ),
    ] {
        accept += suggested.intersection(pos).count();
        reject += suggested.intersection(neg).count();
    }
    if let Some(bias) = notes.suggested.intensity_bias.as_ref() {
        accept += usize::from(notes.manual.include.intensity_bias.as_ref() == Some(bias));
        reject += usize::from(notes.manual.exclude.intensity_bias.as_ref() == Some(bias));
    }
    if accept + reject > 0 {
        votes = Some(accept as f64 / (accept + reject) as f64)
    }
    if action != "inspect" {
        notes.version += 1
    }
    let digest = ws::digest(&(
        id,
        &sha,
        &previous,
        action,
        &notes,
        entry.probe_version,
        &entry.mood_tags,
        &entry.instruments,
        &entry.intensity_bias,
    ))?;
    if action != "inspect" && args["confirm"] == true {
        let _guard = ws::lock(&root.join("library-merge.lock"))?;
        if args["plan"] != digest
            || delivery::fingerprint(path)? != sha
            || stamp(&path.metadata().map_err(ws::io_error)?) != Some(entry.mtime_ms)
            || !lib::raw_index_at(root).entries.iter().any(|v| {
                v.bank_id == id
                    && v.path == entry.path
                    && v.size_bytes == entry.size_bytes
                    && v.mtime_ms == entry.mtime_ms
                    && v.probe_version == entry.probe_version
                    && v.mood_tags == entry.mood_tags
                    && v.instruments == entry.instruments
                    && v.intensity_bias == entry.intensity_bias
                    && v.duration_ms == entry.duration_ms
                    && v.online
                    && !v.user_removed
            })
        {
            return Err(ws::conflict());
        }
        ws::write(&file, &notes)?;
    }
    let values = |v: &SoundAssetEntry| json!({"mood_tags":v.mood_tags,"instruments":v.instruments,"intensity_bias":v.intensity_bias});
    Ok(
        json!({"bank_id":id,"version":notes.version,"sha256":sha,"before":values(&prior),"effective":values(&effective),"rules":values(&entry),
    "probe_version":entry.probe_version,"tag_version":"layers-v1","manual":notes.manual,"suggestions":notes.suggested,"model":notes.model,
    "sample_plan":windows(entry.duration_ms),"beats":notes.beats,"accepted":accept,"rejected":reject,"agreement":votes,"plan":digest}),
    )
}
