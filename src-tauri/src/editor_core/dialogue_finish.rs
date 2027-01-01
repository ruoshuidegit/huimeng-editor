//! 按源时间和实例核准对白窗。原声、独立对白和分轨复用同一份双声道滤镜。
use super::{
    audio_finish::{self, AudioFinishPreset},
    delivery, ffmpeg,
    media_index::required,
    model::*,
    workspace as ws,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
type Result<T> = std::result::Result<T, EditorError>;
const RATE: u64 = 48;
const FADE: u64 = 12;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Window {
    pub track_id: String,
    pub clip_id: String,
    pub sha256: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub protected: Vec<(u64, u64)>,
    pub reviewer: String,
    pub reason: String,
}
fn bad(s: &str) -> EditorError {
    EditorError::invalid_input(s)
}
pub fn backend(m: &AudioMixSettings) -> Result<&'static str> {
    let preset = AudioFinishPreset::from_option(m.audio_finish_preset.as_deref());
    match m.denoise_backend.as_deref() {
        None => Ok("legacy"),
        Some("auto" | "ffmpeg" | "ai") if preset == AudioFinishPreset::Off => Ok("off"),
        Some("auto" | "ffmpeg") => Ok("ffmpeg"),
        Some("ai") => Err(EditorError::new(
            "MODEL_AUTHORIZATION_REQUIRED",
            403,
            "本次未固定已验收并单独授权的降噪模型，未处理声音",
        )),
        _ => Err(bad("未知降噪后端")),
    }
}
fn source<'a>(
    p: &'a ProjectFile,
    track: &str,
    id: &str,
    audible: bool,
) -> Result<(&'a Path, u64, u64, bool)> {
    let (mute, vol, lock) = effective_audio_track_export_state(p, track);
    if audible && (mute || vol <= 0.001) {
        return Err(bad("目标声轨当前不可听"));
    }
    match track {
        "a1" => {
            let c = p
                .primary_video_track()
                .and_then(|t| {
                    t.clips
                        .iter()
                        .find(|c| c.clip_id == id && (!audible || !c.muted && c.volume > 0.))
                })
                .ok_or_else(ws::conflict)?;
            let m = p
                .find_media(&c.media_id)
                .filter(|v| v.has_audio)
                .ok_or_else(ws::conflict)?;
            Ok((
                Path::new(&m.path),
                c.source_in_ms,
                m.duration_ms
                    .min(c.source_in_ms.saturating_add(c.source_used_ms())),
                lock || c.locked,
            ))
        }
        "a2" => {
            let c = p
                .audio_clips
                .iter()
                .find(|c| {
                    c.track_id == "a2" && c.clip_id == id && (!audible || !c.muted && c.volume > 0.)
                })
                .ok_or_else(ws::conflict)?;
            Ok((
                Path::new(&c.path),
                c.source_in_ms,
                c.source_in_ms
                    .saturating_add(c.effective_source_duration_ms()),
                lock || c.locked,
            ))
        }
        _ => Err(bad("仅支持 A1 已核实对白和 A2 独立对白")),
    }
}
/// 编辑后仅保留原实例及其真正切分出的同源子段，按源区间取交集，不按文件名或 ID 前缀推断。
pub(super) fn remap(old: &ProjectFile, next: &mut ProjectFile) -> Result<bool> {
    let prev = &old.audio_mix.denoise_windows;
    if prev.is_empty() || prev != &next.audio_mix.denoise_windows {
        return Ok(false);
    }
    let mut mapped = Vec::new();
    for w in prev {
        let (file, _, _, locked) = source(old, &w.track_id, &w.clip_id, false)?;
        let same = source(next, &w.track_id, &w.clip_id, false).ok();
        if same.is_some_and(|(path, a, b, _)| path == file && a <= w.start_ms && w.end_ms <= b) {
            mapped.push(w.clone());
            continue;
        }
        if locked {
            return Err(EditorError::locked_target("修改会影响已锁定的降噪范围"));
        }
        let mut ids = vec![w.clip_id.as_str()];
        let family = super::words::root(&old.workspace.guidance, &w.clip_id);
        for (child, parent) in &next.workspace.guidance.parents {
            if child != &w.clip_id
                && parent == family
                && source(old, &w.track_id, child, false).is_err()
            {
                ids.push(child)
            }
        }
        for id in ids {
            let Ok((path, a, b, _)) = source(next, &w.track_id, id, false) else {
                continue;
            };
            let (a, b) = (a.max(w.start_ms), b.min(w.end_ms));
            if b.saturating_sub(a) < 220 || delivery::fingerprint(path)? != w.sha256 {
                continue;
            }
            let mut part = w.clone();
            part.clip_id = id.into();
            part.start_ms = a;
            part.end_ms = b;
            part.protected = part
                .protected
                .into_iter()
                .filter_map(|(s, e)| {
                    let pair = (a.max(s), b.min(e));
                    (pair.0 < pair.1).then_some(pair)
                })
                .collect();
            mapped.push(part);
        }
    }
    if mapped == *prev {
        return Ok(false);
    }
    if mapped.is_empty() {
        next.audio_mix.audio_finish_preset = None;
    }
    next.audio_mix.denoise_windows = mapped;
    validate(next)?;
    Ok(true)
}
pub(super) fn guard_mix(old: &ProjectFile, new: &ProjectFile) -> Result<()> {
    if old.audio_mix.audio_finish_preset != new.audio_mix.audio_finish_preset
        && old.audio_mix.denoise_backend.is_some()
    {
        if old
            .audio_mix
            .denoise_windows
            .iter()
            .any(|w| source(old, &w.track_id, &w.clip_id, false).is_ok_and(|v| v.3))
        {
            return Err(EditorError::locked_target("目标对白的降噪参数已锁定"));
        }
        validate(new)?;
    }
    Ok(())
}

/// 时间跳转在成片中形成切点，监听未插黑的素材也必须在同一源样本旁路。
pub(super) fn for_output(p: &ProjectFile) -> Result<AudioMixSettings> {
    validate(p)?;
    let mut mix = p.audio_mix.clone();
    if backend(&mix)? != "ffmpeg" {
        return Ok(mix);
    }
    let jumps = p.time_jump_shifts_ms();
    if jumps.is_empty() {
        return Ok(mix);
    }
    for w in mix
        .denoise_windows
        .iter_mut()
        .filter(|w| w.track_id == "a2")
    {
        let c = p
            .audio_clips
            .iter()
            .find(|v| v.track_id == "a2" && v.clip_id == w.clip_id)
            .ok_or_else(ws::conflict)?;
        for &(at, _) in &jumps {
            if c.start_ms < at && at < c.end_ms() {
                let cut = c
                    .source_in_ms
                    .saturating_add(((at - c.start_ms) as f64 * c.speed).round() as u64);
                w.protected
                    .push((cut.saturating_sub(80), cut.saturating_add(35)));
            }
        }
        w.protected = super::draft::merge_intervals(std::mem::take(&mut w.protected));
    }
    Ok(mix)
}
pub fn validate(p: &ProjectFile) -> Result<()> {
    if backend(&p.audio_mix)? != "ffmpeg" {
        return Ok(());
    }
    let windows = &p.audio_mix.denoise_windows;
    if windows.is_empty() || windows.len() > 128 {
        return Err(bad("请提供 1–128 个已核实对白窗"));
    }
    let mut seen = std::collections::BTreeMap::new();
    for (i, w) in windows.iter().enumerate() {
        let (file, s, e, _) = source(p, &w.track_id, &w.clip_id, false)?;
        if !seen.contains_key(file) {
            seen.insert(file, delivery::fingerprint(file)?);
        }
        if w.sha256 != seen[file]
            || w.start_ms < s
            || w.end_ms > e
            || !(220..=30000).contains(&w.end_ms.saturating_sub(w.start_ms))
            || w.protected.iter().any(|&(a, b)| a >= b)
            || w.protected.windows(2).any(|pair| pair[0].1 > pair[1].0)
            || w.reason.trim().is_empty()
            || w.reviewer.trim().is_empty()
            || w.protected.len() > 256
            || windows[..i].iter().any(|v| {
                v.track_id == w.track_id
                    && v.clip_id == w.clip_id
                    && v.start_ms < w.end_ms
                    && w.start_ms < v.end_ms
            })
        {
            return Err(bad("对白窗重叠、来源改变或超出当前片段，请重新试听核对"));
        }
    }
    Ok(())
}
fn read_pcm(
    tools: &ffmpeg::FfmpegTools,
    path: &Path,
    start: u64,
    end: u64,
) -> Result<Vec<[f32; 2]>> {
    let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-ss",
        &format!("{:.3}", start as f64 / 1000.),
        "-i",
    ])
    .arg(path)
    .args([
        "-t",
        &format!("{:.3}", (end - start) as f64 / 1000.),
        "-vn",
        "-map",
        "0:a:0",
        "-ar",
        "48000",
        "-ac",
        "2",
        "-f",
        "f32le",
        "pipe:1",
    ]);
    let raw = super::regression::small_output(cmd)?;
    let pcm = raw
        .chunks_exact(8)
        .map(|v| {
            [
                f32::from_le_bytes(v[..4].try_into().unwrap()),
                f32::from_le_bytes(v[4..].try_into().unwrap()),
            ]
        })
        .collect::<Vec<_>>();
    if pcm.len().abs_diff(((end - start) * RATE) as usize) > 96
        || pcm.iter().flatten().any(|v| !v.is_finite())
    {
        return Err(bad("对白范围解码不完整"));
    }
    Ok(pcm)
}
pub(super) fn transients(pcm: &[[f32; 2]], start: u64) -> Vec<(u64, u64)> {
    let mut prev = 0.0f32;
    let mut out = vec![];
    for (i, block) in pcm.chunks(240).enumerate() {
        let peak = block.iter().flatten().fold(0f32, |p, v| p.max(v.abs()));
        if peak > 0.13 && peak > prev * 3.5 {
            let at = start + i as u64 * 5;
            out.push((at.saturating_sub(45), at + 105));
        }
        prev = peak.max(prev * 0.9);
    }
    super::draft::merge_intervals(out)
}
pub fn configure(p: &mut ProjectFile, args: &Value) -> Result<Value> {
    let requested = required(args, "backend")?;
    let preset = audio_finish::parse_preset_param(Some(required(args, "preset")?))?;
    let previous = p.audio_mix.denoise_windows.len();
    let mut mix = p.audio_mix.clone();
    mix.denoise_backend = Some(requested.into());
    mix.audio_finish_preset = preset;
    let selected = backend(&mix)?;
    let append = args["append"] == true && selected == "ffmpeg";
    if !append {
        mix.denoise_windows.clear();
    }
    for old in &p.audio_mix.denoise_windows {
        if (!append || mix.audio_finish_preset != p.audio_mix.audio_finish_preset)
            && source(p, &old.track_id, &old.clip_id, false).is_ok_and(|v| v.3)
        {
            return Err(EditorError::locked_target("不能覆盖锁定对白的降噪决定"));
        }
    }
    if selected == "ffmpeg" {
        let rows = args["windows"]
            .as_array()
            .filter(|v| !v.is_empty() && v.len() <= 128)
            .ok_or_else(|| bad("请逐项指定已核实对白窗"))?;
        let tools = ffmpeg::resolve_ffmpeg_tools()?;
        let mut remaining = 600_000;
        for row in rows {
            let id = required(row, "clip_id")?;
            let track = required(row, "track_id")?;
            let (path, s, e, locked) = source(p, track, id, true)?;
            if locked {
                return Err(EditorError::locked_target("目标对白已锁定"));
            }
            let a = row["start_ms"].as_u64().ok_or_else(ws::conflict)?;
            let b = row["end_ms"].as_u64().ok_or_else(ws::conflict)?;
            if a < s || b > e || !(220..=30000).contains(&b.saturating_sub(a)) || b - a > remaining
            {
                return Err(bad("单窗需在素材范围内且为 220–30000 ms，单次最多十分钟"));
            }
            remaining -= b - a;
            let hash = delivery::fingerprint(path)?;
            let mut protected: Vec<(u64, u64)> =
                serde_json::from_value(row.get("protect").cloned().unwrap_or_else(|| json!([])))
                    .map_err(|_| bad("保护区间格式错误"))?;
            if protected.iter().any(|&(l, r)| l >= r || l < a || r > b) {
                return Err(bad("保护区间超出对白窗"));
            }
            protected.extend(transients(&read_pcm(&tools, path, a, b)?, a));
            mix.denoise_windows.push(Window {
                track_id: track.into(),
                clip_id: id.into(),
                sha256: hash,
                start_ms: a,
                end_ms: b,
                protected: super::draft::merge_intervals(protected),
                reviewer: required(args, "reviewer")?.into(),
                reason: required(row, "reason")?.into(),
            });
        }
    }
    p.audio_mix = mix;
    let effective = for_output(p)?;
    let regions = effective
        .denoise_windows
        .iter()
        .map(|v| {
            ranges(&effective, &v.track_id, &v.clip_id, v.start_ms, v.end_ms)
                .into_iter()
                .map(|(a, b)| [a + v.start_ms, b + v.start_ms])
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let bypass = regions.iter().filter(|v| v.is_empty()).count();
    Ok(
        json!({"bypassed_windows":bypass,"operation":if append{"append"}else{"replace"},"previous_windows":previous,"requested":requested,"backend":selected,"sample_rate":48000,"channels":2,"latency_samples":if selected=="ffmpeg"{1200}else{0},
 "crossfade_ms":FADE,"windows":p.audio_mix.denoise_windows,"processed_source_ranges":regions,"model_used":false}),
    )
}
fn ranges(m: &AudioMixSettings, track: &str, id: &str, start: u64, end: u64) -> Vec<(u64, u64)> {
    let mut out = vec![];
    for w in m
        .denoise_windows
        .iter()
        .filter(|w| w.track_id == track && w.clip_id == id)
    {
        let mut a = w.start_ms.max(start).saturating_add(35);
        let b = w.end_ms.min(end).saturating_sub(80);
        for &(l, r) in &w.protected {
            if l >= b {
                break;
            }
            if l.saturating_sub(a) >= 100 {
                out.push((a - start, l - start))
            }
            a = a.max(r);
        }
        if b.saturating_sub(a) >= 100 {
            out.push((a - start, b - start))
        }
    }
    out.sort_unstable();
    out
}
/// 接在精确源区间之后、变速之前。切片两端与未处理干声各交叠 12 ms，拼回长度保持不变。
pub fn chain(
    m: &AudioMixSettings,
    track: &str,
    id: &str,
    start: u64,
    end: u64,
    label: &str,
) -> String {
    if !matches!(m.denoise_backend.as_deref(), Some("auto" | "ffmpeg"))
        || m.audio_finish_preset.is_none()
        || !matches!(track, "a1" | "a2")
    {
        return String::new();
    }
    let wet = ranges(m, track, id, start, end);
    if wet.is_empty() {
        return String::new();
    }
    let filter = audio_finish::build_cut_denoise_chain(AudioFinishPreset::from_option(
        m.audio_finish_preset.as_deref(),
    ));
    if filter.is_empty() {
        return String::new();
    }
    let mut pieces = vec![];
    let mut cursor = 0;
    for (a, b) in wet {
        pieces.push((cursor, a + FADE, false));
        pieces.push((a, b, true));
        cursor = b - FADE;
    }
    pieces.push((cursor, end - start, false));
    let prefix = format!("dn{label}");
    let mut chain=format!(",aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo,apad=whole_len={},atrim=end_sample={},asplit={}",(end-start)*RATE,(end-start)*RATE,pieces.len());
    for i in 0..pieces.len() {
        chain += &format!("[{prefix}in{i}]")
    }
    for (i, (a, b, apply)) in pieces.iter().enumerate() {
        let fx = if *apply { filter.as_str() } else { "" };
        chain+=&format!(";[{prefix}in{i}]atrim=start_sample={}:end_sample={},asetpts=PTS-STARTPTS{fx}[{prefix}out{i}]",a*RATE,b*RATE);
    }
    let mut last = format!("{prefix}out0");
    for i in 1..pieces.len() {
        chain += &format!(
            ";[{last}][{prefix}out{i}]acrossfade=ns={}:c1=tri:c2=tri",
            FADE * RATE
        );
        if i + 1 < pieces.len() {
            last = format!("{prefix}join{i}");
            chain += &format!("[{last}]")
        }
    }
    chain
}

fn stats(x: &[[f32; 2]]) -> Value {
    let n = x.len().max(1) as f64;
    let peak = x.iter().flatten().map(|v| v.abs()).fold(0f32, f32::max);
    let side = x
        .iter()
        .map(|s| ((s[0] - s[1]) as f64).powi(2))
        .sum::<f64>()
        / n;
    let mut floor = x
        .chunks(960)
        .map(|w| {
            w.iter().flatten().map(|v| (*v as f64).powi(2)).sum::<f64>() / (w.len() * 2) as f64
        })
        .collect::<Vec<_>>();
    floor.sort_by(f64::total_cmp);
    let db = |v: f64| 10. * v.max(1e-12).log10();
    json!({"samples":x.len(),"channels":2,"sample_rate":48000,"side_db":db(side/4.),"peak":peak,
 "clipped_samples":x.iter().flatten().filter(|v|v.abs()>=1.).count(),"floor_p10_db":db(floor[floor.len()/10]),"transients":transients(x,0)})
}
fn wav(data: &[[f32; 2]]) -> String {
    use base64::Engine;
    let mut bytes = Vec::with_capacity(44 + data.len() * 4);
    let n = (data.len() * 4) as u32;
    bytes.extend(b"RIFF");
    bytes.extend((n + 36).to_le_bytes());
    bytes.extend(b"WAVEfmt ");
    bytes.extend(16u32.to_le_bytes());
    bytes.extend(1u16.to_le_bytes());
    bytes.extend(2u16.to_le_bytes());
    bytes.extend(48000u32.to_le_bytes());
    bytes.extend(192000u32.to_le_bytes());
    bytes.extend(4u16.to_le_bytes());
    bytes.extend(16u16.to_le_bytes());
    bytes.extend(b"data");
    bytes.extend(n.to_le_bytes());
    for v in data.iter().flatten() {
        bytes.extend(((v.clamp(-1., 1.) * 32767.) as i16).to_le_bytes());
    }
    format!(
        "data:audio/wav;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}
pub fn compare(p: &ProjectFile, args: &Value) -> Result<Value> {
    validate(p)?;
    if backend(&p.audio_mix)? != "ffmpeg" {
        return Err(bad("当前未启用已核实的对白窗"));
    }
    let i = args["window"].as_u64().unwrap_or(0) as usize;
    let w = p
        .audio_mix
        .denoise_windows
        .get(i)
        .ok_or_else(|| bad("请先确认对白处理范围"))?;
    let (file, _, _, _) = source(p, &w.track_id, &w.clip_id, true)?;
    let tools = ffmpeg::resolve_ffmpeg_tools()?;
    let (a, b) = (w.start_ms, w.end_ms);
    let sample = |filter: &str| -> Result<(Value, Vec<[f32; 2]>)> {
        let command = |output: &str| {
            let mut cmd = ffmpeg::make_command(&tools.ffmpeg_bin);
            let fx=format!("[0:a:0]atrim=start={:.3}:end={:.3},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{filter}{output}[out]",a as f64/1000.,b as f64/1000.);
            cmd.args(["-nostdin", "-hide_banner", "-i"])
                .arg(file)
                .args(["-filter_complex", &fx, "-map", "[out]"]);
            cmd
        };
        let mut cmd = command("");
        cmd.args(["-f", "f32le", "pipe:1"]);
        let data = super::regression::small_output(cmd)?
            .chunks_exact(8)
            .map(|v| {
                [
                    f32::from_le_bytes(v[..4].try_into().unwrap()),
                    f32::from_le_bytes(v[4..].try_into().unwrap()),
                ]
            })
            .collect::<Vec<_>>();
        if data.is_empty() {
            return Err(bad("未解码出声音"));
        }
        let mut metrics = stats(&data);
        let mut loud = command(",loudnorm=print_format=json");
        loud.args(["-f", "null", "-"]);
        let lu = ffmpeg::parse_loudnorm_stats(&super::regression::inspect_log(loud)?);
        metrics["lufs"] = json!(lu.as_ref().map(|v| v.input_i));
        metrics["true_peak_dbtp"] = json!(lu.map(|v| v.input_tp));
        Ok((metrics, data))
    };
    // 旧版仅在 A1 做逐镜降噪，独立 A2 的对照应为原干声。
    let legacy = if w.track_id == "a1" {
        audio_finish::build_cut_denoise_chain(AudioFinishPreset::from_option(
            p.audio_mix.audio_finish_preset.as_deref(),
        ))
    } else {
        String::new()
    };
    let effective = for_output(p)?;
    let scoped = chain(&effective, &w.track_id, &w.clip_id, a, b, "listen");
    let (old, x) = sample(&legacy)?;
    let (new, y) = sample(&scoped)?;
    if delivery::fingerprint(file)? != w.sha256 {
        return Err(ws::conflict());
    }
    let mut report = json!({"source_range":[a,b],"old":old,"current":new,"compensated_samples":1200,
    "review_required":true,"protected":effective.denoise_windows[i].protected,"baseline":if w.track_id=="a1"{"legacy_ffmpeg"}else{"dry"}});
    if args["listen"] == true {
        if b - a > 12000 {
            return Err(bad("盲听切片最多 12 秒"));
        }
        let flip = uuid::Uuid::new_v4().as_bytes()[0] % 2 == 1;
        report["audio"] = if flip {
            json!([wav(&x), wav(&y)])
        } else {
            json!([wav(&y), wav(&x)])
        };
        report["current_index"] = json!(if flip { 1 } else { 0 });
    }
    Ok(report)
}
