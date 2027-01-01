//! 节拍只在源时钟存一次。剪点和打点查询时分别投影到每个实际使用的实例。
use super::{media_index::required, model::*, time_map::TimeMap, workspace as ws};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
type Result<T> = std::result::Result<T, EditorError>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Grid {
    pub sha256: String,
    pub version: String,
    pub reviewer: Option<String>,
    pub covered: [u64; 2],
    pub beats_ms: Vec<u64>,
    pub downbeats_ms: Vec<u64>,
    pub candidates: Vec<f64>,
    pub confidence_bp: u16,
    pub ambiguous: bool,
}
fn invalid() -> EditorError {
    EditorError::invalid_input("节拍需严格递增、位于覆盖范围，重拍须属于节拍")
}
fn times(v: &Value) -> Result<Vec<u64>> {
    let rows: Vec<u64> = serde_json::from_value(v.clone()).map_err(|_| invalid())?;
    if rows.len() > 20000 || rows.windows(2).any(|v| v[0] >= v[1]) {
        return Err(invalid());
    }
    Ok(rows)
}
pub fn ambiguous(candidates: &[TempoCandidate]) -> bool {
    let Some(first) = candidates.first() else {
        return true;
    };
    candidates[1..]
        .iter()
        .filter(|v| v.confidence + 0.06 >= first.confidence)
        .any(|v| {
            let ratio = v.bpm / first.bpm;
            (ratio - 0.5).abs() < 0.02 || (ratio - 2.0).abs() < 0.04
        })
}
impl Grid {
    pub(super) fn validate(&self) -> Result<()> {
        let [s, e] = self.covered;
        if self.beats_ms.len() < 2
            || self.beats_ms.len() > 20000
            || s >= e
            || self.beats_ms.iter().any(|v| *v < s || *v >= e)
            || self
                .beats_ms
                .windows(2)
                .chain(self.downbeats_ms.windows(2))
                .any(|v| v[0] >= v[1])
            || self
                .downbeats_ms
                .iter()
                .any(|t| self.beats_ms.binary_search(t).is_err())
            || self.confidence_bp > 10000
            || !matches!(self.version.as_str(), "energy-comb-v1" | "manual-v1")
            || self.version == "manual-v1"
                && self.reviewer.as_deref().is_none_or(|v| v.trim().is_empty())
            || self.candidates.len() > 8
            || self.candidates.iter().any(|v| !(20.0..=400.).contains(v))
        {
            return Err(invalid());
        }
        Ok(())
    }
    pub fn bpm(&self) -> f64 {
        let mut diffs = self
            .beats_ms
            .windows(2)
            .map(|w| w[1] - w[0])
            .collect::<Vec<_>>();
        diffs.sort_unstable();
        60000. / diffs[diffs.len() / 2] as f64
    }
    pub fn manual(args: &Value, sha: String, duration: u64) -> Result<Self> {
        let mut grid = Self {
            sha256: sha,
            version: "manual-v1".into(),
            reviewer: Some(required(args, "reviewer")?.into()),
            covered: serde_json::from_value(
                args.get("covered")
                    .cloned()
                    .unwrap_or_else(|| json!([0, duration])),
            )
            .map_err(|_| invalid())?,
            beats_ms: times(&args["beats_ms"])?,
            downbeats_ms: times(
                &args
                    .get("downbeats_ms")
                    .cloned()
                    .unwrap_or_else(|| json!([])),
            )?,
            candidates: serde_json::from_value(
                args.get("candidates").cloned().unwrap_or_else(|| json!([])),
            )
            .map_err(|_| invalid())?,
            confidence_bp: serde_json::from_value(
                args.get("confidence_bp").cloned().unwrap_or(json!(10000)),
            )
            .map_err(|_| invalid())?,
            ambiguous: args["ambiguous"] == true,
        };
        if args.get("ambiguous").is_some_and(|v| !v.is_boolean()) {
            return Err(invalid());
        }
        grid.validate()?;
        if grid.covered[1] > duration {
            return Err(invalid());
        }
        if grid.candidates.is_empty() {
            grid.candidates.push(grid.bpm())
        }
        grid.ambiguous |= grid.candidates.iter().skip(1).any(|v| {
            let ratio = v / grid.candidates[0];
            (ratio - 2.).abs() < 0.04 || (ratio - 0.5).abs() < 0.02
        });
        grid.validate()?;
        Ok(grid)
    }
    pub fn onsets(sha: String, pcm: &[i16], start: u64) -> Option<Self> {
        let times = super::rhythm::detect_pcm_onsets(pcm, 16000);
        let candidates = super::rhythm::fit_comb_tempo_candidates(&times, 40., 220., 6);
        let top = candidates.first()?;
        let e = start + pcm.len() as u64 / 16;
        let mut beats = times
            .iter()
            .map(|s| start + (s * 1000.).round() as u64)
            .filter(|t| *t < e)
            .collect::<Vec<_>>();
        beats.dedup();
        // 只有四拍分组的重音长期占优时才报告推测重拍，不能把每第四拍当标注。
        let peaks = beats
            .iter()
            .map(|t| {
                let k = ((t - start) * 16) as usize;
                pcm[k.saturating_sub(320)..(k + 960).min(pcm.len())]
                    .iter()
                    .map(|v| v.unsigned_abs())
                    .max()
                    .unwrap_or(0)
            })
            .collect::<Vec<_>>();
        let mut sorted = peaks.clone();
        sorted.sort_unstable();
        let median = *sorted.get(sorted.len() / 2)? as f64;
        let accents = beats
            .iter()
            .zip(peaks)
            .filter_map(|(&t, peak)| (peak as f64 > median * 1.4).then_some(t))
            .collect::<Vec<_>>();
        // 缺拍时不按数组序号续推重拍。只采用实际听到的强起音，并按局部周期验证分组。
        let valid = accents
            .windows(2)
            .filter(|pair| {
                let mut gaps = beats
                    .windows(2)
                    .filter(|r| pair[0] <= r[0] && r[1] <= pair[1])
                    .map(|r| r[1] - r[0])
                    .collect::<Vec<_>>();
                gaps.sort_unstable();
                if gaps.len() < 2 {
                    return false;
                }
                let period = gaps[(gaps.len() - 1) / 2];
                let cycles = (pair[1] - pair[0]) as f64 / period as f64;
                (cycles - 4.).abs() < 0.35 || (cycles - 8.).abs() < 0.55
            })
            .count();
        let downbeats = if valid >= 3 && valid * 4 >= accents.len().saturating_sub(1) * 3 {
            accents
        } else {
            vec![]
        };
        let grid = Self {
            sha256: sha,
            version: "energy-comb-v1".into(),
            reviewer: None,
            covered: [start, e],
            beats_ms: beats,
            downbeats_ms: downbeats,
            confidence_bp: (top.confidence * 10000.).round() as u16,
            ambiguous: ambiguous(&candidates),
            candidates: candidates.iter().map(|c| c.bpm).collect(),
        };
        grid.validate().ok()?;
        Some(grid)
    }
}
/// 只计实际可听的 A3 及其被选用的节拍表，曲库标签编辑不使节拍失效。
pub fn binding(p: &ProjectFile) -> Result<String> {
    let mut items = vec![];
    for c in p
        .audio_clips
        .iter()
        .filter(|v| v.track_id == "a3" && !v.muted && v.volume > 0.001)
    {
        let path = Path::new(&c.path);
        let sha = super::delivery::fingerprint(path)?;
        let grid = p
            .workspace
            .sound_style
            .beats
            .get(&sha)
            .cloned()
            .or_else(|| super::library_tags::for_track(path));
        if let Some(g) = &grid {
            g.validate()?;
            if g.sha256 != sha {
                return Err(ws::conflict());
            }
        }
        items.push((c, sha, grid));
    }
    ws::digest(&(
        items,
        effective_audio_track_export_state(p, "a3"),
        &p.time_jumps,
    ))
}
pub fn has_grid(p: &ProjectFile) -> bool {
    !p.workspace.sound_style.beats.is_empty()
        || p.audio_clips.iter().any(|a| {
            a.track_id == "a3"
                && !a.muted
                && a.volume > 0.001
                && super::library_tags::for_track(Path::new(&a.path)).is_some()
        })
}
pub fn record(p: &mut ProjectFile, args: &Value, manual: bool) -> Result<Value> {
    let id = required(args, "clip_id")?;
    let c = p
        .audio_clips
        .iter()
        .find(|c| c.track_id == "a3" && c.clip_id == id)
        .ok_or_else(ws::conflict)?;
    let path = Path::new(&c.path);
    let sha = super::delivery::fingerprint(path)?;
    let duration = c.source_duration_ms;
    if duration == 0 {
        return Err(invalid());
    }
    let grid = if manual {
        Grid::manual(args, sha.clone(), duration)?
    } else {
        if let Some(old) = p.workspace.sound_style.beats.get(&sha) {
            old.validate()?;
            if old.sha256 != sha {
                return Err(ws::conflict());
            }
            let visible = c.source_in_ms
                ..c.source_in_ms
                    .saturating_add(c.effective_source_duration_ms());
            if old.covered[0] <= visible.start && visible.end <= old.covered[1]
                || old.version == "manual-v1"
            {
                return Ok(json!({"grid":old,"reused":true,"projection":query(p)?}));
            }
        }
        let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
        let start = c.source_in_ms.min(duration.saturating_sub(120000));
        let pcm = super::automix::decode_clip_pcm_16k(
            &tools,
            path,
            start,
            (duration - start).min(120000),
        );
        Grid::onsets(sha.clone(), &pcm, start)
            .ok_or_else(|| EditorError::invalid_input("未获得足够的能量起音，请手工打点"))?
    };
    if super::delivery::fingerprint(path)? != sha {
        return Err(ws::conflict());
    }
    let periods: Vec<_> = grid
        .beats_ms
        .windows(2)
        .map(|v| json!([v[0], 60000. / (v[1] - v[0]) as f64]))
        .collect();
    p.workspace.sound_style.beats.insert(sha, grid.clone());
    p.last_rhythm = None;
    Ok(json!({"grid":grid,"local_bpm":periods,"projection":query(p)?}))
}
fn allowed(p: &ProjectFile, c: &AudioClip, ms: u64, g: &Grid, protected: &[(u64, u64)]) -> bool {
    if g.confidence_bp < 8000
        || g.ambiguous
        || c.locked
        || ms < c.start_ms.saturating_add(c.fade_in_ms)
        || ms >= c.end_ms().saturating_sub(c.fade_out_ms)
    {
        return false;
    }
    if p.audio_clips.iter().any(|v| {
        v.track_id == "a3"
            && v.clip_id != c.clip_id
            && !v.muted
            && v.volume > 0.001
            && v.start_ms <= ms
            && ms < v.end_ms()
    }) {
        return false;
    }
    !blocked(p, protected, ms)
}
pub fn blocked(p: &ProjectFile, protected: &[(u64, u64)], at: u64) -> bool {
    let a = at.saturating_sub(120);
    let b = at.saturating_add(120);
    let mut active = p.audio_clips.iter().filter(|c| {
        c.track_id == "a3" && !c.muted && c.volume > 0.001 && c.start_ms <= at && at < c.end_ms()
    });
    if let Some(c) = active.next() {
        if active.next().is_some()
            || c.locked
            || at < c.start_ms.saturating_add(c.fade_in_ms)
            || at >= c.end_ms().saturating_sub(c.fade_out_ms)
        {
            return true;
        }
    }
    p.findings
        .iter()
        .any(|f| f.in_speech && f.start_ms < b && a < f.end_ms)
        || protected.iter().any(|&(s, e)| s < b && a < e)
        || super::editorial::protects(p, a, b)
        || p.primary_video_track().is_some_and(|v| {
            v.clips.iter().any(|c| {
                c.start_ms <= at
                    && at < c.end_ms()
                    && (c.locked
                        || at
                            < c.start_ms
                                .saturating_add(c.transition_duration_ms.unwrap_or(0))
                        || at < c.start_ms.saturating_add(c.fade_in_ms)
                        || at >= c.end_ms().saturating_sub(c.fade_out_ms))
            })
        })
}
#[derive(Default)]
pub struct Projection {
    pub beats: BTreeSet<u64>,
    pub down: BTreeSet<u64>,
    pub safe: BTreeSet<u64>,
    pub rows: Vec<Value>,
    pub missing: Vec<String>,
    pub focus: Option<String>,
}
pub fn project(p: &ProjectFile, focus: Option<&str>) -> Result<Projection> {
    let mut out = Projection {
        focus: focus.map(str::to_owned),
        ..Default::default()
    };
    let (mute, gain, lock) = effective_audio_track_export_state(p, "a3");
    if mute || gain <= 0.001 {
        return Ok(out);
    }
    let mut hashes = BTreeMap::new();
    let protected = super::draft::speech_protected_spans(p);
    let mut veto = BTreeSet::new();
    for c in p.audio_clips.iter().filter(|v| {
        v.track_id == "a3" && !v.muted && v.volume > 0.001 && focus.is_none_or(|id| id == v.clip_id)
    }) {
        if !hashes.contains_key(&c.path) {
            hashes.insert(
                c.path.clone(),
                super::delivery::fingerprint(Path::new(&c.path))?,
            );
        }
        let sha = &hashes[&c.path];
        let library = if p.workspace.sound_style.beats.contains_key(sha) {
            None
        } else {
            super::library_tags::for_track(Path::new(&c.path))
        };
        let Some(g) = p.workspace.sound_style.beats.get(sha).or(library.as_ref()) else {
            out.missing.push(c.clip_id.clone());
            continue;
        };
        g.validate()?;
        if g.sha256 != *sha || !(0.25..=4.).contains(&c.speed) {
            return Err(ws::conflict());
        }
        let map = TimeMap {
            start: c.source_in_ms,
            end: c
                .source_in_ms
                .saturating_add(c.effective_source_duration_ms()),
            output: c.start_ms,
            // 源文件提前结束时不把有效拍点拉长到后面的补静音区。
            duration: c
                .duration_ms
                .min((c.effective_source_duration_ms() as f64 / c.speed).round() as u64),
            points: &[],
        };
        if map.start < g.covered[0]
            || map.end > g.covered[1]
            || map.duration.abs_diff(c.duration_ms) > 1
        {
            out.missing.push(c.clip_id.clone())
        }
        for &t in &g.beats_ms {
            if t < map.start || t >= map.end {
                continue;
            }
            let at = map.at(t);
            if at >= c.end_ms() || at >= p.total_duration_ms() {
                continue;
            }
            let safe = !lock && allowed(p, c, at, g, &protected);
            out.beats.insert(at);
            if safe {
                out.safe.insert(at);
            } else {
                veto.insert(at);
            }
            let down = g.downbeats_ms.binary_search(&t).is_ok();
            if down {
                out.down.insert(at);
            }
            out.rows.push(json!({"clip_id":c.clip_id,"source_ms":t,"project_ms":at,"output_ms":p.shift_ms_for_time_jumps(at),"downbeat":down,
            "confidence_bp":g.confidence_bp,"ambiguous":g.ambiguous,"marker_only":!safe}));
        }
    }
    out.safe.retain(|t| !veto.contains(t));
    out.rows.sort_by_key(|v| v["project_ms"].as_u64());
    Ok(out)
}
pub fn query(p: &ProjectFile) -> Result<Value> {
    let result = project(p, None)?;
    Ok(
        json!({"beats":result.rows,"beats_ms":result.beats,"downbeats_ms":result.down,"safe_ms":result.safe,"missing_clips":result.missing}),
    )
}
pub fn summary(result: &Projection) -> RhythmSummary {
    let beats = result.beats.iter().copied().collect::<Vec<_>>();
    let mut periods = beats.windows(2).map(|w| w[1] - w[0]).collect::<Vec<_>>();
    periods.sort_unstable();
    RhythmSummary {
        source_used: "source_grid_v1".into(),
        source_clip_id: result.focus.clone(),
        analyzed_at: now_iso(),
        onset_count: beats.len(),
        bpm: periods.get(periods.len() / 2).map(|d| 60000. / *d as f64),
        t0_s: beats.first().copied().unwrap_or(0) as f64 / 1000.,
        mean_error_ms: None,
        candidates: vec![],
        beats_ms: beats,
        downbeats_ms: result.down.iter().copied().collect(),
    }
}
/// 单调一对一匹配。先最大化命中数，再最小化绝对偏差。容差取 Phase 0 的 70 ms。
fn metrics(reference: &[u64], pred: &[u64]) -> Result<Value> {
    let (n, m) = (reference.len(), pred.len());
    if n * m > 4000000 {
        return Err(EditorError::invalid_input("请按段评估节拍"));
    }
    let mut dp = vec![(0usize, 0u64); m + 1];
    let mut route = vec![0u8; (n + 1) * (m + 1)];
    for i in 1..=n {
        let mut corner = (0, 0);
        for j in 1..=m {
            let up = dp[j];
            let mut best = up.max(dp[j - 1]);
            let mut kind = if best == up { 1 } else { 2 };
            let d = reference[i - 1].abs_diff(pred[j - 1]);
            if d <= 70 {
                let hit = (corner.0 + 1, corner.1 + 70 - d);
                if hit >= best {
                    best = hit;
                    kind = 3;
                }
            }
            dp[j] = best;
            route[i * (m + 1) + j] = kind;
            corner = up;
        }
    }
    let (mut i, mut j) = (n, m);
    let mut delta = vec![];
    let mut pairs = vec![];
    while i > 0 && j > 0 {
        match route[i * (m + 1) + j] {
            3 => {
                i -= 1;
                j -= 1;
                delta.push(reference[i].abs_diff(pred[j]));
                pairs.push([reference[i], pred[j]]);
            }
            1 => i -= 1,
            _ => j -= 1,
        }
    }
    pairs.reverse();
    delta.sort_unstable();
    let count = delta.len();
    Ok(
        json!({"reference":n,"matched":count,"false_positives":m-count,"missed":n-count,
    "hit_rate":(n>0).then(||count as f64/n as f64),"mean_error_ms":(count>0).then(||delta.iter().sum::<u64>() as f64/count as f64),
    "p95_ms":delta.get((95*count).div_ceil(100).saturating_sub(1)),"pairs":pairs,"enough_beats":n>=50}),
    )
}
pub fn evaluate(args: &Value) -> Result<Value> {
    let mut out = json!({"tolerance_ms":70});
    for key in ["beats_ms", "downbeats_ms"] {
        let a = times(&args["reference"][key])?;
        let b = times(&args["observed"][key])?;
        out[key] = metrics(&a, &b)?;
    }
    if let Some(actual) = args.get("actual_ms") {
        out["landing"] = metrics(&times(&args["reference"]["beats_ms"])?, &times(actual)?)?;
    }
    Ok(out)
}
