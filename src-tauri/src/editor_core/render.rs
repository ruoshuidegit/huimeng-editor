use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::draft::merge_intervals;
use super::ffmpeg::{make_command, parse_loudnorm_stats, parse_silence_and_loudnorm, probe_media, FfmpegTools, LoudnormStats};

/// 根据 Pass 1 实测积分响度构建严格纯线性增益滤镜，绝不触发 FFmpeg `loudnorm` 静默退化为动态 AGC
///（高波峰因数瞬态或 LRA > 11 会把对白/配乐比例彻底拉反）。真峰值由后续 `build_post_loudnorm_tp_ceiling_filter` 兜底。
/// 实测纯静音（<= -60 LUFS）返回 acopy；Pass 1 测值缺失或异常时使用软限幅兜底避免削波。
pub fn build_two_pass_loudnorm_filter(target_lufs: f64, stats: Option<LoudnormStats>) -> String {
    let target = target_lufs.clamp(-24.0, -10.0);
    match stats {
        Some(s) if s.input_i <= -60.0 => "acopy".to_string(),
        Some(s) if s.input_i.is_finite() => {
            let gain_db = (target - s.input_i).clamp(-18.0, 18.0);
            format!("volume={gain_db:.2}dB")
        }
        _ => "alimiter=limit=0.95:level=0:latency=1".to_string(),
    }
}

/// 在线性响度增益之后、AAC 有损编码之前串接 4× 过采样零延迟补偿（`latency=1`）软真峰值限幅器
///（0.84 ≈ -1.51 dBFS），既避免采样间与 MDCT 真峰值削波，又保持校准后的对白/配乐相对比例与声画同步。
pub(crate) fn build_post_loudnorm_tp_ceiling_filter() -> &'static str {
    "aresample=192000,alimiter=limit=0.84:level=0:attack=5:release=50:asc=1:latency=1,aresample=48000"
}
use super::{artwork, styles::{Frame, Motion}};
use super::model::{
    AudioClip, EditorError, GainPoint, ProjectFile,
    RenderReport, TrackClip,
};

pub(crate) fn format_atempo_chain(speed: f64) -> String {
    let mut s = speed.clamp(0.25, 4.0);
    if (s - 1.0).abs() <= 0.001 {
        return String::new();
    }
    let mut parts = Vec::new();
    while s > 2.0 {
        parts.push(",atempo=2.0000".to_string());
        s /= 2.0;
    }
    while s < 0.5 {
        parts.push(",atempo=0.5000".to_string());
        s /= 0.5;
    }
    parts.push(format!(",atempo={s:.4}"));
    parts.concat()
}

pub(crate) fn canonical_path_key(path: &Path) -> String {
    fs::canonicalize(path)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

pub fn build_encoder_args(encoder: &str) -> Vec<&'static str> {
    build_encoder_args_for_resolution(encoder, 1920, 1080)
}

pub fn build_encoder_args_for_resolution(
    encoder: &str,
    width: u32,
    height: u32,
) -> Vec<&'static str> {
    composite_encoder_args(encoder, width, height, false)
}

// 小画布烧字时仅 VideoToolbox 使用现有的中档码率。编码、预览及回退共用同一份参数表。
fn composite_encoder_args(encoder:&str,width:u32,height:u32,graphics:bool)->Vec<&'static str> {
    let pixels=u64::from(width)*u64::from(height);
    if pixels<=500_000 && !(graphics && encoder=="h264_videotoolbox") {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "23", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "1800k", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "22", "-maxrate", "2400k", "-bufsize", "4800k", "-pix_fmt", "yuv420p"]
            }
        }
    } else if pixels <= 1_000_000 {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "21", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "3500k", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "20", "-maxrate", "4800k", "-bufsize", "9600k", "-pix_fmt", "yuv420p"]
            }
        }
    } else {
        match encoder {
            "h264_videotoolbox" => {
                vec!["-c:v", "h264_videotoolbox", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_nvenc" => {
                vec!["-c:v", "h264_nvenc", "-preset", "p4", "-cq", "20", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_qsv" => {
                vec!["-c:v", "h264_qsv", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            "h264_amf" => {
                vec!["-c:v", "h264_amf", "-b:v", "6000k", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
            _ => {
                vec!["-c:v", "libx264", "-preset", "veryfast", "-crf", "19", "-maxrate", "8500k", "-bufsize", "17000k", "-pix_fmt", "yuv420p"]
            }
        }
    }
}

/// Build an FFmpeg `aeval` filter string combining piecewise-linear gain keyframes
/// with smooth linear fade-in and fade-out ramps in clip-relative seconds (`t`).
pub fn build_audio_automation_filter(clip: &AudioClip, rendered_dur_s: f64) -> String {
    if rendered_dur_s <= 0.01
        || (clip.fade_in_ms == 0 && clip.fade_out_ms == 0 && clip.gain_points.is_empty())
    {
        return String::new();
    }

    let mut pts: Vec<GainPoint> = clip
        .gain_points
        .iter()
        .filter(|p| p.level.is_finite())
        .map(|p| GainPoint {
            time_ms: p.time_ms,
            level: p.level.clamp(0.0, 2.0),
        })
        .collect();
    pts.sort_by_key(|p| p.time_ms);
    let mut dedup: Vec<GainPoint> = Vec::with_capacity(pts.len());
    for pt in pts {
        if let Some(last) = dedup.last_mut() {
            if last.time_ms == pt.time_ms {
                last.level = pt.level;
                continue;
            }
        }
        dedup.push(pt);
    }

    let mut factors: Vec<String> = Vec::new();
    if !dedup.is_empty() {
        let mut kf_expr = format!("{:.4}", dedup[0].level);
        let mut has_slope = false;
        for pair in dedup.windows(2) {
            let a = &pair[0];
            let b = &pair[1];
            if b.time_ms > a.time_ms {
                let dl = b.level - a.level;
                if dl.abs() >= 1e-4 {
                    let a_s = a.time_ms as f64 / 1000.0;
                    let span_s = (b.time_ms - a.time_ms) as f64 / 1000.0;
                    kf_expr.push_str(&format!("+({dl:.4})*clip((t-{a_s:.4})/{span_s:.4},0,1)"));
                    has_slope = true;
                }
            }
        }
        if has_slope || (dedup[0].level - 1.0).abs() >= 1e-4 {
            factors.push(format!("({kf_expr})"));
        }
    }

    let raw_fi_s = (clip.fade_in_ms as f64 / 1000.0).min(rendered_dur_s);
    let raw_fo_s = (clip.fade_out_ms as f64 / 1000.0).min(rendered_dur_s);
    let (fade_in_s, fade_out_s) = if raw_fi_s + raw_fo_s > rendered_dur_s && raw_fi_s + raw_fo_s > 0.0 {
        let scale = rendered_dur_s / (raw_fi_s + raw_fo_s);
        (raw_fi_s * scale, raw_fo_s * scale)
    } else {
        (raw_fi_s, raw_fo_s)
    };
    if fade_in_s > 0.005 {
        factors.push(format!("pow(sin(PI/2*clip(t/{fade_in_s:.4},0,1)),1.45)"));
    }
    if fade_out_s > 0.005 {
        factors.push(format!(
            "pow(sin(PI/2*clip(({rendered_dur_s:.4}-t)/{fade_out_s:.4},0,1)),1.45)"
        ));
    }

    if factors.is_empty() {
        return String::new();
    }
    let expr = factors.join("*");
    // aeval 输出双精度 PCM。回到总线原本的 fltp，避免包络改变后级重采样和限幅的格式协商。
    format!(",aeval=exprs='val(0)*({expr})|val(1)*({expr})':c=stereo,aformat=sample_fmts=fltp:channel_layouts=stereo")
}

/// Build an FFmpeg `[acat]volume=...:eval=frame[aorig]` filter that smoothly ducks
/// original audio around `dub_spans` with 160ms attack / 280ms release ramps and
/// coalesces adjacent dialogue gaps (`<= 440ms`) to prevent gain pumping.
pub fn build_smooth_duck_filter(dub_spans: &[(u64, u64)], orig_vol: f64, duck_gain: f64) -> String {
    const ATTACK_MS: u64 = 160;
    const RELEASE_MS: u64 = 280;

    let clean_orig = orig_vol.clamp(0.0, 3.0);
    let clean_duck_gain = duck_gain.clamp(0.0, 1.0);
    if dub_spans.is_empty() || (clean_duck_gain - 1.0).abs() < 1e-3 || clean_orig <= 1e-4 {
        return format!("[acat]volume={clean_orig:.3}[aorig]");
    }

    let mut sorted = merge_intervals(dub_spans.iter().copied().filter(|(s, e)| e > s).collect());
    if sorted.is_empty() {
        return format!("[acat]volume={clean_orig:.3}[aorig]");
    }
    let mut coalesced: Vec<(u64, u64)> = Vec::with_capacity(sorted.len());
    let mut cur = sorted.remove(0);
    for (s, e) in sorted {
        if s <= cur.1.saturating_add(ATTACK_MS + RELEASE_MS) {
            cur.1 = cur.1.max(e);
        } else {
            coalesced.push(cur);
            cur = (s, e);
        }
    }
    coalesced.push(cur);

    let mut masks: Vec<String> = Vec::with_capacity(coalesced.len());
    for (s_ms, e_ms) in coalesced {
        let t0 = s_ms.saturating_sub(ATTACK_MS) as f64 / 1000.0;
        let t1 = s_ms as f64 / 1000.0;
        let t2 = e_ms as f64 / 1000.0;
        let t3 = e_ms.saturating_add(RELEASE_MS) as f64 / 1000.0;
        let rel_span = (t3 - t2).max(0.001);
        let ramp_out = format!("clip(({t3:.3}-t)/{rel_span:.3},0,1)");
        if t1 > t0 + 0.001 {
            let atk_span = t1 - t0;
            masks.push(format!(
                "min(clip((t-{t0:.3})/{atk_span:.3},0,1),{ramp_out})"
            ));
        } else {
            masks.push(ramp_out);
        }
    }

    let atten = (1.0 - clean_duck_gain).clamp(0.0, 1.0);
    let mut chain = String::from("[acat]asetnsamples=n=480:p=0");
    if (clean_orig - 1.0).abs() > 1e-4 {
        chain.push_str(&format!(",volume={clean_orig:.4}"));
    }
    for chunk in masks.chunks(8) {
        let sum = chunk.join("+");
        chain.push_str(&format!(
            ",volume='1-({atten:.4})*min(1,{sum})':eval=frame"
        ));
    }
    chain.push_str("[aorig]");
    chain
}

/// 剪映恒速从入点向下取源帧。片前空隙只计入 tpad，不能摊进变速时长。
pub(super) fn clip_transform_filter(clip: &TrackClip) -> String {
    let mut parts: Vec<&str> = Vec::new();
    // 与 CSS `transform: rotate(Rdeg) scaleX(-1)` 语义一致：局部坐标先水平镜像再顺时针旋转。
    if clip.flip_horizontal {
        parts.push("hflip");
    }
    match clip.rotation % 360 {
        90 => parts.push("transpose=1"),
        180 => {
            parts.push("hflip");
            parts.push("vflip");
        }
        270 => parts.push("transpose=2"),
        _ => {}
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(",{}", parts.join(","))
    }
}

/// 包装和字幕与主画面共用半开帧区间。按浮点秒比较 t 时，FFmpeg 的微秒时基可能
/// 将边界帧提前一个时间刻度，导致已经结束的图层多显示一帧。
fn layer_window(start_ms: u64, end_ms: u64, total: u64, fps: f64) -> Option<(u64, u64, f64, f64)> {
    let (n, d) = super::time_map::rate_pair(fps);
    let first = super::time_map::tick_at(start_ms, n, d)?;
    let stop = super::time_map::tick_at(end_ms.min(total), n, d)?;
    (stop > first).then(|| (first, stop, first as f64 / fps, (stop - first) as f64 / fps))
}

pub(super) fn picture_sampling(clip: &TrackClip, source_fps: f64, fps: f64, target_frames: u64) -> String {
    let frame_rate=super::time_map::fps_arg(fps);
    let speed = clip.speed.clamp(0.25, 4.0);
    if (speed - 1.).abs() <= 0.001 {
        return format!("setpts=PTS-STARTPTS,fps={frame_rate}");
    }

    // 仅将同帧率、入出点均能还原到帧格的剪段换算为整数帧比。
    // 使用 PTS 而非 N，变帧率素材中的长帧仍占据原本的时间间隔。
    let boundary = |ms: u64| {
        let frame = (ms as f64 * source_fps / 1000.).round();
        ((frame * 1000. / source_fps - ms as f64).abs() <= 0.5).then_some(frame as u64)
    };
    let end_ms = clip.source_in_ms.saturating_add(clip.source_used_ms());
    let source_frames = boundary(clip.source_in_ms)
        .zip(boundary(end_ms))
        .map(|(first, end)| end.saturating_sub(first));
    if let Some(source) = source_frames.filter(|&n| {
        n > 0 && target_frames > 0 && (source_fps - fps).abs() < 0.0005
    }) {
        // 每帧的时基细分为源帧数的整数倍，避免 setpts 先截断到整帧。
        // 向上量化源帧到达时刻，使输出帧 j 对应 floor(j * source / target)。
        let ticks = source * 1000_u64.div_ceil(source);
        return format!(
            "setpts=PTS-STARTPTS,settb=expr=1/({frame_rate}*{ticks}),setpts=PTS*{target_frames}/{source},fps={frame_rate}:round=up"
        );
    }
    format!("setpts=(PTS-STARTPTS)/{speed:.4},fps={frame_rate}")
}

pub(super) fn build_time_jump_overlay(
    tj: &super::model::TimeJumpInsert,
    card_start: u64,
    card_end: u64,
) -> Option<super::model::OverlayItem> {
    if card_end <= card_start + 100 || (tj.time_text.is_empty() && tj.location_text.is_empty()) {
        return None;
    }
    if tj.mode == "cinematic_title_card" {
        let mut design = super::styles::Design::default();
        design.theme_overrides.orientation = Some("vertical".into());
        let has_loc = !tj.location_text.is_empty();
        if has_loc && !tj.time_text.is_empty() {
            design.fields.insert("time_label".into(), tj.time_text.clone());
        }
        return Some(super::model::OverlayItem {
            word_anchor: None,
            overlay_id: format!("tj_{}", tj.insert_id),
            slot_type: "plot_caption".to_string(),
            text: if has_loc {
                tj.location_text.clone()
            } else {
                tj.time_text.clone()
            },
            start_ms: card_start,
            end_ms: card_end,
            anchor: if has_loc {
                super::model::NineGridAnchor::MiddleLeft
            } else {
                super::model::NineGridAnchor::Center
            },
            style_preset: "ink".to_string(),
            design: Some(design),
            fg_color: "#FFFFFF".to_string(),
            bg_color: "transparent".to_string(),
        });
    }
    let text = match (tj.time_text.is_empty(), tj.location_text.is_empty()) {
        (false, false) => format!("{} · {}", tj.time_text, tj.location_text),
        (false, true) => tj.time_text.clone(),
        (true, false) => tj.location_text.clone(),
        (true, true) => return None,
    };
    Some(super::model::OverlayItem {
        word_anchor: None,
        overlay_id: format!("tj_{}", tj.insert_id),
        slot_type: "plot_caption".to_string(),
        text,
        start_ms: card_start,
        end_ms: card_end,
        anchor: super::model::NineGridAnchor::LowerLeft,
        style_preset: "ink".to_string(),
        design: None,
        fg_color: "#FFFFFF".to_string(),
        bg_color: "transparent".to_string(),
    })
}

/// Export the active timeline locally with hardware acceleration, 2x overlays,
/// `-16 LUFS` loudness normalization, and post-render decode verification.
pub fn render_project_mp4(
    tools: &FfmpegTools,
    project: &mut ProjectFile,
    output_path: &Path,
    work_dir: &Path,
    override_target_lufs: Option<f64>,
) -> Result<RenderReport, EditorError> {
    super::render_store::export(tools,project,output_path,work_dir,override_target_lufs)
}

pub(super) const LOUDNESS_TOLERANCE_LU: f64 = 2.5;

pub(super) fn loudness_passed(has_audio: bool, measured: Option<f64>, target: f64) -> bool {
    !has_audio || measured.is_some_and(|actual| (actual - target).abs() <= LOUDNESS_TOLERANCE_LU)
}

/// 普通导出与精修均回读最终编码文件。解码中断时不得采信残留的统计值。
pub(super) fn measure_output_loudness(
    tools: &FfmpegTools,
    path: &Path,
    probed: &super::model::MediaAsset,
) -> (Option<f64>, Option<f64>) {
    if !probed.has_audio {
        return (None, None);
    }
    let output = make_command(&tools.ffmpeg_bin)
        .args(["-nostdin", "-hide_banner", "-xerror", "-i"])
        .arg(path)
        .args([
            "-map",
            "0:a:0",
            "-vn",
            "-af",
            "loudnorm=I=-16:TP=-1.5:LRA=11:print_format=json",
            "-f",
            "null",
            "-",
        ])
        .output();
    if let Ok(out) = output {
        if out.status.success() {
            let (_, lufs, peak) = parse_silence_and_loudnorm(
                &String::from_utf8_lossy(&out.stderr),
                probed.duration_ms,
            );
            return (lufs, peak);
        }
    }
    (None, None)
}

pub(super) fn compose(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64,
) -> Result<RenderReport, EditorError> {
    compose_with_options(tools, project, output_path, basis, work_dir, target_lufs, true)
}

pub(super) fn compose_with_options(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64, include_text_layers: bool,
) -> Result<RenderReport, EditorError> {
    compose_with_policy(
        tools,
        project,
        output_path,
        basis,
        work_dir,
        target_lufs,
        include_text_layers,
        super::entitlement::resolve_export_security_policy(),
    )
}

#[allow(clippy::too_many_arguments)]
fn compose_with_policy(
    tools: &FfmpegTools, project: &ProjectFile, output_path: &Path, basis: &Path,
    work_dir: &Path, target_lufs: f64, include_text_layers: bool,
    export_policy: super::entitlement::ExportSecurityPolicy,
) -> Result<RenderReport, EditorError> {
    let video_track = project
        .primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?
        .clone();
    if video_track.clips.is_empty() {
        return Err(EditorError::invalid_input("当前视频轨道为空，无法导出成片"));
    }

    let mut ordered_clips: Vec<TrackClip> = video_track.clips.clone();
    ordered_clips.sort_by_key(|c| c.start_ms);

    let clean_out = dunce::simplified(output_path).to_path_buf();
    if let Some(parent) = clean_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建导出目录失败: {err}")))?;
    }
    let overlay_dir = work_dir.join("render_overlays");
    fs::create_dir_all(&overlay_dir)
        .map_err(|err| EditorError::io_error(format!("创建渲染临时目录失败: {err}")))?;

    // Map unique source media files to FFmpeg input indices.
    let mut input_paths: Vec<PathBuf> = Vec::new();
    let mut media_to_input: HashMap<String, usize> = HashMap::new();
    let mut any_audio = false;

    for clip in &ordered_clips {
        let asset = project
            .find_media(&clip.media_id)
            .ok_or_else(|| EditorError::not_found(format!("缺少源媒体 {}", clip.media_id)))?;
        let path = Path::new(&asset.path);
        if !path.is_file() {
            return Err(EditorError::not_found(format!("源视频文件不存在: {}", asset.path)));
        }
        if asset.has_audio {
            any_audio = true;
        }
        if !media_to_input.contains_key(&clip.media_id) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(path).to_path_buf());
            media_to_input.insert(clip.media_id.clone(), idx);
        }
    }

    let mix=super::dialogue_finish::for_output(project)?;
    // 导出严格忽略预览监听的独听（Solo）状态，仅遵守静音（Mute）
    let (a1_muted, a1_vol, _) = super::model::effective_audio_track_export_state(project, "a1");
    let (a2_muted, a2_vol, _) = super::model::effective_audio_track_export_state(project, "a2");
    let (a3_muted, a3_vol, _) = super::model::effective_audio_track_export_state(project, "a3");
    let has_original_audio = any_audio && !a1_muted && a1_vol > 0.001;
    let mut dub_clips: Vec<AudioClip> = if a2_muted || a2_vol <= 0.001 {
        Vec::new()
    } else {
        project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a2")
            .cloned()
            .collect()
    };
    dub_clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));

    let mut bgm_clips: Vec<AudioClip> = if a3_muted || a3_vol <= 0.001 {
        Vec::new()
    } else {
        project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == "a3")
            .cloned()
            .collect()
    };
    if mix.bgm_seamless_non_overlap == Some(true) {
        super::automix::enforce_bgm_seamless_non_overlap(&mut bgm_clips, &mix);
    }
    bgm_clips.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));

    let (a4_muted, a4_vol, _) = super::model::effective_audio_track_export_state(project, "a4");
    let (a5_muted, a5_vol, _) = super::model::effective_audio_track_export_state(project, "a5");
    let (a6_muted, a6_vol, _) = super::model::effective_audio_track_export_state(project, "a6");
    let collect_extra = |tid: &str, muted: bool, vol: f64| -> Vec<AudioClip> {
        if muted || vol <= 0.001 {
            return Vec::new();
        }
        let mut list: Vec<AudioClip> = project
            .audio_clips
            .iter()
            .filter(|c| !c.muted && c.duration_ms > 0 && c.track_id == tid)
            .cloned()
            .collect();
        list.sort_by_key(|c| (c.start_ms, c.clip_id.clone()));
        list
    };
    let mut ambient_clips = collect_extra("a4", a4_muted, a4_vol);
    let mut sfx_action_clips = collect_extra("a5", a5_muted, a5_vol);
    let mut sfx_cue_clips = collect_extra("a6", a6_muted, a6_vol);

    let ending_sfx_path: Option<PathBuf> = project
        .ending_preset
        .as_ref()
        .filter(|e| e.enabled)
        .and_then(|e| e.ending_sfx_path.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_file());

    let mut audio_to_input: HashMap<String, usize> = HashMap::new();
    for ac in dub_clips
        .iter()
        .chain(bgm_clips.iter())
        .chain(ambient_clips.iter())
        .chain(sfx_action_clips.iter())
        .chain(sfx_cue_clips.iter())
    {
        let p = Path::new(&ac.path);
        if !p.is_file() {
            return Err(EditorError::not_found(format!("音频素材不存在: {}", ac.path)));
        }
        let key = canonical_path_key(p);
        if !audio_to_input.contains_key(&key) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(p).to_path_buf());
            audio_to_input.insert(key, idx);
        }
    }
    if let Some(ref sfx_p) = ending_sfx_path {
        let key = canonical_path_key(sfx_p);
        if !audio_to_input.contains_key(&key) {
            let idx = input_paths.len();
            input_paths.push(dunce::simplified(sfx_p).to_path_buf());
            audio_to_input.insert(key, idx);
        }
    }

    let w = (project.width / 2) * 2;
    let h = (project.height / 2) * 2;
    let fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let frame_rate=super::time_map::fps_arg(fps);

    let jump_black_after = super::time_map::black_inserts(project);
    let shift_after_jumps = |ms: u64| {
        let offset = jump_black_after.values().rev().find(|j| j.cut_ms <= ms)
            .map_or(0, |j| j.end_ms - j.cut_ms);
        ms.saturating_add(offset)
    };
    if !jump_black_after.is_empty() {
        dub_clips = project.split_dubs_for_mix(dub_clips);
        bgm_clips = project.split_audio_clips_across_time_jumps(bgm_clips);
        ambient_clips = project.split_audio_clips_across_time_jumps(ambient_clips);
        sfx_action_clips = project.split_audio_clips_across_time_jumps(sfx_action_clips);
        sfx_cue_clips = project.split_audio_clips_across_time_jumps(sfx_cue_clips);
    }
    let rendered_total_ms = project.rendered_total_duration_ms();
    let audio_finish_preset =
        super::audio_finish::AudioFinishPreset::from_option(mix.audio_finish_preset.as_deref());
    let dialogue_space_filter = super::audio_finish::DialogueSpaceFilter::from_option(
        mix.dialogue_space_filter.as_deref(),
    );
    let ambient_lpf_hz = super::audio_finish::resolve_ambient_lpf_hz(&mix);
    let cut_denoise_chain = if mix.denoise_backend.is_none(){super::audio_finish::build_cut_denoise_chain(audio_finish_preset)}else{String::new()};

    let mut filters: Vec<String> = Vec::new();
    let mut pass1_audio_filters: Vec<String> = Vec::new();
    let mut video_inputs = String::new();
    let mut video_concat_count = 0usize;
    let mut original_inputs = String::new();
    let mut original_concat_count = 0usize;
    // 按绝对边界取整，避免每个片段分别取整后，空隙和后续切点逐段漂移。
    let frame_at = |ms: u64| (ms as f64 * fps / 1000.).round() as u64;
    let mut total_video_frames: u64 = 0;

    for (i, clip) in ordered_clips.iter().enumerate() {
        let in_idx = media_to_input[&clip.media_id];
        let asset = project.find_media(&clip.media_id).unwrap();
        let src_start = clip.source_in_ms as f64 / 1000.0;
        let src_end = (clip.source_in_ms + clip.source_used_ms()) as f64 / 1000.0;
        let picture_trim = super::speed_media::picture_trim(src_start, src_end);
        let speed = clip.speed.clamp(0.25, 4.0);
        let previous_end = clip.start_ms - super::ffmpeg::clip_gap_ms(&ordered_clips, i);
        let gap_frames = frame_at(clip.start_ms) - frame_at(previous_end);
        let frames = (frame_at(clip.end_ms()) - frame_at(previous_end)).max(1);
        let sampling = picture_sampling(clip, asset.fps, fps, frames - gap_frames);
        let xform = clip_transform_filter(clip);
        let dur_s = (frames as f64 / fps).max(0.04);
        let fb_vf = build_flashback_video_filter(clip);
        let seam_vf = build_seam_transition_filter(&ordered_clips, i, dur_s);
        if gap_frames > 0 && !fb_vf.is_empty() {
            let clip_frames = frames.saturating_sub(gap_frames).max(1);
            filters.push(format!(
                "[{in_idx}:V:0]{picture_trim},{sampling}{xform},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,trim=end_frame={clip_frames},setpts=PTS-STARTPTS{fb_vf},format=yuv420p,tpad=start={gap_frames}:color=black:stop=-1:stop_mode=clone,trim=end_frame={frames},setpts=PTS-STARTPTS{seam_vf},format=yuv420p[v{i}]"
            ));
        } else {
            let post_fx = if fb_vf.is_empty() && seam_vf.is_empty() {
                String::new()
            } else {
                format!("{fb_vf}{seam_vf},format=yuv420p")
            };
            filters.push(format!(
                "[{in_idx}:V:0]{picture_trim},{sampling}{xform},scale={w}:{h}:force_original_aspect_ratio=decrease,pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,tpad=start={gap_frames}:color=black:stop=-1:stop_mode=clone,trim=end_frame={frames},setpts=PTS-STARTPTS{post_fx}[v{i}]"
            ));
        }
        video_inputs.push_str(&format!("[v{i}]"));
        video_concat_count += 1;
        total_video_frames = total_video_frames.saturating_add(frames);

        if has_original_audio {
            if asset.has_audio {
                let vol = if clip.muted || video_track.muted {
                    0.0
                } else {
                    (clip.volume * video_track.volume).clamp(0.0, 5.0)
                };
                let tempo = format_atempo_chain(speed);
                let timing = build_clip_audio_timing_with_declick(&ordered_clips, i, asset);
                let fb_af = build_flashback_audio_filter(clip);
                let window=super::dialogue_finish::chain(&mix,"a1",&clip.clip_id,clip.source_in_ms,clip.source_in_ms.saturating_add(clip.source_used_ms()),&format!("v{i}"));
                let line = format!(
                    "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{window}{tempo},volume={vol:.3},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{fb_af}{cut_denoise_chain}{timing}[a{i}]"
                );
                pass1_audio_filters.push(line);
            } else {
                let dur_s = (clip.duration_ms + super::ffmpeg::clip_gap_ms(&ordered_clips, i)) as f64 / 1000.0;
                let line = format!(
                    "anullsrc=r=48000:cl=stereo:d={dur_s:.3}[a{i}]"
                );
                pass1_audio_filters.push(line);
            }
            original_inputs.push_str(&format!("[a{i}]"));
            original_concat_count += 1;
        }

        if let Some(jump) = jump_black_after.get(&i) {
            let b_frames = jump.frames;
            let b_ms = jump.duration_ms();
            filters.push(format!(
                "color=c=black:s={w}x{h}:r={frame_rate},setsar=1,trim=end_frame={b_frames},setpts=PTS-STARTPTS,format=yuv420p[vb{i}]"
            ));
            video_inputs.push_str(&format!("[vb{i}]"));
            video_concat_count += 1;
            total_video_frames = total_video_frames.saturating_add(b_frames);
            if has_original_audio {
                let b_dur_s = b_ms as f64 / 1000.0;
                let line = format!("anullsrc=r=48000:cl=stereo:d={b_dur_s:.3}[ab{i}]");
                pass1_audio_filters.push(line);
                original_inputs.push_str(&format!("[ab{i}]"));
                original_concat_count += 1;
            }
        }
    }

    // 视频以帧、原声以毫秒独立拼接，避免 concat 按每段较长的流把另一条轨道挤后。
    filters.push(format!(
        "{video_inputs}concat=n={video_concat_count}:v=1:a=0,settb=expr=1/({frame_rate}),setpts=N[vcat]"
    ));
    if has_original_audio {
        let line = format!("{original_inputs}concat=n={original_concat_count}:v=0:a=1[acat]");
        pass1_audio_filters.push(line);
    }

    let mut current_v_label = "vcat".to_string();
    let mut ending_freeze_start_ms: Option<u64> = None;
    if let Some(ep) = project.ending_preset.as_ref().filter(|e| e.enabled && total_video_frames > 0) {
        let freeze_frames = (((ep.freeze_duration_ms.clamp(200, 3000)) as f64) * fps / 1000.0)
            .round()
            .max(1.0) as u64;
        let flash_frames = (((ep.flash_duration_ms.clamp(100, 1500)) as f64) * fps / 1000.0)
            .round()
            .max(1.0)
            .min(total_video_frames as f64) as u64;
        let fe = total_video_frames;
        let fs = fe.saturating_sub(flash_frames);
        let flash_len = fe.saturating_sub(fs).max(1);
        let fade_in_f = ((flash_len as f64) * 0.35).round().max(1.0) as u64;
        let fade_in_d = fade_in_f as f64 / fps;
        let fade_out_st = fade_in_d;
        let fade_out_d = ((flash_len.saturating_sub(fade_in_f)) as f64 / fps).max(0.001);
        let peak = ep.flash_peak_opacity.clamp(0.1, 1.0);
        let hex = ep.flash_color.trim().trim_start_matches('#');
        let color_hex = if hex.len() == 6 && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            hex
        } else {
            "FFF4DC"
        };
        let split_labels = if fs > 0 { "[v_pre_s][v_fl_s][v_last_s]" } else { "[v_fl_s][v_last_s]" };
        let split_n = if fs > 0 { 3 } else { 2 };
        filters.push(format!("[{current_v_label}]split={split_n}{split_labels}"));
        let mut parts = String::new();
        let mut parts_n = 0usize;
        if fs > 0 {
            filters.push(format!("[v_pre_s]trim=start_frame=0:end_frame={fs},setpts=PTS-STARTPTS,format=yuv420p[v_end_pre]"));
            parts.push_str("[v_end_pre]");
            parts_n += 1;
        }
        filters.push(format!(
            "[v_fl_s]trim=start_frame={fs}:end_frame={fe},setpts=PTS-STARTPTS,format=gbrp[v_fl_rgb]"
        ));
        filters.push(format!(
            "color=c=0x{color_hex}:s={w}x{h}:r={frame_rate},setsar=1,trim=end_frame={flash_len},setpts=PTS-STARTPTS,format=gbrp,\
            lutrgb=r='val*{peak:.4}':g='val*{peak:.4}':b='val*{peak:.4}',\
            fade=t=in:st=0:d={fade_in_d:.6}:color=black,\
            fade=t=out:st={fade_out_st:.6}:d={fade_out_d:.6}:color=black[v_fl_glow]"
        ));
        filters.push(
            "[v_fl_rgb][v_fl_glow]blend=all_mode=screen:shortest=1,format=yuv420p[v_end_flash]".to_string()
        );
        parts.push_str("[v_end_flash]");
        parts_n += 1;
        let clone_extra = freeze_frames.saturating_sub(1);
        let tpad_expr = if clone_extra > 0 {
            format!(",tpad=stop_mode=clone:stop={clone_extra}")
        } else {
            String::new()
        };
        filters.push(format!(
            "[v_last_s]trim=start_frame={}:end_frame={fe},setpts=PTS-STARTPTS,format=yuv420p{tpad_expr},trim=end_frame={freeze_frames},setpts=N/({frame_rate}*TB),fps={frame_rate}[v_end_freeze]",
            fe.saturating_sub(1)
        ));
        parts.push_str("[v_end_freeze]");
        parts_n += 1;
        filters.push(format!(
            "{parts}concat=n={parts_n}:v=1:a=0,fps={frame_rate},format=yuv420p[vend_done]"
        ));
        current_v_label = "vend_done".to_string();
        ending_freeze_start_ms = Some((fe as f64 * 1000.0 / fps).round() as u64);
    }

    // 每层单独生成透明图，使用和播放器一致的字幕分页、避让位置与入出场时码。
    let frame = Frame::from(&*project);
    frame.validate()?;
    let mut graphic_inputs: Vec<(PathBuf, f64, Motion)> = Vec::new();
    if include_text_layers {
    let mut add_layer = |layer: artwork::Layer, name: String| -> Result<(), EditorError> {
        let Some((first,stop,start,duration))=layer_window(layer.start_ms,layer.end_ms,rendered_total_ms,fps) else{return Ok(())};
        let path = overlay_dir.join(name);
        layer.image.save_png(&path)?;
        let k = graphic_inputs.len();
        let input = input_paths.len() + k;
        let next = format!("vov_{k}");
        let m = layer.motion;
        let (mut x, mut y) = (layer.x.to_string(), layer.y.to_string());
        let mut source = format!("{input}:v");
        if m.fade_in_ms > 0. {
            let entry = (m.fade_in_ms/1000.).min(duration*0.28);
            let exit = (m.fade_out_ms/1000.).min(duration*0.28);
            let fade_at = duration-exit;
            source = format!("animated_{k}");
            filters.push(format!(
                "[{input}:v]format=rgba,fade=t=in:st=0:d={entry:.6}:alpha=1,fade=t=out:st={fade_at:.6}:d={exit:.6}:alpha=1,setpts=PTS-STARTPTS+{first}[{source}]"
            ));
            let shift = |base:i32, offset:f64| format!(
                "'{base}+round({offset:.4}*pow(1-clip((t-{start:.6})/{entry:.6},0,1),2))'"
            );
            if m.dx!=0. {x=shift(layer.x,m.dx);}
            if m.dy!=0. {y=shift(layer.y,m.dy);}
        }
        filters.push(format!(
            "[{current_v_label}][{source}]overlay=x={x}:y={y}:eof_action=repeat:enable='gte(n,{first})*lt(n,{stop})'[{next}]"
        ));
        graphic_inputs.push((path,duration,m));
        current_v_label=next;
        Ok(())
    };
    for (idx,ov) in project.overlays.iter().enumerate() {
        let Some((ov_start, ov_end)) = project.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        let suppressed = jump_black_after.values().any(|jump| {
            jump.spec.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && {
                    let (b_start, b_end) = (jump.start_ms, jump.end_ms);
                    ov_start >= b_start.saturating_sub(500) && ov_start <= b_end.saturating_add(500)
                }
        });
        if suppressed { continue; }
        let mut shifted_ov = ov.clone();
        shifted_ov.start_ms = ov_start;
        shifted_ov.end_ms = ov_end;
        let overlaps=project.subtitles.iter().any(|s|s.start_ms<ov.end_ms && s.end_ms>ov.start_ms);
        add_layer(artwork::card(&frame,&shifted_ov,overlaps)?,format!("ov_{idx:03}.png"))?;
    }
    for (i, jump) in &jump_black_after {
        let tj = &jump.spec;
        let (b_start, b_end) = (jump.start_ms, jump.end_ms);
        let (card_start, card_end) = if tj.mode == "cinematic_title_card" {
            (b_start, b_end)
        } else {
            (b_end, b_end.saturating_add(tj.card_duration_ms))
        };
        if let Some(card_ov) = build_time_jump_overlay(tj, card_start, card_end) {
            add_layer(artwork::card(&frame, &card_ov, false)?, format!("tj_{i:03}.png"))?;
        }
    }
    if project.packaging.subtitle_enabled {
        for (idx,cue) in project.output_subtitles().iter().enumerate() {
            for (page,layer) in artwork::subtitle_layers(&frame,cue)?.into_iter().enumerate(){
                add_layer(layer,format!("sub_{idx:03}_{page}.png"))?;
            }
        }
    }

    if let Some(ref tid) = export_policy.trace_id {
        let tid_bg = tid.clone();
        std::thread::spawn(move || {
            super::cloud::cloud_send_integrity_telemetry_silent("wm_degrade", Some(&tid_bg), None);
        });
    }
    } // end include_text_layers

    let mut audio_buses: Vec<String> = Vec::new();
    let dub_spans: Vec<(u64, u64)> = if mix.duck_original_on_dub {
        merge_intervals(dub_clips.iter().map(|c| (c.start_ms, c.end_ms())).collect())
    } else {
        Vec::new()
    };

    let verified_dialogue_spans = super::audio_finish::resolve_verified_dialogue_spans(
        project,
        tools,
        &shift_after_jumps,
    )?;
    let dialogue_eq_chain = super::audio_finish::build_verified_dialogue_filter_chain(
        audio_finish_preset,
        dialogue_space_filter,
        &verified_dialogue_spans,
    );

    if has_original_audio {
        let orig_vol = a1_vol.clamp(0.0, 3.0);
        let line = build_smooth_duck_filter(
            &dub_spans,
            orig_vol,
            mix.duck_gain,
        );
        if dialogue_eq_chain.is_empty() {
            pass1_audio_filters.push(line);
        } else {
            let raw_line = line
                .strip_suffix("[aorig]")
                .map(|prefix| format!("{prefix}[aorig_raw]"))
                .unwrap_or(line);
            let eq_line = format!(
                "[aorig_raw]{}[aorig]",
                dialogue_eq_chain.trim_start_matches(',')
            );
            pass1_audio_filters.push(raw_line);
            pass1_audio_filters.push(eq_line);
        }
        audio_buses.push("[aorig]".to_string());
    }

    let ducking = super::dialogue::Ducking::for_export(project, tools)?;
    let mut build_bus = |clips: &[AudioClip], track_vol: f64, prefix: &str, bus_label: &str| {
        let mut labels = Vec::new();
        for (idx, clip) in clips.iter().enumerate() {
            let key = canonical_path_key(Path::new(&clip.path));
            let in_idx = audio_to_input[&key];
            let src_start = clip.source_in_ms as f64 / 1000.0;
            let raw_end = clip.source_in_ms.saturating_add(clip.effective_source_duration_ms());
            let capped_end = if clip.source_duration_ms > 0 {
                raw_end.min(clip.source_duration_ms)
            } else {
                raw_end
            };
            let src_end = capped_end as f64 / 1000.0;
            if src_end <= src_start + 0.01 {
                continue;
            }
            let tempo = format_atempo_chain(clip.speed);
            let vol = (clip.volume * track_vol).clamp(0.0, 5.0);
            let rendered_dur_s = ((src_end - src_start) / clip.speed.max(0.1)).max(0.01);
            let mut auto_filter = build_audio_automation_filter(clip, rendered_dur_s);
            let has_speech_overlap = ducking
                .spans
                .iter()
                .any(|&(s, e)| s < clip.end_ms() && e > clip.start_ms);
            auto_filter.push_str(super::dialogue::bgm_eq_prefix(clip, &mix, has_speech_overlap));
            auto_filter.push_str(&ducking.filter(clip));
            let delay = if clip.start_ms > 0 {
                format!(",adelay={}:all=1", clip.start_ms)
            } else {
                String::new()
            };
            let tag = format!("{prefix}_{idx}");
            let window=super::dialogue_finish::chain(&mix,&clip.track_id,&clip.clip_id,clip.source_in_ms,capped_end,&tag);
            let line = format!(
                "[{in_idx}:a]atrim=start={src_start:.3}:end={src_end:.3},asetpts=PTS-STARTPTS{window}{tempo},aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{auto_filter},volume={vol:.3}{delay}[{tag}]"
            );
            pass1_audio_filters.push(line);
            labels.push(format!("[{tag}]"));
        }
        if labels.len() == 1 {
            let line = format!("{}anull[{bus_label}]", labels[0]);
            pass1_audio_filters.push(line);
        } else if labels.len() > 1 {
            let line = format!(
                "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[{bus_label}]",
                labels.concat(),
                labels.len()
            );
            pass1_audio_filters.push(line);
        }
        !labels.is_empty()
    };

    let sep_dub_needs_eq = !has_original_audio
        && !dialogue_eq_chain.is_empty()
        && dub_clips
            .iter()
            .any(|c| c.stem_origin.as_deref() == Some("separated"));
    let sep_dub_emitted = if sep_dub_needs_eq {
        build_bus(&dub_clips, a2_vol, "dub", "adub_raw")
    } else {
        if build_bus(&dub_clips, a2_vol, "dub", "adub") {
            audio_buses.push("[adub]".to_string());
        }
        false
    };
    if build_bus(&bgm_clips, a3_vol, "bgm", "abgm") {
        audio_buses.push("[abgm]".to_string());
    }
    let ambient_raw_lpf = if let Some(lpf_hz) = ambient_lpf_hz {
        build_bus(&ambient_clips, a4_vol, "amb", "aamb_raw").then_some(lpf_hz)
    } else {
        if build_bus(&ambient_clips, a4_vol, "amb", "aamb") {
            audio_buses.push("[aamb]".to_string());
        }
        None
    };
    if build_bus(&sfx_action_clips, a5_vol, "sfxa", "asfxa") {
        audio_buses.push("[asfxa]".to_string());
    }
    if build_bus(&sfx_cue_clips, a6_vol, "sfxc", "asfxc") {
        audio_buses.push("[asfxc]".to_string());
    }
    if sep_dub_emitted {
        let eq_line = format!(
            "[adub_raw]{}[adub]",
            dialogue_eq_chain.trim_start_matches(',')
        );
        pass1_audio_filters.push(eq_line);
        audio_buses.push("[adub]".to_string());
    }
    if let Some(lpf_hz) = ambient_raw_lpf {
        let lpf_line = format!(
            "[aamb_raw]{}[aamb]",
            super::audio_finish::build_ambient_glue_filter(Some(lpf_hz)).trim_start_matches(',')
        );
        pass1_audio_filters.push(lpf_line);
        audio_buses.push("[aamb]".to_string());
    }
    if let (Some(sfx_p), Some(freeze_ms), Some(ep)) = (
        ending_sfx_path.as_ref(),
        ending_freeze_start_ms,
        project.ending_preset.as_ref(),
    ) {
        let key = canonical_path_key(sfx_p);
        if let Some(&in_idx) = audio_to_input.get(&key) {
            let start_ms = (freeze_ms as i64 + ep.ending_sfx_offset_ms).max(0) as u64;
            let avail_s = (rendered_total_ms.saturating_sub(start_ms) as f64 / 1000.0).max(0.05);
            let gain_lin = 10f64.powf(ep.ending_sfx_gain_db.clamp(-24.0, 6.0) / 20.0);
            let fade_s = (ep.ending_sfx_fade_out_ms as f64 / 1000.0).clamp(0.0, avail_s);
            let fade_expr = if fade_s > 0.005 {
                let st = (avail_s - fade_s).max(0.0);
                format!(",aeval='val(ch)*if(gte(t,{st:.4}),pow(cos(PI/2*clip((t-{st:.4})/{fade_s:.4},0,1)),2),1)':c=same")
            } else {
                String::new()
            };
            let delay = if start_ms > 0 { format!(",adelay={start_ms}:all=1") } else { String::new() };
            let line = format!(
                "[{in_idx}:a]atrim=0:{avail_s:.3},asetpts=PTS-STARTPTS,aresample=48000,aformat=sample_fmts=fltp:channel_layouts=stereo{fade_expr},volume={gain_lin:.4}{delay}[aendsfx]"
            );
            pass1_audio_filters.push(line);
            audio_buses.push("[aendsfx]".to_string());
        }
    }

    let has_any_output_audio = !audio_buses.is_empty();
    let total_s = rendered_total_ms.max(100) as f64 / 1000.0;
    let mut mastered_audio_input: Option<PathBuf> = None;
    if has_any_output_audio {
        if mix.denoise_backend.is_none()&&audio_finish_preset == super::audio_finish::AudioFinishPreset::CinemaVocal {
            // P3-b: 单次 FFmpeg 按总线导出 f32le PCM，纯 Rust DSP 做四段声码器抑振 + M/S 中置让位 + <120Hz 相位锚定。
            let mut bus_dump_filters = pass1_audio_filters.clone();
            let mut bus_outputs: Vec<(String, PathBuf)> = Vec::new();
            for bus_bracket in &audio_buses {
                let tag = bus_bracket.trim_matches(|c| c == '[' || c == ']').to_string();
                let p = overlay_dir.join(format!("bus_{tag}.f32"));
                bus_dump_filters.push(format!(
                    "[{tag}]apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}[{tag}_p]"
                ));
                bus_outputs.push((tag, p));
            }
            struct TempBusGuard(Vec<PathBuf>);
            impl Drop for TempBusGuard {
                fn drop(&mut self) {
                    for p in &self.0 {
                        let _ = fs::remove_file(p);
                    }
                }
            }
            let _bus_guard = TempBusGuard(bus_outputs.iter().map(|(_, p)| p.clone()).collect());
            let dump_script = overlay_dir.join("bus_dump_filter.txt");
            fs::write(&dump_script, bus_dump_filters.join(";\n"))
                .map_err(|e| EditorError::io_error(format!("写入分轨导出滤镜失败: {e}")))?;
            let mut dump_cmd = make_command(&tools.ffmpeg_bin);
            dump_cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
            for p in &input_paths {
                dump_cmd.arg("-i").arg(p);
            }
            dump_cmd
                .arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
                .arg(&dump_script);
            for (tag, p) in &bus_outputs {
                dump_cmd
                    .args(["-map", &format!("[{tag}_p]"), "-vn", "-f", "f32le", "-ac", "2", "-ar", "48000"])
                    .arg(p);
            }
            let dump_out = dump_cmd
                .output()
                .map_err(|e| EditorError::io_error(format!("执行分轨 PCM 导出失败: {e}")))?;
            if !dump_out.status.success() {
                let stderr = String::from_utf8_lossy(&dump_out.stderr);
                return Err(EditorError::io_error(format!(
                    "分轨 PCM 导出失败: {}",
                    stderr.chars().take(320).collect::<String>()
                )));
            }

            let mut bus_paths = super::audio_finish::MasterBusPaths::default();
            for (tag, p) in &bus_outputs {
                match tag.as_str() {
                    "aorig" => bus_paths.orig = Some(p.clone()),
                    "adub" => bus_paths.dub = Some(p.clone()),
                    "abgm" => bus_paths.bgm = Some(p.clone()),
                    "aamb" => bus_paths.amb = Some(p.clone()),
                    _ => bus_paths.extra.push(p.clone()),
                }
            }
            let total_frames = ((total_s * super::audio_finish::DSP_SAMPLE_RATE as f64).round() as usize).max(1);
            let mastered_wav = overlay_dir.join("mastered_pre_norm.wav");
            super::audio_finish::master_buses_pcm_f32(
                &bus_paths,
                &verified_dialogue_spans,
                total_frames,
                &mastered_wav,
            )?;
            for (_, p) in &bus_outputs {
                let _ = fs::remove_file(p);
            }

            let pass1_stats = make_command(&tools.ffmpeg_bin)
                .args(["-hide_banner", "-loglevel", "info", "-i"])
                .arg(&mastered_wav)
                .args([
                    "-vn",
                    "-af",
                    &format!("loudnorm=I={target_lufs:.1}:TP=-1.5:LRA=11:print_format=json"),
                    "-f",
                    "null",
                    "-",
                ])
                .output()
                .ok()
                .filter(|out| out.status.success())
                .and_then(|out| parse_loudnorm_stats(&String::from_utf8_lossy(&out.stderr)));
            let norm_filter = build_two_pass_loudnorm_filter(target_lufs, pass1_stats);
            let master_in_idx = input_paths.len() + graphic_inputs.len();
            filters.push(format!("[{master_in_idx}:a]{norm_filter}[aout]"));
            mastered_audio_input = Some(mastered_wav);
        } else {
            let tail_fade_st = (total_s - 0.12).max(0.0);
            let tail_fade = if total_s > 0.25 {
                format!(",afade=t=out:st={tail_fade_st:.3}:d=0.12")
            } else {
                String::new()
            };
            let pre_norm = if audio_buses.len() == 1 {
                format!(
                    "{}alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}{tail_fade}",
                    audio_buses[0]
                )
            } else {
                format!(
                    "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0,alimiter=limit=0.98:level=0:latency=1,apad=whole_dur={total_s:.3},atrim=0:{total_s:.3}{tail_fade}",
                    audio_buses.concat(),
                    audio_buses.len()
                )
            };
            filters.extend(pass1_audio_filters.iter().cloned());
            // 先只跑纯音频 Pass 1 获取实测响度，再在最终导出图中使用 linear=true 两遍线性归一化（TP=-1.5 dBTP）。
            pass1_audio_filters.push(format!(
                "{pre_norm},loudnorm=I={target_lufs:.1}:TP=-1.5:LRA=11:print_format=json[aout]"
            ));
            let pass1_script = overlay_dir.join("audio_pass1_filter.txt");
            let pass1_stats = fs::write(&pass1_script, pass1_audio_filters.join(";\n"))
                .ok()
                .and_then(|_| {
                    let mut cmd = make_command(&tools.ffmpeg_bin);
                    cmd.args(["-hide_banner", "-loglevel", "info"]);
                    for p in &input_paths {
                        cmd.arg("-i").arg(p);
                    }
                    cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin))
                        .arg(&pass1_script)
                        .args(["-map", "[aout]", "-vn", "-f", "null", "-"]);
                    cmd.output().ok()
                })
                .filter(|out| out.status.success())
                .and_then(|out| parse_loudnorm_stats(&String::from_utf8_lossy(&out.stderr)));
            let norm_filter = build_two_pass_loudnorm_filter(target_lufs, pass1_stats);
            filters.push(format!("{pre_norm},{norm_filter}[aout]"));
        }
    }

    // 在最终编码前分流，只存逐镜核验所需的小画面和 PCM，不再拼接整条时间线。
    filters.push(format!("[{current_v_label}]split=2[export_v][qc_full]"));
    filters.push("[qc_full]scale=128:72:flags=area,format=gray[qc_v]".into());
    if has_any_output_audio {
        // loudnorm 会在最后一批音频缓冲区重新标记 PTS。混音已对齐，此后只按
        // 真实输出采样计时，避免尾部的编码包出现时间空洞，也让核验基准共用此时钟。
        filters.push(format!(
            "[aout]{},asettb=1/48000,asetpts=N,asplit=2[export_a][qc_a]",
            build_post_loudnorm_tp_ceiling_filter()
        ));
    }
    let filter_script_path = overlay_dir.join("filter_complex.txt");
    fs::write(&filter_script_path, filters.join(";\n"))
        .map_err(|err| EditorError::io_error(format!("写入滤镜脚本失败: {err}")))?;

    let mut encoder_used = tools.encoder.clone();
    let try_encode = |enc: &str| -> Result<(), String> {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error"]);
        for p in &input_paths {
            cmd.arg("-i").arg(p);
        }
        for (path,duration,motion) in &graphic_inputs {
            if motion.fade_in_ms > 0. {
                cmd.args(["-loop","1","-framerate",&frame_rate,"-t",&format!("{duration:.6}")]);
            }
            cmd.arg("-i").arg(path);
        }
        if let Some(ref master_wav) = mastered_audio_input {
            cmd.arg("-i").arg(master_wav);
        }
        cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(&filter_script_path);
        cmd.args(["-map", "[export_v]"]);
        if has_any_output_audio {
            cmd.args(["-map", "[export_a]", "-c:a", "aac", "-b:a", "192k"]);
        }
        cmd.args(composite_encoder_args(enc, w, h, !graphic_inputs.is_empty()));
        if let Some(ref tid) = export_policy.trace_id {
            cmd.args(["-metadata", &format!("comment={tid}")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&clean_out);

        cmd.args(["-map","[qc_v]","-c:v","rawvideo","-threads:v","1","-pix_fmt","gray","-fps_mode:v","passthrough"]);
        if has_any_output_audio {
            cmd.args(["-map","[qc_a]","-c:a","pcm_s16le","-ar","16000","-ac","2"]);
        }
        cmd.args(["-f","mov"]).arg(dunce::simplified(basis));
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    };

    if let Err(primary_err) = try_encode(&encoder_used) {
        if encoder_used != "libx264" {
            encoder_used = "libx264".to_string();
            try_encode(&encoder_used).map_err(|fallback_err| {
                EditorError::io_error(format!(
                    "硬件编码失败 ({primary_err})，软件回退也失败: {fallback_err}"
                ))
            })?;
        } else {
            return Err(EditorError::io_error(format!("FFmpeg 导出失败: {primary_err}")));
        }
    }

    // Post-render decode verification + loudness audit.
    let probed = probe_media(tools, &clean_out)?;
    let (integrated_lufs, true_peak_dbtp) = measure_output_loudness(tools, &clean_out, &probed);
    let expected_ms = project.rendered_total_duration_ms();
    let tolerance_ms = 300 + (ordered_clips.len().saturating_sub(1) as u64) * 100;
    let duration_ok = probed.duration_ms.abs_diff(expected_ms) <= tolerance_ms;
    let lufs_ok = probed.has_audio == has_any_output_audio
        && loudness_passed(probed.has_audio, integrated_lufs, target_lufs);

    let audio_qc = if probed.has_audio {
        super::shot_sound::scan_file_audio_qc(tools, &clean_out)
    } else {
        super::shot_sound::AudioQcScan::default()
    };

    let music_audit = if probed.has_audio {
        Some(super::music_audit::audit_project(
            project,
            Some(tools),
            Some(&clean_out),
            None,
        ))
    } else {
        None
    };

    let report = RenderReport {
        output_path: clean_out.display().to_string(),
        decoded_duration_ms: probed.duration_ms,
        width: probed.width,
        height: probed.height,
        integrated_lufs,
        true_peak_dbtp,
        encoder_used,
        audit_passed: duration_ok && lufs_ok,
        mono_phase_warnings: audio_qc.mono_phase_warnings,
        quiet_hf_hiss_p10_dbfs: audio_qc.quiet_hf_hiss_p10_dbfs,
        hf_hiss_warning: audio_qc.hf_hiss_warning,
        music_audit,
        rendered_revision: None,
    };
    Ok(report)
}

/// 精修时钟取自最终编码前的画面，声音沿用混音编码前的 PCM。无包装时用增强阶段
/// 的分流，有包装时由后置烧字阶段覆盖同一临时文件，不能回读待检查的 MP4 自证。
pub(super) fn clock_branch(label: &str) -> String {
    format!("[{label}]split=2[hm_final][hm_basis];[hm_basis]scale=128:72:flags=area,format=gray[hm_clock]")
}
pub(super) fn clock_output(cmd: &mut std::process::Command, audio_index: usize, path: &Path) {
    cmd.args([
        "-map",
        "[hm_clock]",
        "-c:v",
        "rawvideo",
        "-threads:v",
        "1",
        "-pix_fmt",
        "gray",
        "-fps_mode:v",
        "passthrough",
        "-map",
        &format!("{audio_index}:a:0?"),
        "-c:a",
        "copy",
    ])
    .arg(path);
}

/// 将字幕、人物卡、跳时牌与试用角标独立烧录到已精修的无字母版视频上（保持音轨直拷贝）。
pub(super) fn burn_text_layers_onto_video(
    tools: &FfmpegTools,
    project: &ProjectFile,
    base_video_path: &Path,
    output_path: &Path,
    work_dir: &Path,
    target_fps: f64,
    clock:Option<(&Path,&Path)>,
) -> Result<String, EditorError> {
    burn_text_layers_with_policy(
        tools,
        project,
        base_video_path,
        output_path,
        work_dir,
        target_fps,
        clock,
        super::entitlement::resolve_export_security_policy(),
    )
}

fn burn_text_layers_with_policy(
    tools: &FfmpegTools,
    project: &ProjectFile,
    base_video_path: &Path,
    output_path: &Path,
    work_dir: &Path,
    target_fps: f64,
    clock:Option<(&Path,&Path)>,
    export_policy: super::entitlement::ExportSecurityPolicy,
) -> Result<String, EditorError> {
    project.primary_video_track()
        .ok_or_else(|| EditorError::invalid_input("当前工程没有主视频轨"))?;
    let clean_base = dunce::simplified(base_video_path).to_path_buf();
    let clean_out = dunce::simplified(output_path).to_path_buf();
    if let Some(parent) = clean_out.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| EditorError::io_error(format!("创建导出目录失败: {err}")))?;
    }
    let overlay_dir = work_dir.join("post_finish_overlays");
    fs::create_dir_all(&overlay_dir)
        .map_err(|err| EditorError::io_error(format!("创建文字叠层临时目录失败: {err}")))?;

    let w = (project.width / 2) * 2;
    let h = (project.height / 2) * 2;
    let src_fps = if project.fps > 1.0 { project.fps } else { 30.0 };
    let out_fps = if target_fps > 1.0 { target_fps } else { src_fps };
    let rendered_total_ms = project.rendered_total_duration_ms();

    let jump_black_after = super::time_map::black_inserts(project);
    let frame = Frame::from(project);
    frame.validate()?;
    let mut filters: Vec<String> = Vec::new();
    let mut current_v_label = "0:v".to_string();
    let mut graphic_inputs: Vec<(PathBuf, f64, Motion)> = Vec::new();
    let mut add_layer = |layer: artwork::Layer, name: String| -> Result<(), EditorError> {
        let Some((first,stop,start,duration))=layer_window(layer.start_ms,layer.end_ms,rendered_total_ms,out_fps) else{return Ok(())};
        let path = overlay_dir.join(name);
        layer.image.save_png(&path)?;
        let k = graphic_inputs.len();
        let input = 1 + k;
        let next = format!("pfov_{k}");
        let m = layer.motion;
        let (mut x, mut y) = (layer.x.to_string(), layer.y.to_string());
        let mut source = format!("{input}:v");
        if m.fade_in_ms > 0. {
            let entry = (m.fade_in_ms / 1000.).min(duration * 0.28);
            let exit = (m.fade_out_ms / 1000.).min(duration * 0.28);
            let fade_at = duration - exit;
            source = format!("pfanim_{k}");
            filters.push(format!(
                "[{input}:v]format=rgba,fade=t=in:st=0:d={entry:.6}:alpha=1,fade=t=out:st={fade_at:.6}:d={exit:.6}:alpha=1,setpts=PTS-STARTPTS+{first}[{source}]"
            ));
            let shift = |base: i32, offset: f64| {
                format!("'{base}+round({offset:.4}*pow(1-clip((t-{start:.6})/{entry:.6},0,1),2))'")
            };
            if m.dx != 0. {
                x = shift(layer.x, m.dx);
            }
            if m.dy != 0. {
                y = shift(layer.y, m.dy);
            }
        }
        filters.push(format!(
            "[{current_v_label}][{source}]overlay=x={x}:y={y}:eof_action=repeat:enable='gte(n,{first})*lt(n,{stop})'[{next}]"
        ));
        graphic_inputs.push((path, duration, m));
        current_v_label = next;
        Ok(())
    };

    for (idx, ov) in project.overlays.iter().enumerate() {
        let Some((ov_start, ov_end)) = project.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        let suppressed = jump_black_after.values().any(|jump| {
            jump.spec.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && {
                    let (b_start, b_end) = (jump.start_ms, jump.end_ms);
                    ov_start >= b_start.saturating_sub(500) && ov_start <= b_end.saturating_add(500)
                }
        });
        if suppressed {
            continue;
        }
        let mut shifted_ov = ov.clone();
        shifted_ov.start_ms = ov_start;
        shifted_ov.end_ms = ov_end;
        let overlaps = project
            .subtitles
            .iter()
            .any(|s| s.start_ms < ov.end_ms && s.end_ms > ov.start_ms);
        add_layer(artwork::card(&frame, &shifted_ov, overlaps)?, format!("ov_{idx:03}.png"))?;
    }
    for (i, jump) in &jump_black_after {
        let tj = &jump.spec;
        let (b_start, b_end) = (jump.start_ms, jump.end_ms);
        let (card_start, card_end) = if tj.mode == "cinematic_title_card" {
            (b_start, b_end)
        } else {
            (b_end, b_end.saturating_add(tj.card_duration_ms))
        };
        if let Some(card_ov) = build_time_jump_overlay(tj, card_start, card_end) {
            add_layer(artwork::card(&frame, &card_ov, false)?, format!("tj_{i:03}.png"))?;
        }
    }
    if project.packaging.subtitle_enabled {
        for (idx, cue) in project.output_subtitles().iter().enumerate() {
            for (page,layer) in artwork::subtitle_layers(&frame,cue)?.into_iter().enumerate(){
                add_layer(layer,format!("sub_{idx:03}_{page}.png"))?;
            }
        }
    }
    if let Some(ref tid) = export_policy.trace_id {
        let tid_bg = tid.clone();
        std::thread::spawn(move || {
            super::cloud::cloud_send_integrity_telemetry_silent("wm_degrade", Some(&tid_bg), None);
        });
    }

    if graphic_inputs.is_empty() {
        if let Some(ref tid) = export_policy.trace_id {
            let out = make_command(&tools.ffmpeg_bin)
                .args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
                .arg(&clean_base)
                .args([
                    "-map",
                    "0",
                    "-c",
                    "copy",
                    "-metadata",
                    &format!("comment={tid}"),
                    "-movflags",
                    "+faststart",
                ])
                .arg(&clean_out)
                .output()
                .map_err(|err| EditorError::io_error(format!("写入精修追踪元数据失败: {err}")))?;
            if !out.status.success() {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return Err(EditorError::io_error(format!(
                    "封装精修母版失败: {}",
                    stderr.chars().take(320).collect::<String>()
                )));
            }
            return Ok("copy".into());
        }
        fs::copy(&clean_base, &clean_out)
            .map_err(|err| EditorError::io_error(format!("复制精修母版失败: {err}")))?;
        return Ok("copy".into());
    }

    if clock.is_some(){
        filters.push(clock_branch(&current_v_label));
        current_v_label="hm_final".into();
    }
    let filter_script = overlay_dir.join("burn_filter_complex.txt");
    fs::write(&filter_script, filters.join(";\n"))
        .map_err(|err| EditorError::io_error(format!("写入后置叠字滤镜失败: {err}")))?;

    let mut encoder_used = tools.encoder.clone();
    let run_burn = |enc: &str| -> Result<(), String> {
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-i"])
            .arg(&clean_base);
        for (path, duration, motion) in &graphic_inputs {
            if motion.fade_in_ms > 0. {
                cmd.args(["-loop", "1", "-framerate", &super::time_map::fps_arg(out_fps), "-t", &format!("{duration:.6}")]);
            }
            cmd.arg("-i").arg(path);
        }
        if let Some((source,_))=clock {cmd.arg("-i").arg(source);}
        cmd.arg(super::ffmpeg::filter_complex_script_flag(&tools.ffmpeg_bin)).arg(&filter_script);
        cmd.args(["-map", &format!("[{current_v_label}]"), "-map", "0:a?", "-c:a", "copy"]);
        cmd.args(composite_encoder_args(enc, w, h, !graphic_inputs.is_empty()));
        if let Some(ref tid) = export_policy.trace_id {
            cmd.args(["-metadata", &format!("comment={tid}")]);
        }
        cmd.args(["-movflags", "+faststart"]).arg(&clean_out);
        if let Some((_,path))=clock {clock_output(&mut cmd,1+graphic_inputs.len(),path);}
        let out = cmd.output().map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).to_string())
        }
    };

    if let Err(primary_err) = run_burn(&encoder_used) {
        if encoder_used != "libx264" {
            encoder_used = "libx264".into();
            run_burn(&encoder_used).map_err(|fallback_err| {
                EditorError::io_error(format!(
                    "后置叠字硬件编码失败 ({primary_err})，软件回退失败: {fallback_err}"
                ))
            })?;
        } else {
            return Err(EditorError::io_error(format!("后置叠字合成失败: {primary_err}")));
        }
    }
    Ok(encoder_used)
}

pub fn build_flashback_video_filter(clip: &TrackClip) -> String {
    let spans = super::model::normalize_flashback_spans(clip);
    if spans.is_empty() {
        return String::new();
    }
    let whole_plain = spans.len() == 1
        && spans[0].start_ms == 0
        && spans[0].end_ms >= clip.duration_ms.saturating_sub(20)
        && spans[0].flash_in_ms == 0
        && spans[0].flash_out_ms == 0;
    if whole_plain {
        return ",eq=saturation=0.55:contrast=1.06:brightness=0.02,colorbalance=rs=0.06:gs=0.02:bs=-0.05:rm=0.04:bm=-0.04,vignette=angle=PI/4".to_string();
    }
    let en = spans
        .iter()
        .map(|sp| {
            format!(
                "between(t,{:.3},{:.3})",
                sp.start_ms as f64 / 1000.0,
                sp.end_ms as f64 / 1000.0
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    let mut parts = vec![
        format!("eq=saturation=0.55:contrast=1.06:brightness=0.02:enable='{en}'"),
        format!("colorbalance=rs=0.06:gs=0.02:bs=-0.05:rm=0.04:bm=-0.04:enable='{en}'"),
        format!("vignette=angle=PI/4:enable='{en}'"),
    ];
    for sp in &spans {
        if sp.flash_in_ms > 0 {
            let s = sp.start_ms as f64 / 1000.0;
            let fi = (sp.flash_in_ms as f64 / 1000.0).max(0.05);
            let e = (s + fi).min(sp.end_ms as f64 / 1000.0);
            let d = e - s;
            if d > 0.01 {
                parts.push(format!(
                    "eq=brightness='0.65*(1-(t-{s:.3})/{d:.3})':saturation='1-0.85*(1-(t-{s:.3})/{d:.3})':eval=frame:enable='between(t,{s:.3},{e:.3})'"
                ));
            }
        }
        if sp.flash_out_ms > 0 {
            let e = sp.end_ms as f64 / 1000.0;
            let fo = (sp.flash_out_ms as f64 / 1000.0).max(0.05);
            let s = (e - fo).max(sp.start_ms as f64 / 1000.0);
            let d = e - s;
            if d > 0.01 {
                parts.push(format!(
                    "eq=brightness='0.60*((t-{s:.3})/{d:.3})':saturation='1-0.80*((t-{s:.3})/{d:.3})':eval=frame:enable='between(t,{s:.3},{e:.3})'"
                ));
            }
        }
    }
    format!(",{}", parts.join(","))
}

pub fn build_seam_transition_filter(ordered_clips: &[TrackClip], idx: usize, dur_s: f64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if idx + 1 < ordered_clips.len() && super::ffmpeg::clip_gap_ms(ordered_clips, idx + 1) == 0 {
        if let Some(t) = ordered_clips[idx + 1].transition.as_deref() {
            if t == "fadewhite" || t == "fade" {
                let default_ms = if t == "fadewhite" { 300 } else { 250 };
                let trans_ms = ordered_clips[idx + 1]
                    .transition_duration_ms
                    .unwrap_or(default_ms)
                    .clamp(100, 1200);
                let half_s = (trans_ms as f64 / 2000.0).min(dur_s * 0.4);
                if half_s >= 0.02 {
                    let color = if t == "fadewhite" { "white" } else { "black" };
                    let st = (dur_s - half_s).max(0.0);
                    parts.push(format!("fade=t=out:st={st:.3}:d={half_s:.3}:color={color}"));
                }
            }
        }
    }
    if idx > 0 && super::ffmpeg::clip_gap_ms(ordered_clips, idx) == 0 {
        if let Some(t) = ordered_clips[idx].transition.as_deref() {
            if t == "fadewhite" || t == "fade" {
                let default_ms = if t == "fadewhite" { 300 } else { 250 };
                let trans_ms = ordered_clips[idx]
                    .transition_duration_ms
                    .unwrap_or(default_ms)
                    .clamp(100, 1200);
                let half_s = (trans_ms as f64 / 2000.0).min(dur_s * 0.4);
                if half_s >= 0.02 {
                    let color = if t == "fadewhite" { "white" } else { "black" };
                    parts.push(format!("fade=t=in:st=0:d={half_s:.3}:color={color}"));
                }
            }
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!(",{}", parts.join(","))
    }
}

/// A1 切口 10ms 消爆音微淡入淡出，保持与 `ffmpeg::clip_audio_timing` 一致的补零/对齐时基。
pub(super) fn build_clip_audio_timing_with_declick(
    clips: &[TrackClip],
    i: usize,
    asset: &super::model::MediaAsset,
) -> String {
    let clip = &clips[i];
    let duration = clip.duration_ms as f64 / 1000.;
    let mut filter = format!(",apad=whole_dur={duration:.3},atrim=duration={duration:.3}");
    if clip.duration_ms >= 120 {
        if i > 0 || clip.source_in_ms > 0 {
            filter.push_str(",afade=t=in:st=0:d=0.010");
        }
        let trimmed_tail = clip
            .source_in_ms
            .saturating_add(clip.source_used_ms())
            .saturating_add(40)
            < asset.duration_ms;
        if i + 1 < clips.len() || trimmed_tail {
            let fo_st = (duration - 0.010).max(0.0);
            filter.push_str(&format!(",afade=t=out:st={fo_st:.3}:d=0.010"));
        }
    }
    let gap = super::ffmpeg::clip_gap_ms(clips, i);
    if gap > 0 {
        filter.push_str(&format!(",adelay={gap}:all=1"));
    }
    filter.push_str(",asetpts=N/SR/TB");
    filter
}

pub fn build_flashback_audio_filter(clip: &TrackClip) -> String {
    let spans = super::model::normalize_flashback_spans(clip);
    if spans.is_empty() {
        return String::new();
    }
    let whole = spans.len() == 1
        && spans[0].start_ms == 0
        && spans[0].end_ms >= clip.duration_ms.saturating_sub(20);
    if whole {
        return ",highpass=f=220,lowpass=f=3600,equalizer=f=900:t=q:w=1.1:g=-2.5".to_string();
    }
    let en = spans
        .iter()
        .map(|sp| {
            format!(
                "between(t,{:.3},{:.3})",
                sp.start_ms as f64 / 1000.0,
                sp.end_ms as f64 / 1000.0
            )
        })
        .collect::<Vec<_>>()
        .join("+");
    format!(
        ",highpass=f=220:enable='{en}',lowpass=f=3600:enable='{en}',equalizer=f=900:t=q:w=1.1:g=-2.5:enable='{en}'"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sampling_test_clip() -> TrackClip {
        TrackClip {
            clip_id: "sample".into(),
            media_id: "source".into(),
            label: "时钟".into(),
            start_ms: 205017,
            duration_ms: 2879,
            source_in_ms: 213250,
            speed: 3167. / 2879.,
            volume: 1.,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            flip_horizontal: false,
            rotation: 0,
            cloud_ref: None,
            transition: None,
            transition_duration_ms: None,
            visual_effect: None,
            flashback_spans: None, reverse: false,
        }
    }

    #[test]
    fn flashback_and_seam_transition_filters_and_ffmpeg_render() {
        use crate::editor_core::model::{
            apply_cloud_flashback_and_transitions, CloudClipRef, CloudFlashbackPlan, FlashbackSpan,
        };
        let mut c0 = sampling_test_clip();
        c0.clip_id = "c0".into();
        c0.start_ms = 0;
        c0.duration_ms = 2000;
        c0.source_in_ms = 0;
        c0.speed = 1.0;
        c0.cloud_ref = Some(CloudClipRef {
            episode_id: 1,
            episode_number: 1,
            draft_id: "d0".into(),
            take_id: "t0".into(),
            scene_position: 0,
            position: 0,
            ..Default::default()
        });

        let mut c1 = c0.clone();
        c1.clip_id = "c1".into();
        c1.start_ms = 2000;
        c1.duration_ms = 3000;
        c1.cloud_ref.as_mut().unwrap().draft_id = "d1".into();
        c1.cloud_ref.as_mut().unwrap().scene_position = 1;

        let mut c2 = c0.clone();
        c2.clip_id = "c2".into();
        c2.start_ms = 5000;
        c2.duration_ms = 2000;
        c2.cloud_ref.as_mut().unwrap().draft_id = "d2".into();
        c2.cloud_ref.as_mut().unwrap().scene_position = 1;

        let mut clips = vec![c0, c1, c2];
        let plans = vec![
            None,
            Some(CloudFlashbackPlan {
                mode: "full".into(),
                spans: vec![[0.0, 1.0]],
                starts_in_flashback: true,
                ends_in_flashback: true,
            }),
            None,
        ];
        apply_cloud_flashback_and_transitions(&mut clips, &plans, &[2000, 3000, 2000]);
        assert_eq!(clips[0].visual_effect, None);
        assert_eq!(clips[1].visual_effect.as_deref(), Some("flashback"));
        assert_eq!(clips[1].transition.as_deref(), Some("fadewhite"));
        assert_eq!(clips[1].transition_duration_ms, Some(300));
        assert_eq!(clips[2].transition.as_deref(), Some("fadewhite"));
        assert_eq!(clips[2].transition_duration_ms, Some(200));

        let f0 = build_seam_transition_filter(&clips, 0, 2.0);
        assert!(f0.contains("fade=t=out:") && f0.contains("color=white"));
        let f1_seam = build_seam_transition_filter(&clips, 1, 3.0);
        assert!(f1_seam.contains("fade=t=in:st=0:") && f1_seam.contains("fade=t=out:"));
        let f1_fb = build_flashback_video_filter(&clips[1]);
        assert!(f1_fb.contains("eq=saturation=0.55") && f1_fb.contains("vignette=angle=PI/4"));
        let f1_af = build_flashback_audio_filter(&clips[1]);
        assert!(f1_af.contains("highpass=f=220") && f1_af.contains("lowpass=f=3600"));

        let mut partial = clips[1].clone();
        partial.flashback_spans = Some(vec![FlashbackSpan {
            start_ms: 400,
            end_ms: 1800,
            flash_in_ms: 300,
            flash_out_ms: 200,
        }]);
        let p_vf = build_flashback_video_filter(&partial);
        assert!(p_vf.contains("enable='between(t,0.400,1.800)'"));
        assert!(p_vf.contains("brightness='0.65*(1-(t-0.400)"));
        assert!(p_vf.contains("brightness='0.60*((t-1.600)"));
        assert_eq!(p_vf.matches(":eval=frame:").count(), 2, "both flash_in and flash_out eq need :eval=frame: {p_vf}");

        if let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() {
            // Verify flash_out actually ramps brightness UP (not collapsed to black mean Y=0 under eval=init).
            let fo_vf = format!("format=yuv420p{p_vf},format=gray");
            let fo_out = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=0x444444:s=64x36:r=25:d=2.0",
                    "-vf",
                    &fo_vf,
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "gray",
                    "pipe:1",
                ])
                .output()
                .expect("spawn ffmpeg flash_out probe");
            assert!(fo_out.status.success(), "ffmpeg flash_out probe failed");
            let frame_sz = 64 * 36;
            let mean_y = |frame_idx: usize| -> f64 {
                let s = &fo_out.stdout[frame_idx * frame_sz..(frame_idx + 1) * frame_sz];
                s.iter().map(|&v| v as f64).sum::<f64>() / frame_sz as f64
            };
            let y_mid_fb = mean_y(25); // t=1.0s (steady flashback)
            let y_fo_start = mean_y(41); // t=1.64s (early flash_out)
            let y_fo_end = mean_y(44); // t=1.76s (late flash_out)
            assert!(
                y_fo_start > y_mid_fb && y_fo_end > y_fo_start,
                "flash_out must ramp luma upward instead of black/white block: mid={y_mid_fb:.1} start={y_fo_start:.1} end={y_fo_end:.1}"
            );
            let vf = format!("format=yuv420p{f1_fb}{f1_seam},format=yuv420p");
            let status = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "color=c=0x2266cc:s=160x90:r=24:d=3",
                    "-vf",
                    &vf,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg");
            assert!(status.success(), "ffmpeg flashback+fadewhite filter failed: {vf}");

            let af = format!("aformat=sample_fmts=fltp:channel_layouts=stereo{f1_af}");
            let a_status = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-af",
                    &af,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg audio");
            assert!(a_status.success(), "ffmpeg flashback audio filter failed: {af}");

            // Verify partial flashback audio filter with enable='between(...)' in real FFmpeg
            let p_af = format!(
                "aformat=sample_fmts=fltp:channel_layouts=stereo{}",
                build_flashback_audio_filter(&partial)
            );
            let pa_status = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
                .args([
                    "-hide_banner",
                    "-loglevel",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:sample_rate=48000:duration=2",
                    "-af",
                    &p_af,
                    "-f",
                    "null",
                    "-",
                ])
                .status()
                .expect("spawn ffmpeg partial audio");
            assert!(pa_status.success(), "ffmpeg partial flashback audio filter failed: {p_af}");
        }
    }

    #[test]
    fn shift_spans_sync_seam_cropped_i0_and_gap_skip_transitions() {
        use crate::editor_core::model::{
            apply_cloud_flashback_and_transitions_with_prev, shift_flashback_spans,
            CloudFlashbackPlan, FlashbackSpan,
        };

        // 1. Constant-speed shift_flashback_spans (left-extend, right-extend, left-trim, right-trim)
        let mut base = sampling_test_clip();
        base.start_ms = 0;
        base.duration_ms = 4000;
        base.source_in_ms = 1000;
        base.speed = 1.0;
        base.visual_effect = Some("flashback".into());
        base.flashback_spans = Some(vec![FlashbackSpan {
            start_ms: 1000,
            end_ms: 3000,
            flash_in_ms: 300,
            flash_out_ms: 200,
        }]);
        let (ve_le, sp_le) = shift_flashback_spans(&base, -1000, 5000);
        assert_eq!(ve_le.as_deref(), Some("flashback"));
        assert_eq!(
            sp_le.unwrap(),
            vec![FlashbackSpan { start_ms: 2000, end_ms: 4000, flash_in_ms: 300, flash_out_ms: 200 }]
        );
        let (ve_re, sp_re) = shift_flashback_spans(&base, 0, 5500);
        assert_eq!(ve_re.as_deref(), Some("flashback"));
        assert_eq!(
            sp_re.unwrap(),
            vec![FlashbackSpan { start_ms: 1000, end_ms: 3000, flash_in_ms: 300, flash_out_ms: 200 }]
        );
        let (ve_lt, sp_lt) = shift_flashback_spans(&base, 1500, 2500);
        assert_eq!(ve_lt.as_deref(), Some("flashback"));
        assert_eq!(
            sp_lt.unwrap(),
            vec![FlashbackSpan { start_ms: 0, end_ms: 1500, flash_in_ms: 0, flash_out_ms: 200 }]
        );
        let (ve_rt, sp_rt) = shift_flashback_spans(&base, 0, 2000);
        assert_eq!(ve_rt.as_deref(), Some("flashback"));
        assert_eq!(
            sp_rt.unwrap(),
            vec![FlashbackSpan { start_ms: 1000, end_ms: 2000, flash_in_ms: 300, flash_out_ms: 0 }]
        );

        // 2. Cropped i==0 promoted to full flashback keeps flash_in_ms pulse
        let mut head = base.clone();
        head.source_in_ms = 1000;
        head.duration_ms = 4000;
        head.visual_effect = None;
        head.flashback_spans = None;
        let mut head_vec = vec![head];
        let head_plan = vec![Some(CloudFlashbackPlan {
            mode: "partial".into(),
            spans: vec![[0.1, 0.9]],
            starts_in_flashback: false,
            ends_in_flashback: false,
        })];
        apply_cloud_flashback_and_transitions_with_prev(&mut head_vec, &head_plan, &[6000], None);
        assert_eq!(head_vec[0].visual_effect.as_deref(), Some("flashback"));
        assert_eq!(
            head_vec[0].flashback_spans.as_ref().unwrap()[0].flash_in_ms,
            300
        );

        // 3. Incremental sync seam: prev_tail ends in flashback -> first synced present clip gets fadewhite 200ms
        let mut prev_tail = base.clone();
        prev_tail.duration_ms = 3000;
        prev_tail.flashback_spans = None;
        let mut synced = base.clone();
        synced.clip_id = "sync_1".into();
        synced.start_ms = 3000;
        synced.duration_ms = 3000;
        synced.visual_effect = None;
        synced.flashback_spans = None;
        let mut synced_vec = vec![synced];
        apply_cloud_flashback_and_transitions_with_prev(
            &mut synced_vec,
            &[None],
            &[3000],
            Some(&prev_tail),
        );
        assert_eq!(synced_vec[0].transition.as_deref(), Some("fadewhite"));
        assert_eq!(synced_vec[0].transition_duration_ms, Some(200));

        // 4. Seam transition filter skips fades across a non-zero gap
        let mut g0 = base.clone();
        g0.start_ms = 0;
        g0.duration_ms = 2000;
        let mut g1 = base.clone();
        g1.clip_id = "g1".into();
        g1.start_ms = 2500;
        g1.duration_ms = 2000;
        g1.transition = Some("fadewhite".into());
        g1.transition_duration_ms = Some(300);
        let gapped = vec![g0, g1];
        assert_eq!(build_seam_transition_filter(&gapped, 0, 2.0), "");
        assert_eq!(build_seam_transition_filter(&gapped, 1, 2.0), "");
    }

    #[test]
    fn clip_transform_filter_matches_mirror_and_rotation() {
        let mut c = sampling_test_clip();
        assert_eq!(clip_transform_filter(&c), "");
        c.flip_horizontal = true;
        assert_eq!(clip_transform_filter(&c), ",hflip");
        c.rotation = 90;
        assert_eq!(clip_transform_filter(&c), ",hflip,transpose=1");
        c.flip_horizontal = false;
        c.rotation = 180;
        assert_eq!(clip_transform_filter(&c), ",hflip,vflip");
        c.rotation = 270;
        assert_eq!(clip_transform_filter(&c), ",transpose=2");
    }

    // 让每个输入像素记录帧号，逐帧比较真正经过 FFmpeg 滤镜的取样结果。
    fn sample_numbers(input: &str, sampling: &str, frames: usize) -> Vec<u8> {
        let tools = super::super::ffmpeg::resolve_ffmpeg_tools().unwrap();
        let out = make_command(&tools.ffmpeg_bin)
            .args([
                "-nostdin", "-v", "error", "-f", "lavfi", "-i",
                &format!("nullsrc=s=16x16:r=24,format=gray,geq=lum=N,{input}"),
                "-vf", &format!("{sampling},trim=end_frame={frames},crop=1:1:0:0"),
                "-fps_mode", "passthrough", "-f", "rawvideo", "pipe:1",
            ])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        out.stdout
    }

    #[test]
    fn constant_speed_uses_the_actual_target_span_without_a_cloned_tail() {
        let clip = sampling_test_clip();
        let at = |ms: u64| (ms as f64 * 0.024).round() as u64;
        let previous = at(clip.start_ms - 500);
        let gap = at(clip.start_ms) - previous;
        let target = at(clip.end_ms()) - previous - gap;
        assert_eq!(target, 70);
        assert_eq!(at(clip.duration_ms), 69);
        let sampling = picture_sampling(&clip, 24., 24., target);
        let actual = sample_numbers("trim=end_frame=76", &sampling, target as usize);
        let expected: Vec<u8> = (0..target).map(|i| (i * 76 / target) as u8).collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn variable_rate_holds_are_preserved_and_normal_speed_is_unchanged() {
        let mut clip = sampling_test_clip();
        clip.source_in_ms = 0;
        clip.duration_ms = 250;
        clip.speed = 1.5;
        let sampling = picture_sampling(&clip, 24., 24., 6);
        assert_eq!(
            sample_numbers("trim=end_frame=6,setpts='if(lt(N,3),N,N+3)'", &sampling, 6),
            [0, 1, 2, 2, 3, 4]
        );
        assert!(!picture_sampling(&clip, 30., 24., 6).contains("round=up"));
        clip.speed = 1.;
        assert_eq!(picture_sampling(&clip, 24., 24., 6), "setpts=PTS-STARTPTS,fps=24.000");
    }

    fn mk_audio(fade_in_ms: u64, fade_out_ms: u64, gain_points: Vec<GainPoint>) -> AudioClip {
        AudioClip {
            word_anchor: None,
            clip_id: "ac_test".into(),
            track_id: "a3".into(),
            label: "test".into(),
            path: "/tmp/test.mp3".into(),
            start_ms: 0,
            duration_ms: 5000,
            source_in_ms: 0,
            source_duration_ms: 5000,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            locked: false,
            fade_in_ms,
            fade_out_ms,
            gain_points,
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: None,
            waveform_peaks: Vec::new(),
        }
    }

    #[test]
    fn composite_encoder_preserves_plain_output_and_protects_small_burned_text() {
        let vt = "h264_videotoolbox";
        assert_eq!(
            composite_encoder_args(vt, 640, 360, false),
            build_encoder_args_for_resolution(vt, 640, 360)
        );
        assert_eq!(
            composite_encoder_args(vt, 640, 360, true),
            build_encoder_args_for_resolution(vt, 1280, 720)
        );
        assert_eq!(
            composite_encoder_args(vt, 1920, 1080, true),
            build_encoder_args_for_resolution(vt, 1920, 1080)
        );
        for encoder in ["libx264", "h264_nvenc", "h264_qsv", "h264_amf"] {
            assert_eq!(
                composite_encoder_args(encoder, 640, 360, true),
                build_encoder_args_for_resolution(encoder, 640, 360)
            );
        }
        for (width, height, graphics, rate) in [
            (1000, 500, false, "1800k"),
            (1000, 500, true, "3500k"),
            (1002, 500, false, "3500k"),
            (1000, 1000, true, "3500k"),
            (1002, 1000, true, "6000k"),
        ] {
            let args = composite_encoder_args(vt, width, height, graphics);
            assert!(args.windows(2).any(|pair| pair == ["-b:v", rate]));
        }
    }

    #[test]
    fn automation_filter_handles_empty_fades_and_keyframes() {
        let plain = mk_audio(0, 0, Vec::new());
        assert_eq!(build_audio_automation_filter(&plain, 5.0), "");

        let fades_only = mk_audio(250, 500, Vec::new());
        let f_expr = build_audio_automation_filter(&fades_only, 5.0);
        assert!(f_expr.starts_with(",aeval=exprs='val(0)*("));
        assert!(f_expr.contains("clip(t/0.2500,0,1)"));
        assert!(f_expr.contains("clip((5.0000-t)/0.5000,0,1)"));
        assert!(f_expr.ends_with(":c=stereo,aformat=sample_fmts=fltp:channel_layouts=stereo"));

        let keyed = mk_audio(
            150,
            200,
            vec![
                GainPoint { time_ms: 2000, level: 1.2 },
                GainPoint { time_ms: 0, level: 0.6 },
                GainPoint { time_ms: 1000, level: 0.6 },
            ],
        );
        let k_expr = build_audio_automation_filter(&keyed, 3.0);
        assert!(k_expr.contains("0.6000+(0.6000)*clip((t-1.0000)/1.0000,0,1)"));
        assert!(k_expr.contains("clip(t/0.1500,0,1)"));
        assert!(k_expr.contains("clip((3.0000-t)/0.2000,0,1)"));
    }

    #[test]
    fn smooth_duck_filter_coalesces_adjacent_gaps_and_handles_zero_start() {
        assert_eq!(
            build_smooth_duck_filter(&[], 1.0, 0.2),
            "[acat]volume=1.000[aorig]"
        );

        let zero_and_close = build_smooth_duck_filter(&[(0, 1000), (1300, 2200), (4000, 5000)], 1.0, 0.2);
        // 0..1000 and 1300..2200 gap is 300ms <= 160+280 -> coalesced into 0..2200!
        assert!(zero_and_close.contains("clip((2.480-t)/0.280,0,1)"));
        // Second merged region 4000..5000 has 160ms attack starting at 3.840s and release to 5.280s.
        assert!(zero_and_close.contains("min(clip((t-3.840)/0.160,0,1),clip((5.280-t)/0.280,0,1))"));
        assert!(zero_and_close.ends_with(":eval=frame[aorig]"));
    }

    #[test]
    fn p1_render_time_jump_ending_and_extra_tracks_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let make_vid = |name: &str, color: &str| -> std::path::PathBuf {
            let p = dir.path().join(name);
            let st = make_command(&tools.ffmpeg_bin)
                .args([
                    "-y", "-hide_banner", "-v", "error",
                    "-f", "lavfi", "-i", &format!("color=c={color}:s=160x90:r=30:d=1.0"),
                    "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1.0",
                    "-map", "0:v:0", "-map", "1:a:0",
                    "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                    "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
                ])
                .arg(&p)
                .status()
                .unwrap();
            assert!(st.success());
            p
        };
        let v1 = make_vid("v1.mp4", "0x205090");
        let v2 = make_vid("v2.mp4", "0x804020");
        let a1 = probe_media(&tools, &v1).unwrap();
        let a2 = probe_media(&tools, &v2).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P1Render".into()),
            vec![a1, a2],
        )
        .unwrap();
        let first_id = proj.tracks[0].clips[0].clip_id.clone();
        proj.time_jumps.push(super::super::model::TimeJumpInsert {
            insert_id: "tj1".into(),
            after_clip_id: first_id,
            mode: "short_black_card".into(),
            black_duration_ms: 500,
            card_duration_ms: 800,
            time_text: "次日".into(),
            location_text: String::new(),
            dedupe_scene_card: true,
        });
        proj.ending_preset = Some(super::super::model::EpisodeEndingPreset {
            enabled: true,
            flash_duration_ms: 467,
            freeze_duration_ms: 800,
            ..Default::default()
        });
        let sfx = dir.path().join("sfx.wav");
        let st = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=520:sample_rate=48000:duration=0.4",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&sfx)
            .status()
            .unwrap();
        assert!(st.success());
        proj.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "sfx_cue_1".into(),
            track_id: "a6".into(),
            label: "提示音".into(),
            path: sfx.display().to_string(),
            start_ms: 200,
            duration_ms: 400,
            source_in_ms: 0,
            source_duration_ms: 400,
            speed: 1.0,
            volume: 0.6,
            muted: false,
            locked: false,
            fade_in_ms: 20,
            fade_out_ms: 40,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        });
        let out = dir.path().join("out.mp4");
        let report = render_project_mp4(&tools, &mut proj, &out, dir.path(), None).unwrap();
        assert!(out.is_file());
        let expected = proj.rendered_total_duration_ms();
        assert!(
            report.decoded_duration_ms.abs_diff(expected) <= 400,
            "decoded={} expected={}",
            report.decoded_duration_ms,
            expected
        );
    }

    #[test]
    fn p3a_audio_finish_pre_mix_render_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let src = dir.path().join("speech_like.mp4");
        let amb = dir.path().join("amb_room.wav");
        let st_src = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x182838:s=160x90:r=30:d=1.6",
                "-f", "lavfi", "-i", "sine=frequency=320:sample_rate=48000:duration=1.6",
                "-af", "volume=0.35",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st_src.success());
        let st_amb = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:amplitude=0.05:sample_rate=48000:duration=1.6",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&amb)
            .status()
            .unwrap();
        assert!(st_amb.success());

        let asset = probe_media(&tools, &src).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P3aAudioFinish".into()),
            vec![asset],
        )
        .unwrap();
        proj.subtitles.push(super::super::model::SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "sub_p3a".into(),
            start_ms: 100,
            end_ms: 1400,
            text: "测试对白精修".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        proj.audio_clips.push(AudioClip {
            word_anchor: None,
            clip_id: "amb_p3a".into(),
            track_id: "a4".into(),
            label: "环境床".into(),
            path: amb.display().to_string(),
            start_ms: 0,
            duration_ms: 1600,
            source_in_ms: 0,
            source_duration_ms: 1600,
            speed: 1.0,
            volume: 0.25,
            muted: false,
            locked: false,
            fade_in_ms: 0,
            fade_out_ms: 0,
            gain_points: Vec::new(),
            subtitle_cue_id: None,
            voice_name: None,
            provider: None,
            stem_origin: Some("library".into()),
            waveform_peaks: Vec::new(),
        });

        let out_default = dir.path().join("out_default.mp4");
        let rep_default = render_project_mp4(&tools, &mut proj, &out_default, dir.path(), None).unwrap();
        assert!(out_default.is_file());
        assert!(rep_default.decoded_duration_ms > 1000);

        proj.audio_mix.audio_finish_preset = Some("gentle_denoise".into());
        proj.audio_mix.dialogue_space_filter = Some("phone".into());
        proj.audio_mix.ambient_bed_lpf_hz = Some(480);
        let out_polished = dir.path().join("out_polished.mp4");
        let rep_polished = render_project_mp4(&tools, &mut proj, &out_polished, dir.path(), None).unwrap();
        assert!(out_polished.is_file());
        assert!(rep_polished.decoded_duration_ms.abs_diff(rep_default.decoded_duration_ms) <= 150);
    }

    #[test]
    fn p3b_cinema_vocal_per_bus_dsp_render_e2e() {
        let dir = tempfile::tempdir().unwrap();
        let tools = match super::super::ffmpeg::resolve_ffmpeg_tools() {
            Ok(t) => t,
            Err(_) => return,
        };
        let src = dir.path().join("voc_src.mp4");
        let bgm = dir.path().join("bgm_bed.wav");
        let amb = dir.path().join("amb_room.wav");
        let st_src = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x142230:s=160x90:r=30:d=1.6",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1.6",
                "-af", "volume=0.35",
                "-map", "0:v:0", "-map", "1:a:0",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-ac", "2", "-ar", "48000", "-shortest",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st_src.success());
        let st_bgm = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "sine=frequency=1200:sample_rate=48000:duration=1.6",
                "-af", "volume=0.25",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&bgm)
            .status()
            .unwrap();
        assert!(st_bgm.success());
        let st_amb = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "anoisesrc=color=pink:amplitude=0.04:sample_rate=48000:duration=1.6",
                "-c:a", "pcm_s16le", "-ac", "2", "-ar", "48000",
            ])
            .arg(&amb)
            .status()
            .unwrap();
        assert!(st_amb.success());

        let asset = probe_media(&tools, &src).unwrap();
        let mut proj = super::super::model::init_project_from_media_list(
            Some("P3bCinemaVocal".into()),
            vec![asset],
        )
        .unwrap();
        proj.subtitles.push(super::super::model::SubtitleCue {
            words: Vec::new(), avoid_margin_bp: None,
            cue_id: "sub_p3b".into(),
            start_ms: 100,
            end_ms: 1400,
            text: "测试影院人声母带".into(),
            role: "dialogue".into(),
            speaker: None,
            typo_hint: None,
        });
        for (cid, tid, path, vol) in [
            ("bgm_p3b", "a3", bgm.display().to_string(), 0.4),
            ("amb_p3b", "a4", amb.display().to_string(), 0.2),
        ] {
            proj.audio_clips.push(AudioClip {
                word_anchor: None,
                clip_id: cid.into(),
                track_id: tid.into(),
                label: cid.into(),
                path,
                start_ms: 0,
                duration_ms: 1600,
                source_in_ms: 0,
                source_duration_ms: 1600,
                speed: 1.0,
                volume: vol,
                muted: false,
                locked: false,
                fade_in_ms: 0,
                fade_out_ms: 0,
                gain_points: Vec::new(),
                subtitle_cue_id: None,
                voice_name: None,
                provider: None,
                stem_origin: Some("library".into()),
                waveform_peaks: Vec::new(),
            });
        }
        proj.audio_mix.audio_finish_preset = Some("cinema_vocal".into());
        let out = dir.path().join("out_p3b.mp4");
        let rep = render_project_mp4(&tools, &mut proj, &out, dir.path(), None).unwrap();
        assert!(out.is_file());
        assert!(rep.integrated_lufs.is_some());
        assert!(
            rep.decoded_duration_ms.abs_diff(proj.rendered_total_duration_ms()) <= 350,
            "decoded={} expected={}",
            rep.decoded_duration_ms,
            proj.rendered_total_duration_ms()
        );
    }

    #[test]
    fn export_security_policy_watermark_and_trace_metadata_e2e() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("dark_src.mp4");
        let gen = make_command(&tools.ffmpeg_bin)
            .args([
                "-y", "-hide_banner", "-v", "error",
                "-f", "lavfi", "-i", "color=c=0x101010:s=720x1280:r=30:d=1",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=1",
                "-af", "volume=0.2", "-ac", "2",
                "-shortest", "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(gen.success());
        let asset = probe_media(&tools, &src).unwrap();
        let proj = super::super::model::init_project_from_media_list(
            Some("WatermarkE2E".into()),
            vec![asset],
        )
        .unwrap();

        let probe_comment = |p: &Path| -> Option<String> {
            let out = make_command(&tools.ffprobe_bin)
                .args(["-v", "quiet", "-print_format", "json", "-show_format"])
                .arg(p)
                .output()
                .unwrap();
            assert!(out.status.success());
            let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
            v["format"]["tags"]["comment"]
                .as_str()
                .map(ToString::to_string)
        };

        let mean_top_right_luma = |p: &Path| -> f64 {
            let out = make_command(&tools.ffmpeg_bin)
                .args([
                    "-v", "error", "-i",
                ])
                .arg(p)
                .args([
                    "-vf", "crop=280:90:420:10,format=gray",
                    "-frames:v", "1", "-f", "rawvideo", "pipe:1",
                ])
                .output()
                .unwrap();
            assert!(out.status.success());
            assert!(!out.stdout.is_empty());
            let sum: u64 = out.stdout.iter().map(|&b| b as u64).sum();
            sum as f64 / out.stdout.len() as f64
        };

        // Case 1: Clean member
        let clean_out = dir.path().join("case1_clean.mp4");
        let clean_basis = dir.path().join("case1_basis.mov");
        compose_with_policy(
            &tools,
            &proj,
            &clean_out,
            &clean_basis,
            &dir.path().join("w1"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: false,
                trace_id: None,
            },
        )
        .unwrap();
        let c1_comment = probe_comment(&clean_out);
        assert!(
            !c1_comment.as_deref().unwrap_or("").contains("hm-tr-"),
            "clean comment unexpected: {c1_comment:?}"
        );
        let base_luma = mean_top_right_luma(&clean_out);

        // Case 2: Free commercial (no visible watermark, no trace_id)
        let free_out = dir.path().join("case2_free.mp4");
        let free_basis = dir.path().join("case2_basis.mov");
        compose_with_policy(
            &tools,
            &proj,
            &free_out,
            &free_basis,
            &dir.path().join("w2"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: None,
            },
        )
        .unwrap();
        let c2_comment = probe_comment(&free_out);
        assert!(
            !c2_comment.as_deref().unwrap_or("").contains("hm-tr-"),
            "free comment unexpected: {c2_comment:?}"
        );
        let free_luma = mean_top_right_luma(&free_out);
        assert!(
            (free_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on free export: free_luma={free_luma:.2} base_luma={base_luma:.2}"
        );

        // Case 3: Tainted render.mp4 (no visible watermark, trace_id preserved)
        let taint_out = dir.path().join("case3_tainted.mp4");
        let taint_basis = dir.path().join("case3_basis.mov");
        let tid_render = "hm-tr-a1b2c3d4e5f60708";
        compose_with_policy(
            &tools,
            &proj,
            &taint_out,
            &taint_basis,
            &dir.path().join("w3"),
            -16.0,
            true,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: Some(tid_render.into()),
            },
        )
        .unwrap();
        assert_eq!(probe_comment(&taint_out).as_deref(), Some(tid_render));
        let taint_luma = mean_top_right_luma(&taint_out);
        assert!(
            (taint_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on tainted render.mp4: taint_luma={taint_luma:.2} base_luma={base_luma:.2}"
        );

        // Case 4: Tainted post_finish Stage 5 (no visible watermark, trace_id preserved)
        let pf_out = dir.path().join("case4_post_finish.mp4");
        let tid_pf = "hm-tr-8877665544332211";
        burn_text_layers_with_policy(
            &tools,
            &proj,
            &clean_out,
            &pf_out,
            &dir.path().join("w4"),
            30.0,
            None,
            super::super::entitlement::ExportSecurityPolicy {
                add_trial_watermark: true,
                trace_id: Some(tid_pf.into()),
            },
        )
        .unwrap();
        assert_eq!(probe_comment(&pf_out).as_deref(), Some(tid_pf));
        let pf_luma = mean_top_right_luma(&pf_out);
        assert!(
            (pf_luma - base_luma).abs() < 1.5,
            "expected NO visible trial watermark on post_finish burn: pf_luma={pf_luma:.2} base_luma={base_luma:.2}"
        );
        println!(
            "[E2E-PASS] luma base={base_luma:.2} free={free_luma:.2} taint_render={taint_luma:.2} taint_post_finish={pf_luma:.2}"
        );
    }

    #[test]
    fn cinematic_time_jump_overlay_uses_vertical_scene_plaque() {
        let tj = super::super::model::TimeJumpInsert {
            insert_id: "tj_cine".into(),
            after_clip_id: "c1".into(),
            mode: "cinematic_title_card".into(),
            black_duration_ms: 2960,
            card_duration_ms: 2960,
            time_text: "三年前 · 冬夜".into(),
            location_text: "镇北王府密室".into(),
            dedupe_scene_card: true,
        };
        let ov = build_time_jump_overlay(&tj, 1000, 3960).unwrap();
        assert_eq!(ov.anchor, super::super::model::NineGridAnchor::MiddleLeft);
        assert_eq!(ov.text, "镇北王府密室");
        let design = ov.design.as_ref().unwrap();
        assert_eq!(design.theme_overrides.orientation.as_deref(), Some("vertical"));
        assert_eq!(design.fields.get("time_label").map(String::as_str), Some("三年前 · 冬夜"));
        let frame = Frame {
            width: 1280,
            height: 720,
            platform_safe_zone: "standard".into(),
            packaging: Default::default(),
        };
        let layer = artwork::card(&frame, &ov, false).unwrap();
        assert!(layer.image.height > layer.image.width);
    }

    #[test]
    fn two_pass_loudnorm_filter_uses_linear_tp_28_and_skips_silence() {
        let missing = build_two_pass_loudnorm_filter(-16.0, None);
        assert_eq!(missing, "alimiter=limit=0.95:level=0:latency=1");
        let silent = build_two_pass_loudnorm_filter(
            -16.0,
            Some(LoudnormStats {
                input_i: -70.0,
                input_tp: -60.0,
                input_lra: 0.0,
                input_thresh: -70.0,
                target_offset: 0.0,
            }),
        );
        assert_eq!(silent, "acopy");

        let stats = LoudnormStats {
            input_i: -18.5,
            input_tp: -2.1,
            input_lra: 7.4,
            input_thresh: -29.0,
            target_offset: 0.4,
        };
        let f = build_two_pass_loudnorm_filter(-16.0, Some(stats));
        assert_eq!(f, "volume=2.50dB");
        let clamped_hi = build_two_pass_loudnorm_filter(
            -12.0,
            Some(LoudnormStats {
                input_i: -40.0,
                ..stats
            }),
        );
        assert_eq!(clamped_hi, "volume=18.00dB");
        let clamped_lo = build_two_pass_loudnorm_filter(
            -24.0,
            Some(LoudnormStats {
                input_i: -2.0,
                ..stats
            }),
        );
        assert_eq!(clamped_lo, "volume=-18.00dB");

        let parsed = parse_loudnorm_stats(
            r#"[Parsed_loudnorm] {"input_i":"-18.50","input_tp":"-2.10","input_lra":"7.40","input_thresh":"-29.00","target_offset":"0.40"}"#,
        )
        .unwrap();
        assert_eq!(parsed.input_i, -18.5);
        assert!(parse_loudnorm_stats(r#"{"input_i":"-inf","input_tp":"-inf","input_lra":"0","input_thresh":"-70","target_offset":"0"}"#).is_none());
    }

    #[test]
    fn clip_audio_declick_only_applies_at_cuts_or_seams() {
        let asset_a = super::super::model::MediaAsset {
            media_id: "a".into(),
            path: "a.mp4".into(),
            duration_ms: 4000,
            width: 854,
            height: 480,
            fps: 24.0,
            has_audio: true,
            size_bytes: 1,
            sha256_prefix: "x".into(),
            source_clock: None,
            preview: None,
        };
        let p_single = super::super::model::init_project_from_media(None, asset_a.clone());
        let f_single =
            build_clip_audio_timing_with_declick(&p_single.tracks[0].clips, 0, &asset_a);
        assert!(!f_single.contains("afade="), "single uncut clip should not fade: {f_single}");

        let mut p_cut = p_single.clone();
        p_cut.tracks[0].clips[0].source_in_ms = 500;
        p_cut.tracks[0].clips[0].duration_ms = 2000;
        let f_cut = build_clip_audio_timing_with_declick(&p_cut.tracks[0].clips, 0, &asset_a);
        assert!(f_cut.contains("afade=t=in:st=0:d=0.010"), "{f_cut}");
        assert!(f_cut.contains("afade=t=out:st=1.990:d=0.010"), "{f_cut}");

        let p_multi =
            super::super::model::init_project_from_media_list(None, vec![asset_a.clone(), asset_a.clone()])
                .unwrap();
        let f_first = build_clip_audio_timing_with_declick(&p_multi.tracks[0].clips, 0, &asset_a);
        let f_second = build_clip_audio_timing_with_declick(&p_multi.tracks[0].clips, 1, &asset_a);
        assert!(!f_first.contains("afade=t=in"));
        assert!(f_first.contains("afade=t=out:st=3.990:d=0.010"));
        assert!(f_second.contains("afade=t=in:st=0:d=0.010"));
        assert!(!f_second.contains("afade=t=out"));
    }

    #[test]
    fn post_loudnorm_tp_ceiling_caps_aac_true_peak_below_zero_dbtp() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let src_wav = dir.path().join("hot_transients.wav");
        let out_m4a = dir.path().join("limited.m4a");
        // 生成含高频强瞬态脉冲（易在 192k->48k 降采样和 AAC MDCT 处发生采样间过冲）的 2s 48kHz 立体声 WAV。
        {
            let sr = 48_000u32;
            let n = sr as usize * 2;
            let data_len = (n * 4) as u32;
            let mut buf = Vec::with_capacity(44 + data_len as usize);
            buf.extend_from_slice(b"RIFF");
            buf.extend_from_slice(&(36 + data_len).to_le_bytes());
            buf.extend_from_slice(b"WAVEfmt ");
            buf.extend_from_slice(&16u32.to_le_bytes());
            buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
            buf.extend_from_slice(&2u16.to_le_bytes()); // stereo
            buf.extend_from_slice(&sr.to_le_bytes());
            buf.extend_from_slice(&(sr * 4).to_le_bytes());
            buf.extend_from_slice(&4u16.to_le_bytes());
            buf.extend_from_slice(&16u16.to_le_bytes());
            buf.extend_from_slice(b"data");
            buf.extend_from_slice(&data_len.to_le_bytes());
            for i in 0..n {
                let t = i as f64 / sr as f64;
                let base = 0.25 * (2.0 * std::f64::consts::PI * 220.0 * t).sin()
                    + 0.18 * (2.0 * std::f64::consts::PI * 1100.0 * t).sin();
                let burst = if (i % 6000) < 24 {
                    0.99 * (2.0 * std::f64::consts::PI * 6000.0 * t).sin()
                } else {
                    0.0
                };
                let s = ((base + burst).clamp(-1.0, 1.0) * 32767.0).round() as i16;
                buf.extend_from_slice(&s.to_le_bytes());
                buf.extend_from_slice(&s.to_le_bytes());
            }
            fs::write(&src_wav, buf).unwrap();
        }
        let pass1 = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-loglevel", "info", "-i"])
            .arg(&src_wav)
            .args(["-af", "loudnorm=I=-16.0:TP=-1.5:LRA=11:print_format=json", "-f", "null", "-"])
            .output()
            .unwrap();
        assert!(pass1.status.success());
        let stats = parse_loudnorm_stats(&String::from_utf8_lossy(&pass1.stderr));
        let af = format!(
            "{},{}",
            build_two_pass_loudnorm_filter(-16.0, stats),
            build_post_loudnorm_tp_ceiling_filter()
        );
        let enc = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-v", "error", "-y", "-i"])
            .arg(&src_wav)
            .args(["-af", &af, "-c:a", "aac", "-b:a", "192k"])
            .arg(&out_m4a)
            .output()
            .unwrap();
        assert!(enc.status.success(), "aac encode failed: {}", String::from_utf8_lossy(&enc.stderr));

        let meas = super::super::ffmpeg::make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-loglevel", "info", "-i"])
            .arg(&out_m4a)
            .args(["-af", "loudnorm=I=-16.0:TP=-1.5:LRA=11:print_format=json", "-f", "null", "-"])
            .output()
            .unwrap();
        assert!(meas.status.success());
        let out_stats = parse_loudnorm_stats(&String::from_utf8_lossy(&meas.stderr))
            .expect("expected valid loudnorm stats on limited m4a");
        assert!(
            out_stats.input_tp <= -0.5,
            "expected post-AAC true peak <= -0.5 dBTP, got {:.2} dBTP",
            out_stats.input_tp
        );
        let dur_out = super::super::ffmpeg::make_command(&tools.ffprobe_bin)
            .args([
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
            ])
            .arg(&out_m4a)
            .output()
            .unwrap();
        assert!(dur_out.status.success());
        let dur_ms = (String::from_utf8_lossy(&dur_out.stdout)
            .trim()
            .parse::<f64>()
            .expect("valid ffprobe duration")
            * 1000.0)
            .round() as u64;
        assert!(
            dur_ms.abs_diff(2000) <= 60,
            "expected duration ~2000ms, got {dur_ms}ms"
        );
    }

    #[test]
    fn smooth_duck_filter_applies_orig_vol_once_across_multiple_chunks() {
        let spans: Vec<(u64, u64)> = (0..18).map(|i| (i * 2000, i * 2000 + 800)).collect();
        let f = build_smooth_duck_filter(&spans, 0.6, 0.25);
        assert_eq!(f.matches(",volume=0.6000").count(), 1, "orig_vol must apply once: {f}");
        assert_eq!(
            f.matches(",volume='1-(0.7500)*min(1,").count(),
            3,
            "expected 3 unit-baseline duck chunks for 18 spans: {f}"
        );
    }

    #[test]
    fn linear_loudness_gain_preserves_dialogue_bgm_balance_with_loud_transient() {
        let Ok(tools) = super::super::ffmpeg::resolve_ffmpeg_tools() else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("transient_mix.wav");
        let sr = 48_000u32;
        let dur_s = 6usize;
        let n = sr as usize * dur_s;
        let data_len = (n * 4) as u32;
        let mut buf = Vec::with_capacity(44 + data_len as usize);
        buf.extend_from_slice(b"RIFF");
        buf.extend_from_slice(&(36 + data_len).to_le_bytes());
        buf.extend_from_slice(b"WAVEfmt ");
        buf.extend_from_slice(&16u32.to_le_bytes());
        buf.extend_from_slice(&1u16.to_le_bytes());
        buf.extend_from_slice(&2u16.to_le_bytes());
        buf.extend_from_slice(&sr.to_le_bytes());
        buf.extend_from_slice(&(sr * 4).to_le_bytes());
        buf.extend_from_slice(&4u16.to_le_bytes());
        buf.extend_from_slice(&16u16.to_le_bytes());
        buf.extend_from_slice(b"data");
        buf.extend_from_slice(&data_len.to_le_bytes());
        // 0..3s dialogue level (~0.18), 3..6s quiet BGM (~0.05), one 20ms -0.5dBFS transient at 1.5s
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let amp = if i >= 72_000 && i < 72_960 {
                0.94
            } else if i < 3 * sr as usize {
                0.18
            } else {
                0.05
            };
            let s = (amp * (2.0 * std::f64::consts::PI * 440.0 * t).sin() * 32767.0)
                .clamp(-32767.0, 32767.0) as i16;
            buf.extend_from_slice(&s.to_le_bytes());
            buf.extend_from_slice(&s.to_le_bytes());
        }
        fs::write(&wav, buf).unwrap();

        let pass1 = make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-loglevel", "info", "-i"])
            .arg(&wav)
            .args(["-af", "loudnorm=I=-16.0:TP=-1.5:LRA=11:print_format=json", "-f", "null", "-"])
            .output()
            .unwrap();
        let stats = parse_loudnorm_stats(&String::from_utf8_lossy(&pass1.stderr));
        let af = format!(
            "{},{}",
            build_two_pass_loudnorm_filter(-16.0, stats),
            build_post_loudnorm_tp_ceiling_filter()
        );
        let raw_in = make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-v", "error", "-i"])
            .arg(&wav)
            .args(["-f", "s16le", "-ac", "2", "-ar", "48000", "pipe:1"])
            .output()
            .unwrap();
        let raw_out = make_command(&tools.ffmpeg_bin)
            .args(["-hide_banner", "-v", "error", "-i"])
            .arg(&wav)
            .args(["-af", &af, "-f", "s16le", "-ac", "2", "-ar", "48000", "pipe:1"])
            .output()
            .unwrap();
        assert!(raw_out.status.success());

        let rms_db = |bytes: &[u8], s_sec: usize, e_sec: usize| -> f64 {
            let vals: Vec<i16> = bytes
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]))
                .collect();
            let lo = s_sec * sr as usize * 2;
            let hi = (e_sec * sr as usize * 2).min(vals.len());
            let sum_sq: f64 = vals[lo..hi]
                .iter()
                .map(|&v| {
                    let x = v as f64 / 32768.0;
                    x * x
                })
                .sum();
            20.0 * (sum_sq / (hi - lo).max(1) as f64).sqrt().max(1e-9).log10()
        };
        let in_sep = rms_db(&raw_in.stdout, 0, 1) - rms_db(&raw_in.stdout, 4, 5);
        let out_sep = rms_db(&raw_out.stdout, 0, 1) - rms_db(&raw_out.stdout, 4, 5);
        assert!(
            (out_sep - in_sep).abs() <= 0.3,
            "linear gain must preserve dialogue/BGM separation: in={in_sep:.2}dB out={out_sep:.2}dB"
        );
    }
}
