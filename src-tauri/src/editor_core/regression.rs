//! 返修前后对照只读两个独立文件。视频逐帧，音频按采样窗口，解码异常单列覆盖缺口。
use super::{
    ffmpeg::{make_command, FfmpegTools},
    media_index::required,
    model::*,
    review, workspace as ws,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver},
    time::Duration,
};

type Result<T> = std::result::Result<T, EditorError>;
fn error(s: &str) -> EditorError {
    EditorError::invalid_input(s)
}
fn small(mut cmd: Command, log: bool) -> Result<Vec<u8>> {
    let mut f = tempfile::tempfile().map_err(ws::io_error)?;
    cmd.stdout(Stdio::null()).stderr(Stdio::null());
    let pipe = Stdio::from(f.try_clone().map_err(ws::io_error)?);
    if log {
        cmd.stderr(pipe);
    } else {
        cmd.stdout(pipe);
    }
    let mut child = cmd.spawn().map_err(ws::io_error)?;
    let start = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(ws::io_error)? {
            if !status.success() {
                return Err(error("媒体解码未完成，请核对源文件"));
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(45)
            || f.metadata().map_err(ws::io_error)?.len() > 16 * 1024 * 1024
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error("解码超时或数据超出预算"));
        }
        std::thread::sleep(Duration::from_millis(20))
    }
    f.seek(SeekFrom::Start(0)).map_err(ws::io_error)?;
    let mut data = vec![];
    f.take(16 * 1024 * 1024 + 1)
        .read_to_end(&mut data)
        .map_err(ws::io_error)?;
    if data.len() > 16 * 1024 * 1024 {
        return Err(error("输出超出预算"));
    }
    Ok(data)
}
pub(super) fn small_output(cmd: Command) -> Result<Vec<u8>> {
    small(cmd, false)
}
pub(super) fn inspect_log(cmd: Command) -> Result<String> {
    Ok(String::from_utf8_lossy(&small(cmd, true)?).into_owned())
}

struct Decoder {
    child: Child,
    rx: Receiver<std::io::Result<Vec<u8>>>,
}
impl Decoder {
    fn open(mut command: Command, bytes: usize) -> Result<Self> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(ws::io_error)?;
        let mut stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::sync_channel(2);
        std::thread::spawn(move || loop {
            let mut frame = vec![0; bytes];
            let mut n = 0;
            while n < bytes {
                match stdout.read(&mut frame[n..]) {
                    Ok(0) => break,
                    Ok(count) => n += count,
                    Err(e) => {
                        let _ = tx.send(Err(e));
                        return;
                    }
                }
            }
            frame.truncate(n);
            if tx.send(Ok(frame)).is_err() || n == 0 {
                return;
            }
        });
        Ok(Self { child, rx })
    }
    fn next(&mut self) -> Result<Vec<u8>> {
        self.next_by(Duration::from_secs(15))
    }
    fn next_by(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let frame = self
            .rx
            .recv_timeout(timeout)
            .map_err(|_| error("解码中断或超时"))?
            .map_err(ws::io_error)?;
        if frame.is_empty() {
            for _ in 0..100 {
                if let Some(status) = self.child.try_wait().map_err(ws::io_error)? {
                    return if status.success() {
                        Ok(frame)
                    } else {
                        Err(error("解码流提前中断"))
                    };
                }
                std::thread::sleep(Duration::from_millis(10))
            }
            return Err(error("解码收尾超时"));
        }
        Ok(frame)
    }
}
impl Drop for Decoder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Expect {
    before_range: Option<[u64; 2]>,
    after_range: Option<[u64; 2]>,
    #[serde(default)]
    rects: Vec<review::Rect>,
    #[serde(default)]
    must_change: bool,
    #[serde(default)]
    reason: String,
}
/// 其他时段或其他区域的返修不能用来核销这条框选批注。
pub(super) fn covers_region(report: &Value, region: &review::Region) -> bool {
    let expect = &report["expect"];
    let Some(value) = expect
        .get("visual")
        .or_else(|| expect.get("expectChangedRanges"))
    else {
        return false;
    };
    let Ok(changes) = serde_json::from_value::<Vec<Expect>>(value.clone()) else {
        return false;
    };
    let a = &region.rect;
    // 显式零变化可用于只修声音、要求原画面保持不变的审片。
    if changes.is_empty() {
        return report["coverage"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["kind"] == "visual"
                    && row["windows"].as_u64().is_some_and(|n| n > 0)
                    && row["before_range"][0]
                        .as_u64()
                        .is_some_and(|s| s <= region.frame_ms)
                    && row["before_range"][1]
                        .as_u64()
                        .is_some_and(|e| region.frame_ms < e)
            })
        });
    }
    changes.iter().any(|change| {
        change
            .before_range
            .is_some_and(|[s, e]| s <= region.frame_ms && region.frame_ms < e)
            && (change.rects.is_empty()
                || change.rects.iter().any(|b| {
                    b.valid()
                        && a.valid()
                        && a.x < b.x + b.w
                        && b.x < a.x + a.w
                        && a.y < b.y + b.h
                        && b.y < a.y + a.h
                }))
    })
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct Mapping {
    before_range: [u64; 2],
    after_range: [u64; 2],
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AudioPair {
    track_id: String,
    before: std::path::PathBuf,
    after: std::path::PathBuf,
    changes: Vec<Expect>,
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    #[serde(default)]
    tracks: Vec<AudioPair>,
    #[serde(alias = "expectChangedRanges")]
    visual: Option<Vec<Expect>>,
    audio: Option<Vec<Expect>>,
    #[serde(default)]
    mapping: Vec<Mapping>,
}
#[derive(Default, Serialize)]
struct Report {
    status: String,
    frames_compared: u64,
    samples_compared: u64,
    coverage: Vec<Value>,
    track_reports: Vec<Value>,
    peak_audio_delta: f32,
    clipped_samples: u64,
    issues: Vec<Value>,
    gaps: Vec<String>,
    warnings: Vec<Value>,
    peak: u32,
    unverified_required: bool,
}
fn issue(r: &mut Report, kind: &str, t: u64, end: u64, rect: Option<[usize; 4]>) {
    if r.issues.len() < 128 {
        r.issues
            .push(json!({"kind":kind,"start_ms":t,"end_ms":end,"rect_px":rect}));
    }
}
fn spans(plan: &Plan, old: u64, new: u64) -> Result<Vec<Mapping>> {
    if !plan.mapping.is_empty() {
        if plan.mapping.len() > 200 {
            return Err(error("映射片段超过 200"));
        }
        return Ok(plan.mapping.clone());
    }
    let mut edits: Vec<_> = plan
        .visual
        .iter()
        .chain(plan.audio.iter())
        .flatten()
        .filter(|e| {
            e.before_range.is_none()
                || e.after_range.is_none()
                || e.before_range
                    .zip(e.after_range)
                    .is_some_and(|(a, b)| a[1] - a[0] != b[1] - b[0])
        })
        .map(|x| (x.before_range, x.after_range))
        .collect();
    edits.sort_by_key(|(a, b)| a.or(*b).unwrap()[0]);
    edits.dedup();
    let (mut x, mut y) = (0, 0);
    let mut out = vec![];
    for (a, b) in edits {
        let gap = match a {
            Some([s, _]) => s.checked_sub(x),
            None => b.unwrap()[0].checked_sub(y),
        }
        .ok_or_else(|| error("变时区间重叠，请提供明确映射"))?;
        if gap > 0 {
            out.push(Mapping {
                before_range: [x, x + gap],
                after_range: [y, y + gap],
            });
            x += gap;
            y += gap;
        }
        if let (Some(before_range), Some(after_range)) = (a, b) {
            if after_range[0] != y {
                return Err(error("新旧时间区间不连续"));
            }
            out.push(Mapping {
                before_range,
                after_range,
            });
        }
        if let Some(i) = a {
            x = i[1]
        }
        if let Some(i) = b {
            y = i[1]
        }
    }
    if x < old && y < new {
        out.push(Mapping {
            before_range: [x, old],
            after_range: [y, new],
        });
    }
    Ok(out)
}

fn validate(plan: &Plan, old: u64, new: u64) -> Result<()> {
    if plan.visual.is_none() && plan.audio.is_none() {
        return Err(error("请明确指定画面或音频对照范围"));
    }
    if plan.tracks.len() > 16 || (!plan.tracks.is_empty() && plan.audio.is_none()) {
        return Err(error("分轨对照还需声明总混检查范围"));
    }
    for es in plan.visual.iter().chain(plan.audio.iter()) {
        if es.len() > 500 {
            return Err(error("预期区间过多"));
        }
        for e in es {
            if (e.before_range.is_none() && e.after_range.is_none())
                || e.before_range.is_some_and(|[s, b]| s >= b || b > old)
                || e.after_range.is_some_and(|[s, b]| s >= b || b > new)
                || e.rects.len() > 32
                || e.rects.iter().any(|r| !r.valid())
            {
                return Err(error("预期区间或矩形超出范围"));
            }
        }
    }
    if plan.audio.iter().flatten().any(|e| !e.rects.is_empty()) {
        return Err(error("音频不能使用画面矩形"));
    }
    Ok(())
}

fn differences(
    a: &[u8],
    b: &[u8],
    w: usize,
    h: usize,
    expected: &[Expect],
    allowed: &[usize],
    seen: &mut [bool],
) -> (u32, Option<[usize; 4]>) {
    let mut tiles = [(0u64, 0u32, 0u32); 576];
    let mut peak = 0;
    for (i, (l, r)) in a.chunks_exact(3).zip(b.chunks_exact(3)).enumerate() {
        let x = i % w;
        let y = i / w;
        let diff = (0..3).map(|k| l[k].abs_diff(r[k]) as u32).max().unwrap();
        peak = peak.max(diff);
        let mut inside = false;
        for &k in allowed {
            let rects = &expected[k].rects;
            if rects.is_empty()
                || rects.iter().any(|q| {
                    x * 10000 >= q.x as usize * w
                        && x * 10000 < (q.x + q.w) as usize * w
                        && y * 10000 >= q.y as usize * h
                        && y * 10000 < (q.y + q.h) as usize * h
                })
            {
                inside = true;
                if diff > 24 {
                    seen[k] = true;
                }
            }
        }
        if !inside {
            let v = &mut tiles[y * 18 / h * 32 + x * 32 / w];
            v.0 += diff as u64;
            v.1 += 1;
            if diff > 48 {
                v.2 += 1;
            }
        }
    }
    let mut rect = [w, h, 0, 0];
    let mut changed = false;
    for (i, (sum, n, strong)) in tiles.into_iter().enumerate() {
        if n > 0 && (sum > 12 * n as u64 || strong >= 4.max(n / 40)) {
            changed = true;
            rect[0] = rect[0].min(i % 32 * w / 32);
            rect[1] = rect[1].min(i / 32 * h / 18);
            rect[2] = rect[2].max(((i % 32 + 1) * w).div_ceil(32));
            rect[3] = rect[3].max(((i / 32 + 1) * h).div_ceil(18));
        }
    }
    (peak, changed.then_some(rect))
}

const THRESHOLD_VERSION: &str = "rgb12-pcm48-v2";

fn checked_mapping(plan: &Plan, old: u64, new: u64) -> Result<Vec<Mapping>> {
    if old > 86_400_000 || new > 86_400_000 {
        return Err(error("对照片段时长超过单次预算"));
    }
    validate(plan, old, new)?;
    let mapping = spans(plan, old, new)?;
    if mapping.is_empty() {
        return Err(error("没有可比较区间"));
    }
    for side in 0..2 {
        let mut ranges: Vec<_> = mapping
            .iter()
            .map(|x| {
                if side == 0 {
                    x.before_range
                } else {
                    x.after_range
                }
            })
            .collect();
        let mut structural = std::collections::BTreeSet::new();
        for e in plan.visual.iter().chain(plan.audio.iter()).flatten() {
            if let (Some(range), None) = if side == 0 {
                (e.before_range, e.after_range)
            } else {
                (e.after_range, e.before_range)
            } {
                structural.insert(range);
            }
        }
        ranges.extend(structural);
        ranges.sort();
        let mut cursor = 0;
        for [a, b] in ranges {
            if a != cursor || b <= a || b > [old, new][side] {
                return Err(error("映射缺段、重叠或越界"));
            }
            cursor = b;
        }
        if cursor != [old, new][side] {
            return Err(error("尾部未覆盖"));
        }
    }
    // 两侧时间区间必须落在同一映射上，避免只检查新区间而把其他帧也豁免。
    for e in plan.visual.iter().chain(plan.audio.iter()).flatten() {
        let (Some([a, b]), Some([c, d])) = (e.before_range, e.after_range) else {
            continue;
        };
        for m in &mapping {
            let [old_start, old_end] = m.before_range;
            let [start, end] = m.after_range;
            let left = c.max(start);
            let right = d.min(end);
            if left >= right {
                continue;
            }
            let mapped = |t: u64| old_start + (t - start) * (old_end - old_start) / (end - start);
            if mapped(left) < a || mapped(right) > b {
                return Err(error("声明的新旧区间与时间映射不符"));
            }
        }
    }
    Ok(mapping)
}

/// 重开与签收时复算每个映射的帧数、音频窗口和采样数，不接受只有非零计数的局部检查。
pub(super) fn validate_coverage(
    report: &Value,
    old: &review::Version,
    new: &review::Version,
) -> Result<()> {
    if report["threshold_version"] != THRESHOLD_VERSION
        || report["grid"] != json!([32, 18])
        || report["status"] != "passed"
        || report["unverified_required"] != false
        || ["issues", "warnings", "gaps"]
            .iter()
            .any(|k| !report[*k].as_array().is_some_and(Vec::is_empty))
        || !(1.0..=240.).contains(&old.fps)
        || (old.fps - new.fps).abs() > 0.001
        || old.width != new.width
        || old.height != new.height
    {
        return Err(ws::conflict());
    }
    // 保存的分轨声明已剔除本地路径；它们不能替代总混对照。
    let mut expect = report["expect"].clone();
    let tracks = expect
        .as_object_mut()
        .ok_or_else(ws::conflict)?
        .remove("tracks");
    let tracks = match &tracks {
        Some(Value::Array(rows)) if rows.len() <= 16 => rows.as_slice(),
        None | Some(Value::Null) => &[],
        _ => return Err(ws::conflict()),
    };
    let checked = report["track_reports"]
        .as_array()
        .ok_or_else(ws::conflict)?;
    if tracks.len() != checked.len() {
        return Err(ws::conflict());
    }
    let plan: Plan = serde_json::from_value(expect).map_err(|_| ws::conflict())?;
    let sound = old.has_audio != Some(false) || new.has_audio != Some(false);
    if plan.visual.is_none() || sound != plan.audio.is_some() {
        return Err(ws::conflict());
    }
    let mapping = checked_mapping(&plan, old.duration_ms, new.duration_ms)?;
    let mut track_ids = std::collections::BTreeSet::new();
    for (declared, actual) in tracks.iter().zip(checked) {
        let id = ws::checked_id(required(declared, "track_id")?)?;
        let details = &actual["report"];
        if !sound
            || !track_ids.insert(id)
            || actual["track_id"] != id
            || !actual["digests"].as_array().is_some_and(|a| {
                a.len() == 2
                    && a.iter().all(|x| {
                        x.as_str().is_some_and(|s| {
                            s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
                        })
                    })
            })
            || details["status"] != "passed"
            || details["unverified_required"] != false
            || ["issues", "gaps", "warnings", "track_reports"]
                .iter()
                .any(|k| !details[*k].as_array().is_some_and(Vec::is_empty))
        {
            return Err(ws::conflict());
        }
        let changes =
            serde_json::from_value(declared["changes"].clone()).map_err(|_| ws::conflict())?;
        let sub = Plan {
            audio: Some(changes),
            mapping: mapping.clone(),
            ..Default::default()
        };
        checked_mapping(&sub, old.duration_ms, new.duration_ms)?;
        check_windows(details, &mapping, old.fps, false, true)?;
    }
    check_windows(report, &mapping, old.fps, true, sound)
}

fn check_windows(
    report: &Value,
    mapping: &[Mapping],
    fps: f64,
    visual: bool,
    sound: bool,
) -> Result<()> {
    let (num, den) = super::time_map::rate_pair(fps);
    let tick = |t| super::time_map::tick_at(t, num, den).ok_or_else(ws::conflict);
    let mut frames = 0;
    let mut samples = 0;
    let mut rows = report["coverage"]
        .as_array()
        .ok_or_else(ws::conflict)?
        .iter();
    for kind in ["visual", "audio"] {
        if (kind == "audio" && !sound) || (kind == "visual" && !visual) {
            continue;
        }
        for item in mapping {
            let [a, b] = item.after_range;
            let windows = if kind == "visual" {
                if tick(item.before_range[0])? >= tick(item.before_range[1])? {
                    return Err(ws::conflict());
                }
                let n = tick(b)?.checked_sub(tick(a)?).ok_or_else(ws::conflict)?;
                frames += n;
                n
            } else {
                samples += (b - a) * 48;
                (b - a).div_ceil(10)
            };
            let row = rows.next().ok_or_else(ws::conflict)?;
            if windows == 0
                || row["kind"] != kind
                || row["windows"] != windows
                || row["before_range"] != json!(item.before_range)
                || row["after_range"] != json!(item.after_range)
            {
                return Err(ws::conflict());
            }
        }
    }
    if rows.next().is_some()
        || report["frames_compared"] != frames
        || report["samples_compared"] != samples
    {
        return Err(ws::conflict());
    }
    Ok(())
}

fn compare_pair(
    tools: &FfmpegTools,
    paths: [&Path; 2],
    meta: [&MediaAsset; 2],
    plan: &Plan,
    r: &mut Report,
) -> Result<()> {
    let [m, n] = meta;
    let mapping=checked_mapping(plan,m.duration_ms,n.duration_ms)?;
    let fps=m.fps;
    if !(1.0..=240.).contains(&fps)
        || (fps - n.fps).abs() > 0.001
        || m.width != n.width
        || m.height != n.height
    {
        return Err(error("帧率或画布不同，无法确认逐帧对照"));
    }
    let scale = (1280. / m.width.max(m.height) as f64).min(1.);
    let (w, h) = (
        (m.width as f64 * scale).round() as usize,
        (m.height as f64 * scale).round() as usize,
    );
    if w == 0 || h == 0 {
        return Err(error("无效画布"));
    }
    for audio in [false, true] {
        let Some(expected) = (if audio { &plan.audio } else { &plan.visual }) else {
            continue;
        };
        if audio && (!m.has_audio || !n.has_audio) {
            if m.has_audio != n.has_audio {
                issue(r, "audio_stream_changed", 0, n.duration_ms, None)
            } else {
                r.gaps.push("两份文件均缺少待检音轨".into())
            }
            continue;
        }
        // 多个必改矩形独立判断，不能只移动旧区域而漏掉新位置。
        let expanded: Vec<Expect> = expected
            .iter()
            .flat_map(|e| {
                if e.must_change && e.rects.len() > 1 {
                    e.rects
                        .iter()
                        .map(|r| Expect {
                            rects: vec![r.clone()],
                            ..e.clone()
                        })
                        .collect()
                } else {
                    vec![e.clone()]
                }
            })
            .collect();
        let expected = &expanded;
        let mut seen: Vec<_> = expected
            .iter()
            .map(|e| e.before_range.is_none() || e.after_range.is_none())
            .collect();
        let (num, den) = super::time_map::rate_pair(fps);
        let tick = |ms: u64| super::time_map::tick_at(ms, num, den).unwrap_or(u64::MAX);
        let frame_ms = |frame: u64| (frame as f64 * 1000. / fps).round() as u64;
        for segment in &mapping {
            let [a, b] = segment.before_range;
            let [c, d] = segment.after_range;
            let declared = expected
                .iter()
                .any(|e| e.before_range == Some([a, b]) && e.after_range == Some([c, d]));
            if (b - a).abs_diff(d - c) > 1 && !declared && plan.mapping.is_empty() {
                issue(r, "unexpected_duration_change", c, d, None);
                r.gaps.push("时长发生未声明变化".into());
                continue;
            }
            let mut readers = Vec::new();
            for (i, [s, e]) in [[a, b], [c, d]].into_iter().enumerate() {
                let mut cmd = make_command(&tools.ffmpeg_bin);
                cmd.args(["-v", "error", "-xerror", "-nostdin", "-i"])
                    .arg(paths[i]);
                let filter = if audio {
                    let mut f = format!(
                        "aresample=48000,atrim=start_sample={}:end_sample={},asetpts=PTS-STARTPTS",
                        s * 48,
                        e * 48
                    );
                    if e - s != d - c {
                        f += &format!(",atempo={:.9}", (e - s) as f64 / (d - c) as f64);
                    }
                    f
                } else {
                    format!("trim=start_frame={}:end_frame={},setpts=PTS-STARTPTS,scale={w}:{h},format=rgb24",tick(s),tick(e))
                };
                if audio {
                    cmd.args([
                        "-vn", "-af", &filter, "-ar", "48000", "-ac", "2", "-f", "f32le", "pipe:1",
                    ]);
                } else {
                    cmd.args([
                        "-an",
                        "-vf",
                        &filter,
                        "-fps_mode",
                        "passthrough",
                        "-f",
                        "rawvideo",
                        "pipe:1",
                    ]);
                }
                readers.push(Decoder::open(cmd, if audio { 480 * 8 } else { w * h * 3 })?);
            }
            let count = if audio {
                (d - c).div_ceil(10)
            } else {
                tick(d) - tick(c)
            };
            let original = if audio { count } else { tick(b) - tick(a) };
            if count == 0 || original == 0 {
                return Err(error("对照区间没有有效帧"));
            }
            let mut old = Vec::new();
            let mut loaded = 0;
            for i in 0..count {
                let target = i * original / count;
                while loaded <= target {
                    old = readers[0].next()?;
                    loaded += 1;
                    if old.is_empty() {
                        return Err(error("旧版提前结束"));
                    }
                }
                let new = readers[1].next()?;
                let frame = tick(c) + i;
                let (time, end) = if audio {
                    let time = c + i * 10;
                    (time, d.min(time + 10))
                } else {
                    (frame_ms(frame), frame_ms(frame + 1))
                };
                let allowed: Vec<_> = expected
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| {
                        e.after_range.is_some_and(|[s, e]| {
                            if audio {
                                time < e && end > s
                            } else {
                                // 与合成层用同一次取整，1ms 的交叠不能豁免相邻整帧。
                                tick(s) <= frame && frame < tick(e)
                            }
                        })
                    })
                    .map(|(idx, _)| idx)
                    .collect();
                if audio {
                    let samples = ((end - time) * 48) as usize;
                    if samples == 0 || old.len().min(new.len()) < samples * 8 {
                        return Err(error("音频样本不完整"));
                    }
                    // 声明可以落在 10ms 窗口内部。按真实边界分割，不豁免相邻的对白采样。
                    let mut cuts = vec![time, end];
                    for k in &allowed {
                        if let Some(range) = expected[*k].after_range {
                            cuts.extend(range.into_iter().filter(|t| time < *t && *t < end));
                        }
                    }
                    cuts.sort_unstable();
                    cuts.dedup();
                    for bounds in cuts.windows(2) {
                        let (a, b) = (bounds[0], bounds[1]);
                        let begin = ((a - time) * 48 * 8) as usize;
                        let stop = ((b - time) * 48 * 8) as usize;
                        let mut diff = 0.;
                        let mut peak = 0_f32;
                        for (l, x) in old[begin..stop]
                            .chunks_exact(4)
                            .zip(new[begin..stop].chunks_exact(4))
                        {
                            let left = f32::from_le_bytes(l.try_into().unwrap());
                            let right = f32::from_le_bytes(x.try_into().unwrap());
                            if right.abs() >= 0.9999 && left.abs() < 0.9999 {
                                r.clipped_samples += 1;
                            }
                            let v = (left - right).abs();
                            if !v.is_finite() {
                                return Err(error("无效音频采样"));
                            }
                            diff += v * v;
                            peak = peak.max(v);
                        }
                        r.peak_audio_delta = r.peak_audio_delta.max(peak);
                        if diff / ((stop - begin) / 4) as f32 > 0.0001 || peak > 0.1 {
                            let mut permitted = false;
                            for &k in &allowed {
                                if expected[k]
                                    .after_range
                                    .is_some_and(|[s, e]| a >= s && b <= e)
                                {
                                    permitted = true;
                                    seen[k] = true;
                                }
                            }
                            if !permitted {
                                issue(r, "undeclared_audio_change", a, b, None)
                            }
                        }
                    }
                    r.samples_compared += samples as u64;
                } else {
                    if new.len() != w * h * 3 || old.len() != w * h * 3 {
                        return Err(error("视频帧不完整"));
                    }
                    let (peak, bad) = differences(&old, &new, w, h, expected, &allowed, &mut seen);
                    r.peak = r.peak.max(peak);
                    if let Some(rect) = bad {
                        let (width, height) = (m.width as usize, m.height as usize);
                        let original = [
                            rect[0] * width / w,
                            rect[1] * height / h,
                            (rect[2] * width).div_ceil(w),
                            (rect[3] * height).div_ceil(h),
                        ];
                        issue(r, "undeclared_visual_change", time, end, Some(original))
                    }
                    r.frames_compared += 1;
                }
            }
            while loaded < original {
                if readers[0].next()?.is_empty() {
                    return Err(error("映射尾部缺帧"));
                }
                loaded += 1;
            }
            if !readers[0].next()?.is_empty() || !readers[1].next()?.is_empty() {
                return Err(error("解码长度与映射不符"));
            }
            r.coverage.push(json!({"kind":if audio{"audio"}else{"visual"},"before_range":[a,b],"after_range":[c,d],"windows":count}));
        }
        for (i, e) in expected.iter().enumerate() {
            if !seen[i] {
                r.warnings.push(
                    json!({"kind":"declared_range_unchanged","audio":audio,"range":e.after_range}),
                );
                r.unverified_required |= e.must_change;
            }
        }
    }
    if r.clipped_samples >= 6 {
        issue(r, "new_audio_clipping", 0, n.duration_ms, None)
    }
    let mut ids = std::collections::BTreeSet::new();
    for pair in &plan.tracks {
        ws::checked_id(&pair.track_id)?;
        if !ids.insert(&pair.track_id) || pair.before == pair.after {
            return Err(error("分轨来源或轨道标识重复"));
        }
        let mut sub = Report::default();
        let checks = Plan {
            audio: Some(pair.changes.clone()),
            mapping: mapping.clone(),
            ..Default::default()
        };
        let mut left = m.clone();
        left.has_audio = true;
        let mut right = n.clone();
        right.has_audio = true;
        let mut digests = vec![];
        for f in [&pair.before, &pair.after] {
            if !f.is_file()
                || f.is_symlink()
                || !matches!(
                    f.extension().and_then(|s| s.to_str()),
                    Some("wav" | "flac" | "m4a" | "mp4" | "mkv" | "mov")
                )
            {
                return Err(error("缺少可验证的分轨音频"));
            }
            digests.push(super::delivery::fingerprint(f)?);
        }
        if let Err(e) = compare_pair(
            tools,
            [&pair.before, &pair.after],
            [&left, &right],
            &checks,
            &mut sub,
        ) {
            sub.gaps.push(e.message)
        }
        for (i, f) in [&pair.before, &pair.after].iter().enumerate() {
            if super::delivery::fingerprint(f)? != digests[i] {
                return Err(ws::conflict());
            }
        }
        if !sub.issues.is_empty() {
            r.issues
                .push(json!({"kind":"unexpected_track_change","track_id":pair.track_id}));
        }
        if !sub.gaps.is_empty() || sub.samples_compared == 0 {
            r.gaps.push(format!("{} 未完整检查", pair.track_id));
        }
        if !sub.warnings.is_empty() {
            r.warnings
                .push(json!({"kind":"track_warning","track_id":pair.track_id}));
        }
        r.unverified_required |= sub.unverified_required;
        sub.status = status(&sub).into();
        r.track_reports
            .push(json!({"track_id":pair.track_id,"digests":digests,"report":sub}));
    }
    Ok(())
}
fn status(r: &Report) -> &'static str {
    if !r.issues.is_empty() {
        "failed"
    } else if !r.gaps.is_empty() || r.frames_compared + r.samples_compared == 0 {
        "insufficient"
    } else if !r.warnings.is_empty() {
        "warning"
    } else {
        "passed"
    }
}
pub fn compare(p: &ProjectFile, path: &Path, args: &Value) -> Result<Value> {
    compare_inputs(Some((p, path)), args)
}
pub(super) fn compare_files(args: &Value) -> Result<Value> {
    compare_inputs(None, args)
}
fn compare_inputs(binding: Option<(&ProjectFile, &Path)>, args: &Value) -> Result<Value> {
    let get = |key: &str| -> Result<std::path::PathBuf> {
        let value = required(args, key)?;
        if let Some((p, path)) = binding {
            if let Ok(v) = review::version(p, value) {
                return review::movie(path, v);
            }
        }
        let file = Path::new(value);
        if !file.is_file()
            || file.is_symlink()
            || !matches!(
                file.extension()
                    .and_then(|v| v.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
                Some("mov" | "mp4" | "mkv" | "webm")
            )
        {
            return Err(error("无效的本地对照文件或版本"));
        }
        file.canonicalize().map_err(ws::io_error)
    };
    let mut report = Report::default();
    let mut evidence = vec![];
    let mut run = || -> Result<()> {
        let a = get("before")?;
        let b = get("after")?;
        if a == b {
            return Err(error("两份文件不能指向同一路径"));
        }
        let tools = super::ffmpeg::resolve_ffmpeg_tools()?;
        let ma = super::ffmpeg::probe_media(&tools, &a)?;
        let mb = super::ffmpeg::probe_media(&tools, &b)?;
        evidence.extend([ma.sha256_prefix.clone(), mb.sha256_prefix.clone()]);
        let plan: Plan = serde_json::from_value(args["expect"].clone())
            .map_err(|_| error("请分别声明画面和声音的预期变化"))?;
        compare_pair(&tools, [&a, &b], [&ma, &mb], &plan, &mut report)?;
        if super::delivery::fingerprint(&a)? != ma.sha256_prefix
            || super::delivery::fingerprint(&b)? != mb.sha256_prefix
        {
            return Err(ws::conflict());
        }
        Ok(())
    };
    if let Err(e) = run() {
        report.gaps.push(e.message);
    }
    report.status = status(&report).into();
    let mut value = json!(report);
    value["digests"] = json!(evidence);
    value["grid"] = json!([32, 18]);
    value["threshold_version"] = json!(THRESHOLD_VERSION);
    value["expect"] = args["expect"].clone();
    let Some((p, path)) = binding else {
        return Ok(value);
    };
    value["revision"] = json!(p.revision);
    if ["before", "after"].iter().all(|k| {
        args[k]
            .as_str()
            .is_some_and(|id| review::version(p, id).is_ok())
    }) {
        value["before"] = args["before"].clone();
        value["after"] = args["after"].clone();
        let dir = ws::root(path).join("comparisons");
        ws::dir(&dir)?;
        // 比较记录随工程保存，只保留音轨标识、预期与内容摘要。
        if let Some(tracks) = value["expect"]["tracks"].as_array_mut() {
            for pair in tracks {
                if let Some(fields) = pair.as_object_mut() {
                    fields.remove("before");
                    fields.remove("after");
                }
            }
        }
        let id = ws::digest(&value)?;
        value["comparison_id"] = json!(id);
        let record = dir.join(format!("{id}.json"));
        if record.is_symlink() {return Err(ws::conflict())}
        // 记录按内容寻址；同一检查重新完成后可以修复损坏的缓存。
        if ws::read::<Value>(&record).as_ref().ok()!=Some(&value) {
            ws::write(&record, &value)?;
        }
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    #[test]
    fn stalled_decoder_reports_timeout_and_is_reaped() {
        let tools = super::super::ffmpeg::resolve_ffmpeg_tools().unwrap();
        let mut cmd = super::make_command(&tools.ffmpeg_bin);
        cmd.args([
            "-nostdin",
            "-re",
            "-f",
            "lavfi",
            "-i",
            "color=black:s=16x16:r=1:d=4",
            "-vf",
            "select=gte(n\\,2)",
            "-an",
            "-f",
            "rawvideo",
            "pipe:1",
        ]);
        let mut decoder = super::Decoder::open(cmd, 384).unwrap();
        let result = decoder.next_by(std::time::Duration::from_millis(60));
        assert!(result.unwrap_err().message.contains("超时"));
    }
}
