//! A3 对白避让：只有配乐经过这层增益，A1 原声和手工包络保持独立。
use super::{
    automix::decode_clip_pcm_16k,
    draft::merge_intervals,
    ffmpeg::FfmpegTools,
    model::{
        stable_uuid, AudioClip, AudioMixSettings, AudioSceneClassification, EditorError,
        ProjectFile,
    },
};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::{Mutex, OnceLock},
    time::UNIX_EPOCH,
};
use webrtc_vad::{SampleRate, Vad, VadMode};

type Span = (u64, u64);
type VoiceCache = Mutex<HashMap<(String, u64, u64, u64, u64), Vec<Span>>>;
const ATTACK: u64 = 160;

fn voice_regions(pcm: &[i16]) -> Result<Vec<Span>, EditorError> {
    let frames: Vec<&[i16]> = pcm.chunks_exact(320).collect();
    if frames.is_empty() {
        return Ok(vec![]);
    }
    let mut frame_db: Vec<f64> = Vec::with_capacity(frames.len());
    let mut frame_zcr: Vec<f64> = Vec::with_capacity(frames.len());
    for frame in &frames {
        let sum_sq: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum_sq / frame.len() as f64).sqrt() / 32768.0;
        let db = 20.0 * rms.max(1e-6).log10();
        frame_db.push(db);
        let mut crossings = 0usize;
        for w in frame.windows(2) {
            if (w[0] >= 0) != (w[1] >= 0) {
                crossings += 1;
            }
        }
        frame_zcr.push(crossings as f64 / frame.len().max(1) as f64);
    }

    let mut vad = Vad::new_with_rate_and_mode(SampleRate::Rate16kHz, VadMode::VeryAggressive);
    let mut vad_hits: Vec<bool> = Vec::with_capacity(frames.len());
    for frame in &frames {
        vad_hits.push(
            vad.is_voice_segment(frame)
                .map_err(|_| EditorError::io_error("本机人声检测失败"))?,
        );
    }

    let mut all_db_clamped: Vec<f64> = frame_db.iter().map(|&d| d.max(-65.0)).collect();
    all_db_clamped.sort_by(|a, b| a.total_cmp(b));
    let p10_all = all_db_clamped[all_db_clamped.len() / 10];
    let p25_all = all_db_clamped[all_db_clamped.len() / 4];
    let p50_all = all_db_clamped[all_db_clamped.len() / 2];
    let p75_all = all_db_clamped[(all_db_clamped.len() * 3) / 4];

    let mut non_vad_db: Vec<f64> = frame_db
        .iter()
        .zip(&vad_hits)
        .filter(|(_, &hit)| !hit)
        .map(|(&d, _)| d.max(-65.0))
        .collect();
    non_vad_db.sort_by(|a, b| a.total_cmp(b));
    let floor_db = if non_vad_db.len() >= 10 {
        non_vad_db[non_vad_db.len() / 3]
    } else if p25_all > -38.0 && (p75_all - p25_all) < 7.0 {
        p25_all
    } else {
        p10_all.min(-42.0)
    };

    // 计算 ±2 秒滑窗局地底噪（优先非 VAD 帧），区分持续雨声/引擎底噪与前景人声起伏。
    let mut local_floor = vec![floor_db; frames.len()];
    if frames.len() >= 50 {
        let half = 100usize; // +/- 2.0s
        let mut non_vad_win = Vec::with_capacity(201);
        let mut all_win = Vec::with_capacity(201);
        for (i, out) in local_floor.iter_mut().enumerate() {
            let lo = i.saturating_sub(half);
            let hi = (i + half + 1).min(frames.len());
            non_vad_win.clear();
            all_win.clear();
            for j in lo..hi {
                let d = frame_db[j].max(-65.0);
                all_win.push(d);
                if !vad_hits[j] {
                    non_vad_win.push(d);
                }
            }
            if non_vad_win.len() >= 6 {
                non_vad_win.sort_by(|a, b| a.total_cmp(b));
                *out = non_vad_win[non_vad_win.len() / 3];
            } else {
                all_win.sort_by(|a, b| a.total_cmp(b));
                *out = all_win[all_win.len() / 10];
            }
        }
    }

    let build_spans = |gate_db: f64, min_local_snr: f64, reject_rain_zcr: bool| -> Vec<Span> {
        let mut spans: Vec<Span> = vec![];
        for i in 0..frames.len() {
            let is_v = vad_hits[i];
            let db = frame_db[i];
            let zcr = frame_zcr[i];
            // 宽带暴雨/风噪高过零率 (>0.34) 且缺乏相对局地底噪突起时，不判为人声。
            let looks_like_broadband_rain = reject_rain_zcr && zcr > 0.34 && db < local_floor[i] + 9.0;
            let looks_like_sub_rumble = reject_rain_zcr && zcr < 0.015 && db < local_floor[i] + 7.0;
            let above_local = db >= local_floor[i] + min_local_snr;
            if is_v && db >= gate_db && above_local && !looks_like_broadband_rain && !looks_like_sub_rumble {
                let at = i as u64 * 20;
                if let Some(last) = spans.last_mut().filter(|v| at <= v.1 + 180) {
                    last.1 = at + 20;
                } else {
                    spans.push((at, at + 20));
                }
            }
        }
        spans.retain(|v| v.1 - v.0 >= 240);
        spans
    };

    let mut spans = build_spans((-34.0_f64).max(floor_db + 5.5), 2.5, true);
    let elevated_ambient_floor = floor_db > -40.0 || (p25_all > -38.0 && (p75_all - p25_all) < 9.0);
    if frames.len() >= 250 && elevated_ambient_floor {
        let total_ms = (frames.len() as u64) * 20;
        let voiced_ms: u64 = spans.iter().map(|(a, b)| b - a).sum();
        if (voiced_ms as f64) > (total_ms as f64) * 0.62 {
            // 持续雨声/引擎/风雪强底噪场景下抬高前景信噪比门限，防止整段配乐被压死。
            spans = build_spans((-26.0_f64).max(p50_all + 3.5), 4.5, true);
            let voiced2: u64 = spans.iter().map(|(a, b)| b - a).sum();
            if (voiced2 as f64) > (total_ms as f64) * 0.68 {
                spans = build_spans((-22.0_f64).max(p75_all + 1.5), 6.0, true);
            }
        }
    }
    Ok(spans)
}

/// 识别系统播报区间（独立于普通对白与环境噪，确保系统语音播报始终清晰）。
pub fn detect_system_broadcast_spans(project: &ProjectFile) -> Vec<Span> {
    let mut raw: Vec<Span> = Vec::new();
    const SYS_MARKERS: &[&str] = &[
        "【系统",
        "[系统",
        "【播报",
        "【提示",
        "【警告",
        "【公告",
        "系统提示",
        "系统播报",
        "系统警告",
        "系统音",
        "机械音",
        "播报：",
        "广播：",
        "警告：",
        "提示：",
        "公告：",
        "本段规则",
        "规则一",
        "规则二",
        "规则三",
        "规则：",
        "欢迎进入",
        "倒计时",
    ];
    for sub in &project.subtitles {
        if sub.end_ms <= sub.start_ms {
            continue;
        }
        let role = sub.role.trim().to_ascii_lowercase();
        let is_sys_role = matches!(role.as_str(), "system" | "broadcast" | "announcement" | "system_voice");
        let is_sys_text = SYS_MARKERS.iter().any(|m| sub.text.contains(m));
        if is_sys_role || is_sys_text {
            raw.push((sub.start_ms, sub.end_ms));
        }
    }
    for clip in &project.audio_clips {
        if clip.track_id == "a2" && !clip.muted && clip.duration_ms > 0 {
            let lbl = clip.label.as_str();
            let vn = clip.voice_name.as_deref().unwrap_or("");
            if lbl.contains("系统") || lbl.contains("播报") || vn.contains("系统") {
                raw.push((clip.start_ms, clip.end_ms()));
            }
        }
    }
    merge_intervals(raw)
}

/// 区分持续环境噪、人物对白、系统播报、动作瞬态音效与原片自带音乐。
pub fn detect_audio_layers(
    tools: &FfmpegTools,
    project: &ProjectFile,
    non_silent_spans: &[Span],
    speech_spans: &[Span],
) -> AudioSceneClassification {
    let total_ms = project.total_duration_ms().max(1);
    let non_silent_ms: u64 = non_silent_spans.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
    let speech_ms: u64 = speech_spans.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
    let ambient_ratio = ((non_silent_ms as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    let speech_ratio = ((speech_ms as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
    let has_continuous_ambient = ambient_ratio >= 0.72 && (ambient_ratio - speech_ratio) >= 0.15;
    let system_broadcast_spans = detect_system_broadcast_spans(project);

    let mut action_sfx_raw: Vec<Span> = Vec::new();
    let mut orig_music_raw: Vec<Span> = Vec::new();
    if let Some(vt) = project.primary_video_track() {
        for clip in vt.clips.iter().filter(|c| !c.muted && c.volume > 0.01 && c.duration_ms > 0) {
            let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio) else {
                continue;
            };
            let pcm = decode_clip_pcm_16k(
                tools,
                Path::new(&asset.path),
                clip.source_in_ms,
                clip.source_used_ms().min(120_000),
            );
            if pcm.len() < 3200 {
                continue;
            }
            let rate = clip.speed.max(0.1);
            let bins = super::automix::compute_energy_bins_250ms(&pcm, 0, 1.0);
            let mut db_sorted: Vec<f64> = bins.iter().map(|(_, db)| *db).collect();
            db_sorted.sort_by(|a, b| a.total_cmp(b));
            let floor_db = db_sorted.get(db_sorted.len() / 4).copied().unwrap_or(-50.0);
            let mut tonal_run_start: Option<u64> = None;
            let mut tonal_run_end: u64 = 0;

            for (idx, &(off_ms, db)) in bins.iter().enumerate() {
                let tl_s = clip.start_ms + (off_ms as f64 / rate).round() as u64;
                let tl_e = (clip.start_ms + ((off_ms + 250) as f64 / rate).round() as u64).min(clip.end_ms());
                if tl_e <= tl_s {
                    continue;
                }
                let in_speech = speech_spans.iter().any(|&(a, b)| a < tl_e && b > tl_s);
                let prev_db = idx.checked_sub(1).and_then(|j| bins.get(j)).map_or(floor_db, |b| b.1);
                // 动作重音/瞬态峰值：非对白窗内相对前窗陡升 >= 9 dB 且高于底噪 >= 11 dB。
                if !in_speech && db >= floor_db + 11.0 && db - prev_db >= 9.0 {
                    action_sfx_raw.push((tl_s, tl_e));
                }
                // 检测原片自带音乐：持续 >= 3s、能量高于 -26 dBFS、且相邻能量方差低（非随机白噪）。
                let chunk_lo = idx * 4000;
                let chunk_hi = (chunk_lo + 4000).min(pcm.len());
                let slice = &pcm[chunk_lo..chunk_hi];
                let zcr = if slice.len() > 2 {
                    slice.windows(2).filter(|w| (w[0] >= 0) != (w[1] >= 0)).count() as f64
                        / slice.len() as f64
                } else {
                    0.0
                };
                // 音乐通常能量高且 ZCR 介于低沉轰鸣与白噪雨声之间（0.04..=0.22），且持续稳定
                let musical_bin = !in_speech && db >= -24.0 && db >= floor_db + 3.0 && (0.04..=0.22).contains(&zcr);
                if musical_bin {
                    if tonal_run_start.is_none() {
                        tonal_run_start = Some(tl_s);
                    }
                    tonal_run_end = tl_e;
                } else if let Some(rs) = tonal_run_start.take() {
                    if tonal_run_end.saturating_sub(rs) >= 3_000 {
                        orig_music_raw.push((rs, tonal_run_end));
                    }
                }
            }
            if let Some(rs) = tonal_run_start.take() {
                if tonal_run_end.saturating_sub(rs) >= 3_000 {
                    orig_music_raw.push((rs, tonal_run_end));
                }
            }
        }
    }

    let action_sfx_spans = merge_intervals(action_sfx_raw);
    let original_music_spans = merge_intervals(orig_music_raw);
    AudioSceneClassification {
        has_continuous_ambient,
        ambient_coverage_ratio: ambient_ratio,
        speech_coverage_ratio: speech_ratio,
        system_broadcast_spans,
        action_sfx_spans,
        original_music_suspected: !original_music_spans.is_empty(),
        original_music_spans,
    }
}

// 只缓存时间区间，不保存解码后的原声。长文件按 5 分钟分块，绕开单次解码上限。
pub(super) fn scan(tools: &FfmpegTools, path: &Path, start: u64, dur: u64) -> Result<Vec<Span>, EditorError> {
    static CACHE: OnceLock<VoiceCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let meta = path
        .metadata()
        .map_err(|_| EditorError::not_found("原片缺失，请重新关联后再检测对白"))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| v.as_millis() as u64);
    let key = (
        path.to_string_lossy().into_owned(),
        meta.len(),
        mtime,
        start,
        dur,
    );
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let mut spans = vec![];
    for off in (0..dur).step_by(300_000) {
        let len = (dur - off).min(300_000);
        let pcm = decode_clip_pcm_16k(tools, path, start + off, len);
        if pcm.is_empty() && len > 100 {
            return Err(EditorError::io_error("读取原片音频失败，无法检测对白"));
        }
        spans.extend(
            voice_regions(&pcm)?
                .into_iter()
                .map(|(a, b)| (a + off, b + off)),
        );
    }
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 256 {
        entries.clear();
    }
    entries.insert(key, spans.clone());
    Ok(spans)
}

#[derive(Clone, Debug, Default)]
pub(super) struct ClipAcousticProfile {
    pub voice_spans: Vec<(u64, u64)>, // 源片段内相对毫秒（未桥接）
    pub energy_50ms: Vec<(u64, f64)>, // (相对毫秒, RMS dBFS)
    pub noise_floor_db: f64,          // 活跃帧 p25 估计底噪
}

type AcousticProfileCache = Mutex<HashMap<(String, u64, u64, u64, u64), ClipAcousticProfile>>;

/// 单次解码 16kHz PCM，同时产出未桥接 VAD 人声区间、50ms RMS 能量包络与底噪估计。
pub(super) fn scan_voice_and_energy_50ms(
    tools: &FfmpegTools,
    path: &Path,
    start: u64,
    dur: u64,
) -> Result<ClipAcousticProfile, EditorError> {
    static CACHE: OnceLock<AcousticProfileCache> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    let meta = path
        .metadata()
        .map_err(|_| EditorError::not_found("原片缺失，请重新关联后再检测声学特征"))?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |v| v.as_millis() as u64);
    let key = (
        path.to_string_lossy().into_owned(),
        meta.len(),
        mtime,
        start,
        dur,
    );
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(hit.clone());
    }
    let mut voice_spans = Vec::new();
    let mut energy_50ms = Vec::new();
    for off in (0..dur).step_by(300_000) {
        let len = (dur - off).min(300_000);
        let pcm = decode_clip_pcm_16k(tools, path, start + off, len);
        if pcm.is_empty() && len > 100 {
            return Err(EditorError::io_error("读取原片音频失败，无法检测声学特征"));
        }
        voice_spans.extend(
            voice_regions(&pcm)?
                .into_iter()
                .map(|(a, b)| (a + off, b + off)),
        );
        for (idx, chunk) in pcm.chunks(800).enumerate() {
            if chunk.is_empty() {
                continue;
            }
            let sum_sq: f64 = chunk.iter().map(|&s| (s as f64) * (s as f64)).sum();
            let rms = (sum_sq / chunk.len() as f64).sqrt() / 32768.0;
            let db = 20.0 * rms.max(1e-6).log10();
            energy_50ms.push((off + (idx as u64) * 50, db));
        }
    }
    let mut non_voice_db: Vec<f64> = energy_50ms
        .iter()
        .filter(|&&(t, _)| !voice_spans.iter().any(|&(a, b)| t < b && t + 50 > a))
        .map(|&(_, db)| db.max(-65.0))
        .collect();
    let mut all_db: Vec<f64> = energy_50ms.iter().map(|&(_, db)| db.max(-65.0)).collect();
    non_voice_db.sort_by(|a, b| a.total_cmp(b));
    all_db.sort_by(|a, b| a.total_cmp(b));
    let noise_floor_db = if non_voice_db.len() >= 4 {
        non_voice_db[non_voice_db.len() / 4]
    } else if all_db.len() >= 4 {
        all_db[all_db.len() / 10].min(-45.0)
    } else {
        -55.0
    };
    let profile = ClipAcousticProfile {
        voice_spans,
        energy_50ms,
        noise_floor_db,
    };
    let mut entries = cache.lock().unwrap_or_else(|e| e.into_inner());
    if entries.len() >= 128 {
        entries.clear();
    }
    entries.insert(key, profile.clone());
    Ok(profile)
}

#[derive(Default, Debug, Clone, Serialize)]
pub struct Ducking {
    pub raw_spans: Vec<Span>,
    pub spans: Vec<Span>,
    pub detected: usize,
    pub attack_ms: u64,
    pub release_ms: u64,
    pub gain: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_spans: Vec<Span>,
    #[serde(default)]
    pub system_gain: f64,
    #[serde(default)]
    pub continuous_ambient_detected: bool,
    #[serde(default)]
    pub over_ducked_ratio: f64,
}
impl Ducking {
    pub fn new(mix: &AudioMixSettings, raw: Vec<Span>, detected: usize) -> Self {
        let release_ms = mix.music_release_ms.clamp(200, 2000);
        let attack_ms = mix.music_attack_ms.unwrap_or(ATTACK).clamp(80, 800);
        let bridge_ms = mix
            .music_bridge_gap_ms
            .unwrap_or(attack_ms + release_ms)
            .max(attack_ms + release_ms);
        let raw_spans = merge_intervals(raw);
        let mut spans: Vec<Span> = vec![];
        for (s, e) in raw_spans.iter().copied() {
            // 连续台词间不要刚抬高音量又立刻压低；支持更长句间桥接阈值消除呼吸抽吸。
            if let Some(last) = spans.last_mut().filter(|v| s <= v.1 + bridge_ms) {
                last.1 = e;
            } else {
                spans.push((s, e));
            }
        }
        let gain = if mix.music_duck {
            let cap_db = if mix.bgm_seamless_non_overlap == Some(true) {
                mix.bgm_floor_db.unwrap_or(-7.0).abs().clamp(2.0, 18.0)
            } else {
                24.0
            };
            10f64.powf(-mix.music_duck_db.clamp(2., cap_db) / 20.)
        } else {
            1.
        };
        let system_gain = if mix.music_duck {
            let cap_db = if mix.bgm_seamless_non_overlap == Some(true) {
                (mix.bgm_floor_db.unwrap_or(-7.0).abs() + 2.0).clamp(4.0, 18.0)
            } else {
                24.0
            };
            10f64.powf(-(mix.music_duck_db + 2.0).clamp(4., cap_db) / 20.)
        } else {
            1.
        };
        Self {
            raw_spans,
            spans,
            detected,
            gain,
            attack_ms,
            release_ms,
            system_spans: Vec::new(),
            system_gain,
            continuous_ambient_detected: false,
            over_ducked_ratio: 0.0,
        }
    }

    pub fn with_system_spans(mut self, raw_sys: Vec<Span>, total_ms: u64, continuous_ambient: bool) -> Self {
        let mut sys: Vec<Span> = vec![];
        let bridge_ms = self.attack_ms + self.release_ms;
        for (s, e) in merge_intervals(raw_sys) {
            if let Some(last) = sys.last_mut().filter(|v| s <= v.1 + bridge_ms) {
                last.1 = e;
            } else {
                sys.push((s, e));
            }
        }
        self.system_spans = sys;
        self.continuous_ambient_detected = continuous_ambient;
        if total_ms > 0 {
            let all = merge_intervals(
                self.spans
                    .iter()
                    .chain(self.system_spans.iter())
                    .copied()
                    .collect(),
            );
            let covered: u64 = all.iter().map(|(a, b)| b.saturating_sub(*a)).sum();
            self.over_ducked_ratio = ((covered as f64 / total_ms as f64).clamp(0.0, 1.0) * 1000.0).round() / 1000.0;
        }
        self
    }

    pub fn analyze(project: &ProjectFile, tools: &FfmpegTools) -> Result<Self, EditorError> {
        let mut spans = Vec::new();
        let mix = &project.audio_mix;
        let mut detected = 0;
        let (a1_muted, a1_vol, _) = super::model::effective_audio_track_export_state(project, "a1");
        let (a2_muted, a2_vol, _) = super::model::effective_audio_track_export_state(project, "a2");
        let has_project_subtitles = project.subtitles.iter().any(|sub| sub.end_ms > sub.start_ms);
        if !a1_muted && a1_vol > 0.001 {
            if let Some(track) = project
                .primary_video_track()
                .filter(|t| !t.muted && t.volume > 0.001)
            {
                for clip in track.clips.iter().filter(|c| !c.muted && c.volume > 0.001) {
                    let Some(asset) = project.find_media(&clip.media_id).filter(|a| a.has_audio)
                    else {
                        continue;
                    };
                    let start = clip.start_ms;
                    let end = clip.end_ms();
                    let mut cues: Vec<Span> = project
                        .subtitles
                        .iter()
                        .map(|sub| (sub.start_ms.max(start), sub.end_ms.min(end)))
                        .filter(|(a, b)| a < b)
                        .collect();
                    // 若整集完全无字幕，或该 >=4s 片段自身完全漏配字幕，则回退至 VAD 检测，
                    // 避免单条片头字幕导致全集未配字幕的对白失去闪避。
                    let allow_vad = cues.is_empty()
                        && (!has_project_subtitles || clip.duration_ms >= 4_000);
                    if allow_vad {
                        let rate = clip.speed.max(0.1);
                        let src = scan(
                            tools,
                            Path::new(&asset.path),
                            clip.source_in_ms,
                            clip.source_used_ms(),
                        )?;
                        for (a, b) in src {
                            let s = start + (a as f64 / rate).round() as u64;
                            let e = (start + (b as f64 / rate).round() as u64).min(end);
                            if e > s {
                                cues.push((s, e));
                                detected += 1
                            }
                        }
                    }
                    spans.extend(cues);
                }
            }
        }
        if !a2_muted && a2_vol > 0.001 {
            for c in project.audio_clips.iter().filter(|c| {
                c.track_id == "a2" && !c.muted && c.volume > 0.001 && c.duration_ms > 0
            }) {
                if c.stem_origin.as_deref() == Some("separated") {
                    let start = c.start_ms;
                    let end = c.end_ms();
                    let mut cues: Vec<Span> = project
                        .subtitles
                        .iter()
                        .map(|sub| (sub.start_ms.max(start), sub.end_ms.min(end)))
                        .filter(|(a, b)| a < b)
                        .collect();
                    let allow_vad = cues.is_empty()
                        && (!has_project_subtitles || c.duration_ms >= 4_000);
                    if allow_vad {
                        let rate = c.speed.max(0.1);
                        let src = scan(
                            tools,
                            Path::new(&c.path),
                            c.source_in_ms,
                            c.effective_source_duration_ms(),
                        )?;
                        for (a, b) in src {
                            let s = start + (a as f64 / rate).round() as u64;
                            let e = (start + (b as f64 / rate).round() as u64).min(end);
                            if e > s {
                                cues.push((s, e));
                                detected += 1;
                            }
                        }
                    }
                    spans.extend(cues);
                } else {
                    spans.push((c.start_ms, c.end_ms()));
                }
            }
        }
        let sys_spans = detect_system_broadcast_spans(project);
        let continuous_ambient = project
            .last_analysis
            .as_ref()
            .and_then(|a| a.audio_classification.as_ref())
            .is_some_and(|c| c.has_continuous_ambient);
        Ok(Self::new(mix, spans, detected).with_system_spans(
            sys_spans,
            project.total_duration_ms(),
            continuous_ambient,
        ))
    }
    pub fn for_export(project: &ProjectFile, tools: &FfmpegTools) -> Result<Self, EditorError> {
        let (a3_muted, a3_vol, _) = super::model::effective_audio_track_export_state(project, "a3");
        if project.audio_mix.music_duck
            && !a3_muted
            && a3_vol > 0.001
            && project
                .audio_clips
                .iter()
                .any(|a| a.track_id == "a3" && !a.muted)
        {
            let mut duck = Self::analyze(project, tools)?;
            let shifts = project.time_jump_shifts_ms();
            if !shifts.is_empty() {
                // 先按未桥接的原始语音区间跨跳时切分投影，再按成片时钟桥接，
                // 杜绝桥接区间跨切点被截断而丢失黑场后的全片闪避。
                let mut shifted_raw: Vec<Span> = Vec::new();
                for (s, e) in duck.raw_spans {
                    for (rs, re, _) in project.project_interval_across_time_jumps(s, e) {
                        shifted_raw.push((rs, re));
                    }
                }
                let mut shifted_sys: Vec<Span> = Vec::new();
                for (s, e) in duck.system_spans {
                    for (rs, re, _) in project.project_interval_across_time_jumps(s, e) {
                        shifted_sys.push((rs, re));
                    }
                }
                let continuous_ambient = duck.continuous_ambient_detected;
                let detected = duck.detected;
                duck = Self::new(&project.audio_mix, shifted_raw, detected)
                    .with_system_spans(shifted_sys, project.rendered_total_duration_ms(), continuous_ambient);
            }
            Ok(duck)
        } else {
            Ok(Self::new(&project.audio_mix, Vec::new(), 0))
        }
    }

    fn span_level(spans: &[Span], gain: f64, attack_ms: u64, release_ms: u64, at: u64) -> f64 {
        for &(s, e) in spans {
            if at + attack_ms < s {
                break;
            }
            if at >= e + release_ms {
                continue;
            }
            let x = if at < s {
                (s - at) as f64 / attack_ms as f64
            } else if at > e {
                (at - e) as f64 / release_ms as f64
            } else {
                0.
            };
            return gain + (1. - gain) * (0.5 - 0.5 * (x * std::f64::consts::PI).cos());
        }
        1.
    }

    pub fn level(&self, at: u64) -> f64 {
        let base = Self::span_level(&self.spans, self.gain, self.attack_ms, self.release_ms, at);
        if self.system_spans.is_empty() || self.system_gain >= base {
            base
        } else {
            base.min(Self::span_level(
                &self.system_spans,
                self.system_gain,
                self.attack_ms,
                self.release_ms,
                at,
            ))
        }
    }

    /// 单独的动态层不占用用户的 32 个编辑关键帧。每组最多 8 段，避免长片的滤镜表达式过深。
    /// 系统播报独立保护：若某区间含系统播报，叠加更清晰的独立避让保护层。
    pub fn filter(&self, clip: &AudioClip) -> String {
        if clip.track_id != "a3" || (self.gain >= 1. && self.system_gain >= 1.) {
            return String::new();
        }
        let build_masks = |spans: &[Span]| -> Vec<String> {
            let mut masks = vec![];
            for &(s, e) in spans {
                if s >= clip.end_ms() + self.attack_ms || e + self.release_ms <= clip.start_ms {
                    continue;
                }
                let start = (s as f64 - clip.start_ms as f64) / 1000.;
                let end = (e as f64 - clip.start_ms as f64) / 1000.;
                let a = self.attack_ms as f64 / 1000.;
                let r = self.release_ms as f64 / 1000.;
                masks.push(format!(
                    "(0.5+0.5*cos(PI*clip(max(({start:.4}-t)/{a:.4},(t-{end:.4})/{r:.4}),0,1)))"
                ));
            }
            masks
        };
        // 合并普通对白与系统播报，并按 attack_ms + release_ms 粘连间隙，
        // 确保跨 8 段分块边界的相邻斜坡永不重叠，彻底消除 gain^2 双重闪避深坑。
        let coalesce_ramp = |raw: Vec<Span>| -> Vec<Span> {
            let mut out: Vec<Span> = Vec::new();
            let gap = self.attack_ms.saturating_add(self.release_ms);
            for (s, e) in merge_intervals(raw) {
                if let Some(last) = out.last_mut().filter(|v| s <= v.1.saturating_add(gap)) {
                    last.1 = last.1.max(e);
                } else {
                    out.push((s, e));
                }
            }
            out
        };
        let base_spans = if self.system_spans.is_empty() {
            coalesce_ramp(self.spans.clone())
        } else {
            coalesce_ramp(
                self.spans
                    .iter()
                    .chain(self.system_spans.iter())
                    .copied()
                    .collect(),
            )
        };
        let masks = build_masks(&base_spans);
        let sys_extra_gain = if self.system_gain < self.gain && self.gain > 1e-6 {
            (self.system_gain / self.gain).clamp(0.4, 1.0)
        } else {
            1.0
        };
        let sys_masks = if sys_extra_gain < 0.995 {
            build_masks(&coalesce_ramp(self.system_spans.clone()))
        } else {
            Vec::new()
        };
        if masks.is_empty() && sys_masks.is_empty() {
            return String::new();
        }
        let mut chain = String::from(",asetnsamples=n=480:p=0");
        for chunk in masks.chunks(8) {
            chain.push_str(&format!(
                ",volume='1-({:.8})*min(1,{})':eval=frame",
                1. - self.gain,
                chunk.join("+")
            ));
        }
        for chunk in sys_masks.chunks(8) {
            chain.push_str(&format!(
                ",volume='1-({:.8})*min(1,{})':eval=frame",
                1. - sys_extra_gain,
                chunk.join("+")
            ));
        }
        chain
    }

    pub fn keyframes(&self, clip: &AudioClip, volume: f64, dur: u64) -> Vec<Value> {
        if dur == 0 || volume == 0. {
            return vec![];
        }
        let mut times = BTreeSet::from([0, dur]);
        if clip.track_id == "a3" && (self.gain < 1. || self.system_gain < 1.) {
            for &(s, e) in self.spans.iter().chain(self.system_spans.iter()) {
                if s >= clip.start_ms + dur + self.attack_ms || e + self.release_ms <= clip.start_ms
                {
                    continue;
                }
                for i in 0..=8 {
                    for t in [
                        s.saturating_sub(self.attack_ms * i / 8),
                        e + self.release_ms * i / 8,
                    ] {
                        if t >= clip.start_ms && t <= clip.start_ms + dur {
                            times.insert(t - clip.start_ms);
                        }
                    }
                }
            }
        }
        let raw_fi = clip.fade_in_ms.min(dur);
        let raw_fo = clip.fade_out_ms.min(dur);
        let (fade_in, fade_out) = if raw_fi.saturating_add(raw_fo) > dur && raw_fi + raw_fo > 0 {
            let scale = dur as f64 / (raw_fi + raw_fo) as f64;
            ((raw_fi as f64 * scale).round() as u64, (raw_fo as f64 * scale).round() as u64)
        } else {
            (raw_fi, raw_fo)
        };
        if fade_in > 0 {
            for step in 1..=6u64 {
                times.insert((fade_in * step / 6).min(dur));
            }
        }
        if fade_out > 0 {
            let fo_start = dur.saturating_sub(fade_out);
            for step in 0..=6u64 {
                times.insert((fo_start + fade_out * step / 6).min(dur));
            }
        }
        for pt in &clip.gain_points {
            if pt.time_ms < dur {
                times.insert(pt.time_ms);
            }
        }
        if times.len() == 2
            && clip.gain_points.is_empty()
            && fade_in + fade_out == 0
            && (clip.track_id != "a3"
                || (self.level(clip.start_ms) == 1. && self.level(clip.start_ms + dur) == 1.))
        {
            return vec![];
        }
        let mut points = vec![];
        for t in times {
            let gain = manual_gain(clip, t);
            let fi_gain = if fade_in > 0 {
                let u = (t as f64 / fade_in as f64).clamp(0.0, 1.0);
                (std::f64::consts::FRAC_PI_2 * u).sin().powf(1.45)
            } else {
                1.
            };
            let fo_gain = if fade_out > 0 {
                let u = ((dur.saturating_sub(t)) as f64 / fade_out as f64).clamp(0.0, 1.0);
                (std::f64::consts::FRAC_PI_2 * u).sin().powf(1.45)
            } else {
                1.
            };
            let duck = if clip.track_id == "a3" {
                self.level(clip.start_ms + t)
            } else {
                1.
            };
            points.push(
                json!({"id":stable_uuid(&clip.clip_id,&format!("volume:{t}")),"time_offset":t*1000,
                "values":[volume*gain*fi_gain*fo_gain*duck],"curveType":"Line"}),
            );
        }
        vec![
            json!({"id":stable_uuid(&clip.clip_id,"volume"),"material_id":"","property_type":"KFTypeVolume","keyframe_list":points}),
        ]
    }
}

/// 返回 A3 配乐的人声咬字频段让位 EQ 滤镜前缀（不影响 `Ducking::filter` 原有契约）。
pub fn bgm_eq_prefix(
    clip: &AudioClip,
    mix: &AudioMixSettings,
    has_speech_overlap: bool,
) -> &'static str {
    if clip.track_id != "a3" || mix.bgm_vocal_pocket_eq == Some(false) {
        return "";
    }
    let is_vocal_song = clip
        .stem_origin
        .as_deref()
        .is_some_and(|s| s.starts_with("vocal_song_"));
    if is_vocal_song && has_speech_overlap {
        ",highpass=f=40,equalizer=f=1950:t=q:w=0.75:g=-3.60"
    } else {
        ",highpass=f=40,equalizer=f=2050:t=q:w=0.82:g=-2.15"
    }
}

pub fn manual_gain(clip: &AudioClip, t: u64) -> f64 {
    let pts = &clip.gain_points;
    if pts.is_empty() {
        return 1.;
    }
    let i = pts.partition_point(|p| p.time_ms < t);
    if i == 0 {
        return pts[0].level;
    }
    if i == pts.len() {
        return pts[i - 1].level;
    }
    let (a, b) = (&pts[i - 1], &pts[i]);
    let ratio = (t - a.time_ms) as f64 / (b.time_ms - a.time_ms).max(1) as f64;
    a.level + (b.level - a.level) * ratio
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn speech_duck_is_continuous_and_does_not_pump_inside_pauses() {
        let settings = AudioMixSettings::default();
        let curve = Ducking::new(&settings, vec![(1000, 2000), (2100, 2600), (5000, 6000)], 0);
        assert_eq!(curve.spans, vec![(1000, 2600), (5000, 6000)]);
        assert_eq!(curve.level(840), 1.);
        assert!((20. * curve.level(1000).log10() + 10.).abs() < 1e-6);
        assert!(curve.level(920) > curve.level(1000));
        assert_eq!(curve.level(2050), curve.gain);
        assert!((curve.level(2960) - (1. + curve.gain) / 2.).abs() < 1e-7);
        for t in 2600..3320 {
            assert!(curve.level(t) <= curve.level(t + 1));
        }
        assert_eq!(curve.level(3320), 1.);
        let off = AudioMixSettings {
            music_duck: false,
            ..settings
        };
        assert_eq!(Ducking::new(&off, curve.spans, 0).level(2000), 1.);
    }
    #[test]
    fn silence_is_not_speech_and_long_dialogue_lists_keep_the_last_cue() {
        assert!(voice_regions(&vec![0; 32000]).unwrap().is_empty());
        let curve = Ducking::new(
            &AudioMixSettings::default(),
            (0..96).map(|i| (i * 3000, i * 3000 + 1000)).collect(),
            0,
        );
        assert_eq!(curve.spans.len(), 96);
        assert_eq!(curve.level(95 * 3000 + 900), curve.gain);
    }
    #[test]
    fn continuous_ambient_noise_does_not_saturate_ducking() {
        // 10 秒持续约 -28 dBFS 伪风噪 + 两处 1 秒更强前景波峰，验证不会全段锁死闪避。
        let mut pcm = Vec::with_capacity(160_000);
        let mut state: u32 = 0x1234_5678;
        for i in 0..160_000 {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let white = ((state >> 16) as i32 - 32768) as f64 / 32768.0;
            let t = i as f64 / 16000.0;
            let in_burst = (2.0..3.0).contains(&t) || (6.0..7.0).contains(&t);
            let tone = if in_burst { 0.25 * (2.0 * std::f64::consts::PI * 300.0 * t).sin() } else { 0.0 };
            let s = (white * 0.068 + tone) * 32767.0;
            pcm.push(s.clamp(-32767.0, 32767.0) as i16);
        }
        let spans = voice_regions(&pcm).unwrap();
        let covered: u64 = spans.iter().map(|(a, b)| b - a).sum();
        assert!(covered <= 6_500, "ambient noise saturated ducking: {covered}ms / 10000ms");
    }

    #[test]
    fn separated_a2_vocal_only_ducks_on_subtitle_spans() {
        use crate::editor_core::model::{init_project_from_media, MediaAsset, SubtitleCue};
        let mut proj = init_project_from_media(
            Some("sep_duck_test".into()),
            MediaAsset {
                media_id: "m1".into(),
                path: "/tmp/nonexistent.mp4".into(),
                duration_ms: 10_000,
                width: 1280,
                height: 720,
                fps: 25.0,
                has_audio: true,
                size_bytes: 1024,
                sha256_prefix: "deadbeef".into(),
                source_clock: None,
                preview: None,
            },
        );
        proj.audio_mix.mute_original_audio = true;
        proj.audio_mix.music_duck = true;
        proj.audio_mix.music_duck_db = 6.5;
        proj.audio_mix.music_release_ms = 500;
        proj.subtitles = vec![
            SubtitleCue {
                words: Vec::new(), avoid_margin_bp: None,
                cue_id: "s1".into(),
                start_ms: 1_000,
                end_ms: 2_000,
                text: "第一句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
            SubtitleCue {
                words: Vec::new(), avoid_margin_bp: None,
                cue_id: "s2".into(),
                start_ms: 7_000,
                end_ms: 8_000,
                text: "第二句".into(),
                role: "dialogue".into(),
                speaker: None,
                typo_hint: None,
            },
        ];
        proj.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "sep_v".into(),
            track_id: "a2".into(),
            label: "分离人声 (本地 MRX)".into(),
            path: "/tmp/nonexistent_voc.wav".into(),
            start_ms: 0,
            duration_ms: 10_000,
            source_in_ms: 0,
            source_duration_ms: 10_000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: Some("local_mrx_onnx".into()),
            stem_origin: Some("separated".into()),
            waveform_peaks: Vec::new(),
        });
        let tools = FfmpegTools {
            ffmpeg_bin: "ffmpeg".into(),
            ffprobe_bin: "ffprobe".into(),
            encoder: "libx264".into(),
        };
        let curve = Ducking::analyze(&proj, &tools).unwrap();
        assert_eq!(curve.spans, vec![(1_000, 2_000), (7_000, 8_000)]);
        assert!((curve.level(1_500) - curve.gain).abs() < 1e-6);
        assert!((curve.level(4_500) - 1.0).abs() < 1e-6);
        assert!((curve.level(7_500) - curve.gain).abs() < 1e-6);
        assert!((curve.level(9_500) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn isolated_system_broadcast_gets_full_system_gain_in_level_and_filter() {
        let mut mix = AudioMixSettings::default();
        mix.music_duck = true;
        mix.music_duck_db = 10.0;
        let curve = Ducking::new(&mix, vec![(1_000, 2_000)], 0)
            .with_system_spans(vec![(5_000, 6_500)], 10_000, false);
        assert!(curve.system_gain < curve.gain);
        assert!((curve.level(5_500) - curve.system_gain).abs() < 1e-6);
        let clip = AudioClip {
            word_anchor: None,
            clip_id: "a3".into(),
            track_id: "a3".into(),
            label: "bgm".into(),
            path: "/tmp/bgm.mp3".into(),
            start_ms: 4_000,
            duration_ms: 4_000,
            source_in_ms: 0,
            source_duration_ms: 10_000,
            speed: 1.0,
            volume: 0.8,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: vec![],
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: vec![],
        };
        let f = curve.filter(&clip);
        // 孤立的系统播报段必须同时进入基底 volume 层和系统保护 volume 层，合计达到完整 system_gain
        assert_eq!(f.matches(",volume='").count(), 2, "expected base + system volume filters, got {f}");
    }

    #[test]
    fn bridge_gap_coalesces_short_dialogue_pauses_without_pumping() {
        let mut mix = AudioMixSettings::default();
        mix.music_attack_ms = Some(320);
        mix.music_release_ms = 1_050;
        mix.music_bridge_gap_ms = Some(2_500);
        let curve = Ducking::new(&mix, vec![(1_000, 3_000), (4_800, 7_000), (11_500, 13_000)], 0);
        // 1.8s pause (3_000..4_800) <= 2.5s -> coalesced into one steady ducked region!
        // 4.5s pause (7_000..11_500) > 2.5s -> recovers smoothly for real scene breathing room.
        assert_eq!(curve.spans, vec![(1_000, 7_000), (11_500, 13_000)]);
        assert_eq!(curve.level(3_900), curve.gain);
        assert_eq!(curve.level(9_500), 1.0);
    }

    #[test]
    fn scan_voice_and_energy_50ms_returns_unbridged_vad_and_energy_bins() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("tone.wav");
        // 0..1s silence, 1..2s 440Hz tone, 2..3.5s silence, 3.5..4.5s 440Hz tone
        let status = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "aevalsrc='if(between(t,1,2)+between(t,3.5,4.5),0.4*sin(2*PI*440*t),0)':s=16000:d=5",
                "-ac",
                "1",
                "-ar",
                "16000",
                "-y",
            ])
            .arg(&wav)
            .status()
            .unwrap();
        assert!(status.success());
        let profile = scan_voice_and_energy_50ms(&tools, &wav, 0, 5000).unwrap();
        assert!(profile.energy_50ms.len() >= 95 && profile.energy_50ms.len() <= 105);
        let quiet_db = profile
            .energy_50ms
            .iter()
            .find(|&&(t, _)| t == 200)
            .unwrap()
            .1;
        let loud_db = profile
            .energy_50ms
            .iter()
            .find(|&&(t, _)| t == 1400)
            .unwrap()
            .1;
        assert!(quiet_db < -50.0, "expected silence at 200ms, got {quiet_db}");
        assert!(loud_db > -20.0, "expected tone at 1400ms, got {loud_db}");
        assert!(
            profile.noise_floor_db <= -55.0,
            "expected digital-silence floor <= -55 dBFS, got {}",
            profile.noise_floor_db
        );
        assert!(
            profile.voice_spans.len() >= 2,
            "expected both tone bursts detected without floor lock-on, got {:?}",
            profile.voice_spans
        );
        // Raw voice_spans are never bridged across a 1.5s gap.
        for pair in profile.voice_spans.windows(2) {
            assert!(pair[1].0 > pair[0].1);
        }
    }

    #[test]
    fn voice_regions_detects_clean_and_dense_dialogue_over_digital_silence() {
        let make_signal = |dur_ms: usize, bursts: &[(usize, usize)]| -> Vec<i16> {
            let sr = 16_000usize;
            let mut pcm = vec![0i16; dur_ms * sr / 1000];
            for &(bs, be) in bursts {
                let s = bs * sr / 1000;
                let e = (be * sr / 1000).min(pcm.len());
                for (idx, sample) in pcm[s..e].iter_mut().enumerate() {
                    let t = (s + idx) as f64 / sr as f64;
                    let sig = 0.4 * (2.0 * std::f64::consts::PI * 440.0 * t).sin();
                    *sample = (sig * 32767.0).clamp(-32767.0, 32767.0) as i16;
                }
            }
            pcm
        };

        // (a) Sparse clean bursts over exact digital silence must not lock noise floor onto speech.
        let sparse = make_signal(5_000, &[(800, 1_800), (3_000, 4_100)]);
        let sparse_spans = voice_regions(&sparse).unwrap();
        let sparse_ms: u64 = sparse_spans.iter().map(|(a, b)| b - a).sum();
        assert!(
            sparse_ms >= 1_600,
            "clean sparse dialogue lost to floor lock-on: {sparse_spans:?}"
        );

        // (b) Dense clean dialogue (~72% voiced over digital silence) must not trigger ambient escalation.
        let dense = make_signal(
            6_000,
            &[(100, 1_600), (1_900, 3_400), (3_700, 5_000)],
        );
        let dense_spans = voice_regions(&dense).unwrap();
        let dense_ms: u64 = dense_spans.iter().map(|(a, b)| b - a).sum();
        assert!(
            dense_ms >= 3_600,
            "dense clean dialogue wiped out by ambient escalation: {dense_spans:?} ({dense_ms}ms)"
        );
    }
}
