//! 只有工作台核准的一次性前台请求能到达此处。会话在一次分析结束后释放。
//! 未经设备/标注集校准，输出仅供复核，不自动驱动剪点与锚点。
use super::{
    ffmpeg::{make_command, resolve_ffmpeg_tools},
    hard_sub_detect as boxes,
    media_index::required,
    model::*,
    model_hub::Approval,
    regression::small_output,
    speech_timing, words, workspace as ws,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::Instant,
};
use tract_onnx::prelude::*;
type Result<T> = std::result::Result<T, EditorError>;
fn unsupported() -> EditorError {
    EditorError::new(
        "MODEL_RUNTIME_UNVERIFIED",
        422,
        "当前运行时无法验证此资源的输入、算子或输出。请保留原字幕或人工标注，不自动改用其他模型",
    )
}
fn limits(args: &Value) -> Result<(u64, u64)> {
    let a = args["start_ms"].as_u64().ok_or_else(ws::conflict)?;
    let b = args["end_ms"].as_u64().ok_or_else(ws::conflict)?;
    if b <= a || b - a > 30000 {
        return Err(EditorError::invalid_input("请选择不超过 30 秒的源片区间"));
    }
    Ok((a, b))
}
// 在已获准的任务中采样当前进程驻留内存。只报告采样峰值，无法读取时记为缺测。
#[cfg(target_os = "macos")]
fn rss_bytes() -> Option<u64> {
    let out = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &std::process::id().to_string()])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    std::str::from_utf8(&out.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(1024)
}
#[cfg(windows)]
fn rss_bytes() -> Option<u64> {
    #[repr(C)]
    struct Counters {
        len: u32,
        faults: u32,
        peak: usize,
        current: usize,
        rest: [usize; 6],
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut std::ffi::c_void;
    }
    #[link(name = "psapi")]
    extern "system" {
        fn GetProcessMemoryInfo(
            handle: *mut std::ffi::c_void,
            counters: *mut Counters,
            size: u32,
        ) -> i32;
    }
    let len = std::mem::size_of::<Counters>() as u32;
    let mut c = Counters {
        len,
        faults: 0,
        peak: 0,
        current: 0,
        rest: [0; 6],
    };
    // SAFETY: PROCESS_MEMORY_COUNTERS 的 C 布局。当前进程的伪句柄无需关闭。
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut c, len) };
    (ok != 0).then_some(c.current as u64)
}
#[cfg(not(any(windows, target_os = "macos")))]
fn rss_bytes() -> Option<u64> {
    None
}

fn measured<T>(task: impl FnOnce() -> Result<T>) -> Result<(T, Option<u64>)> {
    std::thread::scope(|scope| {
        let (tx, rx) = std::sync::mpsc::channel::<()>();
        let sampler = std::thread::Builder::new()
            .name("hm-analysis-rss".into())
            .spawn_scoped(scope, move || {
                let mut peak = None;
                loop {
                    peak = peak.max(rss_bytes());
                    if !matches!(
                        rx.recv_timeout(std::time::Duration::from_millis(250)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    ) {
                        return peak;
                    }
                }
            })
            .map_err(ws::io_error)?;
        let result = task();
        drop(tx);
        let peak = sampler
            .join()
            .map_err(|_| EditorError::io_error("无法完成资源采样"))?;
        Ok((result?, peak))
    })
}

pub(crate) fn run(p: &mut ProjectFile, args: &Value, approval: &Approval) -> Result<Value> {
    let (a, b) = limits(args)?;
    let method = required(args, "operation")?;
    let media = required(args, "media_id")?;
    let (version, duration, file, stream) = words::source(p, media)?;
    let (first, stop) = words::source_window(p, media, args, duration)?;
    if version != required(args, "source_version")? || a < first || b > stop {
        return Err(ws::conflict());
    }
    let started = Instant::now();
    let (mut data, peak) = measured(|| {
        super::model_hub::with_session(approval, args, |folder, permit| {
            let backend = permit.identity();
            let result = if method == "layout.detect" {
                let clip_id = required(args, "clip_id")?;
                let clip = p
                    .primary_video_track()
                    .and_then(|t| {
                        t.clips
                            .iter()
                            .find(|c| c.clip_id == clip_id && c.media_id == media)
                    })
                    .ok_or_else(ws::conflict)?;
                if a < clip.source_in_ms
                    || b > clip.source_in_ms.saturating_add(clip.source_used_ms())
                {
                    return Err(ws::conflict());
                }
                let frames = detect(p, clip, folder, &file, a, b, permit)?;
                boxes::record(p, clip_id, frames, 200, &backend, (a, b))?
            } else {
                let script = if method == "speech.align" {
                    Some(required(args, "text")?)
                } else {
                    None
                };
                let (words, diagnostics) = recognize(folder, &file, a, b, script, permit)?;
                let transcript = words::Transcript {
                    media_id: media.into(),
                    source_version: version.clone(),
                    stream,
                    revision: uuid::Uuid::new_v4().to_string(),
                    timing_source: if script.is_some() {
                        "forced_aligned"
                    } else {
                        "model_native"
                    }
                    .into(),
                    backend,
                    unit: "ms".into(),
                    words,
                    confirmed: false,
                    diagnostics,
                };
                words::save_transcript(p, transcript, duration, false)?
            };
            if words::source(p, media)?.0 != version {
                return Err(ws::conflict());
            }
            Ok(result)
        })
    })?;
    data["backend"] = json!(approval.identity());
    data["sampled_process_peak_rss_bytes"] = json!(peak);
    data["elapsed_ms"] = json!(started.elapsed().as_millis());
    data["device"] = json!([std::env::consts::OS, std::env::consts::ARCH, "cpu"]);
    data["runtime"] = json!("tract-onnx");
    data["calibrated"] = json!(false);
    if let Some(id) = data["transcript_revision"].as_str() {
        if let Some(t) = p
            .workspace
            .guidance
            .transcripts
            .iter_mut()
            .find(|t| t.revision == id)
        {
            t.diagnostics["measurement"] = json!({"device":data["device"],"runtime":data["runtime"],"backend":data["backend"],
                "sampled_process_peak_rss_bytes":peak,"elapsed_ms":data["elapsed_ms"]});
        }
    }
    Ok(data)
}
fn recognize(
    folder: &Path,
    file: &str,
    a: u64,
    b: u64,
    script: Option<&str>,
    permit: &Approval,
) -> Result<(Vec<words::Word>, Value)> {
    let tools = resolve_ffmpeg_tools()?;
    let mut cmd = make_command(&tools.ffmpeg_bin);
    cmd.args([
        "-v",
        "error",
        "-nostdin",
        "-xerror",
        "-ss",
        &format!("{:.3}", a as f64 / 1000.),
        "-i",
        file,
        "-t",
        &format!("{:.3}", (b - a) as f64 / 1000.),
        "-map",
        "0:a:0",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-f",
        "f32le",
        "pipe:1",
    ]);
    let bytes = small_output(cmd)?;
    let pcm: Vec<_> = bytes
        .chunks_exact(4)
        .map(|s| f32::from_le_bytes(s.try_into().unwrap()))
        .collect();
    if pcm.len() < 400 || pcm.len().abs_diff((b - a) as usize * 16) > 160 {
        return Err(EditorError::invalid_input("对白音频为空或解码覆盖不足"));
    }
    permit.check()?;
    let onnx = tract_onnx::onnx();
    let proto = onnx
        .proto_model_for_path(folder.join("model.int8.onnx"))
        .map_err(|_| unsupported())?;
    let meta: BTreeMap<_, _> = proto
        .metadata_props
        .iter()
        .map(|v| (v.key.as_str(), v.value.as_str()))
        .collect();
    let number = |key: &str| {
        meta.get(key)
            .and_then(|v| v.parse::<usize>().ok())
            .ok_or_else(unsupported)
    };
    let window = number("lfr_window_size")?;
    let shift = number("lfr_window_shift")?;
    let width = number("vocab_size")?;
    if !(1..=15).contains(&window) || !(1..=12).contains(&shift) || !(2..=64000).contains(&width) {
        return Err(unsupported());
    }
    let mut vocab = vec![String::new(); width];
    let text = fs::read_to_string(folder.join("tokens.txt")).map_err(ws::io_error)?;
    for line in text.lines() {
        let (sym, index) = line
            .trim_end()
            .rsplit_once(char::is_whitespace)
            .ok_or_else(unsupported)?;
        let index: usize = index.parse().map_err(|_| unsupported())?;
        let slot = vocab.get_mut(index).ok_or_else(unsupported)?;
        if !slot.is_empty() {
            return Err(unsupported());
        }
        *slot = sym.to_owned();
    }
    let target = script
        .map(|s| speech_timing::tokenize(s, &vocab))
        .transpose()?;
    let cmvn = |key: &str| -> Result<Vec<f32>> {
        let out: Vec<_> = meta
            .get(key)
            .ok_or_else(unsupported)?
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|s| !s.is_empty())
            .map(|v| v.parse::<f32>().map_err(|_| unsupported()))
            .collect::<Result<_>>()?;
        if out.len() != 80 * window || out.iter().any(|v| !v.is_finite()) {
            return Err(unsupported());
        }
        Ok(out)
    };
    let mel = features(&pcm, number("normalize_samples")? == 1)?;
    let neg = cmvn("neg_mean")?;
    let inv = cmvn("inv_stddev")?;
    let dim = window * 80;
    let count = mel.len().div_ceil(shift);
    if count * width > 24_000_000 {
        return Err(unsupported());
    }
    let mut input = Vec::with_capacity(count * dim);
    for i in 0..count {
        for j in 0..window {
            let row = &mel[(i * shift + j)
                .saturating_sub((window - 1) / 2)
                .min(mel.len() - 1)];
            for k in 0..80 {
                let index = j * 80 + k;
                input.push((row[k] + neg[index]) * inv[index]);
            }
        }
    }
    let lang = number("lang_auto")? as i32;
    let norm = number("without_itn")? as i32;
    permit.check()?;
    let mut model = onnx
        .model_for_proto_model(&proto)
        .map_err(|_| unsupported())?;
    drop(proto);
    model = model
        .with_input_fact(0, f32::fact([1, count, dim]).into())
        .map_err(|_| unsupported())?;
    for i in 1..4 {
        model = model
            .with_input_fact(i, i32::fact([1usize]).into())
            .map_err(|_| unsupported())?;
    }
    let graph = model
        .into_optimized()
        .and_then(|m| m.into_runnable())
        .map_err(|_| unsupported())?;
    let feat = Tensor::from_shape(&[1, count, dim], &input).map_err(|_| unsupported())?;
    let integer = |x: i32| Tensor::from_shape(&[1], &[x]).map_err(|_| unsupported());
    permit.check()?;
    let output = graph
        .run(tvec!(
            feat.into(),
            integer(count as i32)?.into(),
            integer(lang)?.into(),
            integer(norm)?.into()
        ))
        .map_err(|_| unsupported())?;
    let logits = output
        .first()
        .ok_or_else(unsupported)?
        .to_plain_array_view::<f32>()
        .map_err(|_| unsupported())?;
    if logits.shape() != [1, count + 4, width] {
        return Err(unsupported());
    }
    let scores = logits.as_slice().ok_or_else(unsupported)?;
    let (words, mut report) = speech_timing::decode(
        &scores[4 * width..],
        &vocab,
        target.as_deref(),
        a,
        b,
        shift as u64 * 10,
    )?;
    report["input_samples"] = json!(pcm.len());
    report["input_shape"] = json!([1, count, dim]);
    report["script"] = json!(script);
    report["coverage"] = json!([a, b]);
    Ok((words, report))
}
/// 单声道 16k，25 ms 窗、10 ms 步长。分帧后去直流、预加重和加窗，计算 80 维对数梅尔能量。
fn features(pcm: &[f32], normalized: bool) -> Result<Vec<[f32; 80]>> {
    use rustfft::{num_complex::Complex, FftPlanner};
    if pcm.iter().any(|v| !v.is_finite()) {
        return Err(unsupported());
    }
    let fft = FftPlanner::new().plan_fft_forward(512);
    let mut x = [Complex::<f32>::default(); 512];
    let mel = |hz: f32| 1127. * (1. + hz / 700.).ln();
    let low = mel(20.);
    let step = (mel(8000.) - low) / 81.;
    let bins: Vec<_> = (0..80)
        .map(|i| {
            (0..256)
                .filter_map(|j| {
                    let t = (mel(j as f32 * 16000. / 512.) - low) / step;
                    let weight = 1. - (t - 1. - i as f32).abs();
                    (weight > 0.).then_some((j, weight))
                })
                .collect::<Vec<_>>()
        })
        .collect();
    let mut frames = vec![];
    for block in pcm.windows(400).step_by(160) {
        x.fill(Complex::default());
        let mean = block.iter().sum::<f32>() / 400.;
        for i in 0..400 {
            let gain = if normalized { 1. } else { 32768. };
            let window = 0.54 - 0.46 * (std::f32::consts::TAU * i as f32 / 399.).cos();
            x[i].re =
                ((block[i] - mean) - 0.97 * (block[i.saturating_sub(1)] - mean)) * window * gain;
        }
        fft.process(&mut x);
        let mut features = [0.; 80];
        for (i, bin) in bins.iter().enumerate() {
            features[i] = bin
                .iter()
                .map(|(j, w)| x[*j].norm_sqr() * w)
                .sum::<f32>()
                .max(f32::EPSILON)
                .ln();
        }
        frames.push(features)
    }
    if frames.is_empty() {
        return Err(unsupported());
    }
    Ok(frames)
}

fn detect(
    p: &ProjectFile,
    c: &TrackClip,
    folder: &Path,
    file: &str,
    a: u64,
    b: u64,
    permit: &Approval,
) -> Result<Vec<boxes::Sample>> {
    let tools = resolve_ffmpeg_tools()?;
    let scale = 640. / (p.width.max(p.height).max(1) as f64);
    let dim = |d: u32| ((d as f64 * scale / 32.).round() as usize).clamp(1, 20) * 32;
    let (w, h) = (dim(p.width), dim(p.height));
    let mut times: BTreeSet<u64> = (a..b).step_by(200).collect();
    let edges = p
        .subtitles
        .iter()
        .flat_map(|s| [s.start_ms, s.end_ms])
        .chain(p.last_analysis.iter().flat_map(|analysis| {
            analysis
                .shots
                .iter()
                .flat_map(|s| [s.start_ms, s.mid_ms, s.end_ms])
        }));
    for t in edges {
        if t >= c.start_ms && t < c.end_ms() {
            let ms = c.source_in_ms + ((t - c.start_ms) as f64 * c.speed).round() as u64;
            if (a..b).contains(&ms) {
                times.insert(ms);
            }
        }
    }
    if times.len() > 240 {
        return Err(EditorError::invalid_input("字幕变化密集，请拆分检测区间"));
    }
    permit.check()?;
    let graph = tract_onnx::onnx()
        .model_for_path(folder.join("ch_PP-OCRv4_det_infer.onnx"))
        .and_then(|m| m.with_input_fact(0, f32::fact([1, 3, h, w]).into()))
        .and_then(|m| m.into_optimized())
        .and_then(|m| m.into_runnable())
        .map_err(|_| unsupported())?;
    let mut out = vec![];
    // 先在成片画布内等比缩放、补边，再整体缩到网络输入尺寸。避免按 32 对齐产生额外黑边。
    let frame = super::styles::Frame::from(p);
    frame.validate()?;
    let vf=format!("null{},scale={cw}:{ch}:force_original_aspect_ratio=decrease,pad={cw}:{ch}:(ow-iw)/2:(oh-ih)/2,setsar=1,scale={w}:{h},format=bgr24",
        super::render::clip_transform_filter(c),cw=frame.width,ch=frame.height);
    for ms in times {
        permit.check()?;
        let mut cmd = make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-v",
            "error",
            "-nostdin",
            "-ss",
            &format!("{:.3}", ms as f64 / 1000.),
            "-t",
            &format!("{:.3}", (b - ms) as f64 / 1000.),
            "-i",
            file,
            "-frames:v",
            "1",
            "-an",
            "-vf",
            &vf,
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let frame = small_output(cmd)?;
        if frame.len() != 3 * h * w {
            return Err(EditorError::invalid_input("采样帧缺失，不确认文字框覆盖"));
        }
        let mut data = vec![0f32; frame.len()];
        for (i, bgr) in frame.chunks_exact(3).enumerate() {
            for k in 0..3 {
                data[k * w * h + i] =
                    (bgr[k] as f32 / 255. - [0.485, 0.456, 0.406][k]) / [0.229, 0.224, 0.225][k];
            }
        }
        let input = Tensor::from_shape(&[1, 3, h, w], &data).map_err(|_| unsupported())?;
        permit.check()?;
        let output = graph.run(tvec!(input.into())).map_err(|_| unsupported())?;
        let map = output
            .first()
            .ok_or_else(unsupported)?
            .to_plain_array_view::<f32>()
            .map_err(|_| unsupported())?;
        if map.shape() != [1, 1, h, w] {
            return Err(unsupported());
        }
        out.extend(components(
            map.as_slice().ok_or_else(unsupported)?,
            w,
            h,
            ms,
        )?);
        if out.len() > 4096 {
            return Err(EditorError::invalid_input("文字区域过多，请缩短检测区间"));
        }
    }
    Ok(out)
}
/// DB 概率图连通区域，仅输出坐标，不做识字。
pub(super) fn components(prob: &[f32], w: usize, h: usize, ms: u64) -> Result<Vec<boxes::Sample>> {
    if w == 0
        || h == 0
        || w.checked_mul(h) != Some(prob.len())
        || prob.iter().any(|v| !(0.0..=1.).contains(v))
    {
        return Err(unsupported());
    }
    let mut pixels: Vec<_> = prob.iter().map(|v| *v >= 0.3).collect();
    let mut result = vec![];
    for i in 0..pixels.len() {
        if !pixels[i] {
            continue;
        }
        pixels[i] = false;
        let mut todo = vec![i];
        let (mut l, mut r, mut t, mut b) = (w, 0, h, 0);
        let (mut sum, mut count) = (0., 0);
        while let Some(j) = todo.pop() {
            let (x, y) = (j % w, j / w);
            l = l.min(x);
            r = r.max(x + 1);
            t = t.min(y);
            b = b.max(y + 1);
            sum += prob[j];
            count += 1;
            for yy in y.saturating_sub(1)..=(y + 1).min(h - 1) {
                for xx in x.saturating_sub(1)..=(x + 1).min(w - 1) {
                    let k = yy * w + xx;
                    if pixels[k] {
                        pixels[k] = false;
                        todo.push(k)
                    }
                }
            }
        }
        if count < 6 || sum < 0.5 * count as f32 {
            continue;
        }
        let gap = (b - t).min(r - l) / 2;
        let x = l.saturating_sub(gap) * 10000 / w;
        let y = t.saturating_sub(gap) * 10000 / h;
        result.push(boxes::Sample {
            at_ms: ms,
            face: false,
            rect: super::review::Rect {
                x: x as u16,
                y: y as u16,
                w: (((r + gap).min(w) * 10000).div_ceil(w) - x) as u16,
                h: (((b + gap).min(h) * 10000).div_ceil(h) - y) as u16,
            },
        });
    }
    Ok(result)
}
