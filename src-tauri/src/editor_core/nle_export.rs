//! 交换工程共用同一帧表。目录随工程事务发布，回读只证明结构与素材完整性。
use super::{cloud, delivery, ffmpeg, media_index, model::*, review, workspace as ws};
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
mod formats;
mod readback;
type Result<T> = std::result::Result<T, EditorError>;
pub const FEATURE: &str = "export_jianying";
pub fn is_format(k: &str) -> bool {
    matches!(k, "otio" | "fcpxml" | "premiere_xml")
}
pub fn kind(method: &str) -> Option<&str> {
    method.strip_prefix("export.").filter(|k| is_format(k))
}
fn bad(s: &str) -> EditorError {
    EditorError::invalid_input(s)
}
fn mismatch() -> EditorError {
    EditorError::new(
        "PRODUCTION_SCOPE_MISMATCH",
        409,
        "请用当前站点和账号重新核对本集选片及制作确认的导出格式",
    )
}
fn get(auth: &cloud::ResolvedHuimengAuth, path: &str) -> Result<Value> {
    let r = cloud::huimeng_json_request_sync(auth, "GET", path, None, 20, None)
        .map_err(|_| mismatch())?;
    if r.status != 200 {
        return Err(mismatch());
    }
    serde_json::from_str(&r.body).map_err(|_| mismatch())
}
pub(super) fn approved(doc: &Value, fp: &str, user: i64, pid: i64, ep: i64, k: &str) -> bool {
    doc["production_confirmation_fingerprint"] == fp
        && doc["project"]["id"] == pid
        && doc["plan"]["export_format"] == k
        && doc["plan"]["stages"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|v| v == "export"))
        && doc["local_export_scope"] == ws::hash(format!("{fp}:{user}:{pid}:{ep}:{k}").as_bytes())
}
/// 当前可用性、审批状态、取材范围与候选 ID 均需核对。下载地址刷新不构成换片。
pub(super) fn verify_selection(accepted: &Value, episode: i64, raw: Value) -> Result<()> {
    let drift = || {
        EditorError::new(
            "CLOUD_SOURCE_DRIFTED",
            409,
            "云端选片或资格已变化，请同步并复核",
        )
    };
    let board: cloud::TakeBoardResponse = serde_json::from_value(raw).map_err(|_| drift())?;
    let fp = accepted["delivery_fingerprint"]
        .as_str()
        .ok_or_else(drift)?;
    cloud::verify_board_source(&board, episode, Some(fp))?;
    let resolved =
        cloud::resolve_board_clips(episode, 0, &board, cloud::ClipScope::Selected, false);
    let fresh = super::sync_preview::board(&board, &resolved);
    let before = accepted["items"].as_array().ok_or_else(drift)?;
    let current = fresh["items"].as_array().ok_or_else(drift)?;
    if before.is_empty()
        || before.len() != current.len()
        || fresh["edition_id"] != accepted["edition_id"]
        || fresh["missing"].as_array().is_none_or(|a| !a.is_empty())
        || before.iter().zip(current).any(|(a, b)| {
            b["selected"] != true
                || b["proof"]["eligible"] != true
                || ["draft", "take", "start", "end", "sha256", "proof"]
                    .iter()
                    .any(|k| a[*k] != b[*k])
        })
    {
        return Err(drift());
    }
    Ok(())
}
fn authorize(p: &ProjectFile, k: &str, a: &Value) -> Result<()> {
    let Some(binding) = &p.cloud_binding else {
        if a["expected_cloud_binding"].is_object() || a["production_fingerprint"].is_string() {
            return Err(mismatch());
        }
        return Ok(());
    };
    if a["expected_cloud_binding"].is_object() {
        let req = &a["expected_cloud_binding"];
        if req["project_id"] != binding.project_id
            || req["episode_ids"] != json!(binding.episode_ids)
            || req
                .get("delivery_fingerprint")
                .is_some_and(|s| s != &json!(binding.delivery_fingerprint))
        {
            return Err(mismatch());
        }
    }
    let fp = a["production_fingerprint"]
        .as_str()
        .filter(|v| v.len() == 64 && v.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(mismatch)?;
    if binding.episode_ids.is_empty() || !super::sync_preview::issues(p).is_empty() {
        return Err(EditorError::new(
            "CLOUD_SOURCE_DRIFTED",
            409,
            "请先确认本集实际选片",
        ));
    }
    let session = cloud::current_desktop_session_summary().ok_or_else(mismatch)?;
    let desktop =
        cloud::resolve_huimeng_auth_in(Some(&cloud::cloud_session_path()?), None, None, None);
    if cfg!(feature = "commercial-gui")
        && super::entitlement::load_verified_active_lease()
            .map_err(|_| mismatch())?
            .uid
            != session.user_id
    {
        return Err(mismatch());
    }
    if !desktop.is_authenticated()
        || !cloud::is_same_origin(&binding.base_url, &session.base_url)
        || !cloud::is_same_origin(&desktop.base_url, &session.base_url)
    {
        return Err(mismatch());
    }
    // CLI 的制作确认按凭证隔离，桌面不接收调用方传入的密钥。
    let cli = cloud::resolve_huimeng_auth_in(
        None,
        dirs::home_dir().as_deref(),
        std::env::var("HUIMENG_BASE_URL").ok().as_deref(),
        std::env::var("HUIMENG_API_KEY").ok().as_deref(),
    );
    let pid = binding.project_id;
    for &ep in &binding.episode_ids {
        let b = p
            .workspace
            .episodes
            .get(&ep.to_string())
            .ok_or_else(mismatch)?;
        if b["account"] != session.user_id
            || b["episode_id"] != ep
            || (binding.episode_ids.len() == 1
                && b["delivery_fingerprint"] != json!(binding.delivery_fingerprint))
        {
            return Err(mismatch());
        }
        let route=format!("/api/v1/open/drama/projects/{pid}/production-confirmation?production_confirmation_fingerprint={fp}&stage=export&episode_id={ep}&export_format={k}");
        if ![&desktop, &cli]
            .into_iter()
            .filter(|x| {
                x.is_authenticated() && cloud::is_same_origin(&session.base_url, &x.base_url)
            })
            .any(|auth| {
                get(auth, &route).is_ok_and(|doc| approved(&doc, fp, session.user_id, pid, ep, k))
            })
        {
            return Err(mismatch());
        }
        let live = get(
            &desktop,
            &format!("/api/v1/drama/episodes/{ep}/video-draft-take-board"),
        )?;
        verify_selection(b, ep, live)?;
    }
    if cloud::current_desktop_session_summary().is_none_or(|s| {
        s.user_id != session.user_id || !cloud::is_same_origin(&session.base_url, &s.base_url)
    }) {
        return Err(mismatch());
    }
    Ok(())
}
fn option<'a>(a: &'a Value, key: &str, choices: &[&'a str]) -> Result<&'a str> {
    if a.get(key).is_none() {
        return Ok(choices[0]);
    }
    a[key]
        .as_str()
        .filter(|s| choices.contains(s))
        .ok_or_else(|| bad("交换工程参数无效"))
}
fn target(path: &Path, k: &str, a: &Value) -> Result<PathBuf> {
    let dir = if let Some(v) = a.get("out_dir") {
        let dir = Path::new(
            v.as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| bad("请指定输出目录"))?,
        );
        if !dir.is_absolute() {
            return Err(bad("输出目录需使用绝对路径"));
        }
        dir
    } else {
        path.parent()
            .filter(|d| !d.as_os_str().is_empty())
            .unwrap_or(Path::new("."))
    };
    if !dir.is_dir()
        || dir.is_symlink()
        || dir
            .metadata()
            .map_err(ws::io_error)?
            .permissions()
            .readonly()
    {
        return Err(bad("请使用已有可写目录"));
    }
    Ok(dir.join(format!(
        "{}-{k}-{}",
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .take(48)
            .collect::<String>(),
        uuid::Uuid::new_v4().simple()
    )))
}
pub(super) fn preflight(p: &ProjectFile, path: &Path, k: &str, a: &Value) -> Result<()> {
    super::entitlement::require_commercial_feature(FEATURE)?;
    if a["expected_revision"] != p.revision
        || a["expected_project_id"] != p.project_id
        || a["expected_write_seq"] != p.write_seq.get()
    {
        return Err(ws::conflict());
    }
    if p.width == 0 || p.height == 0 || !(1.0..=120.).contains(&p.fps) || p.total_duration_ms() == 0
    {
        return Err(bad("请核对画幅与帧率"));
    }
    if a.get("output_path").is_some() || a.get("config").is_some() || a.get("write_local").is_some()
    {
        return Err(bad("交换工程只支持目录交付"));
    }
    option(a, "media_mode", &["copy", "link"])?;
    let overlay = option(a, "overlay_mode", &["baked_alpha", "skip"])?;
    if a.get("burn_subtitles").is_some_and(|v| !v.is_boolean())
        || a["burn_subtitles"] == true && (overlay == "skip" || !p.packaging.subtitle_enabled)
    {
        return Err(bad("跳过图层或关闭字幕时不能烧录字幕"));
    }
    if a.get("fcpxml_version").is_some() && k != "fcpxml" {
        return Err(bad("版本号只适用于 Final Cut Pro"));
    }
    option(a, "fcpxml_version", &["1.10", "1.11"])?;
    if a.get("application_version").is_some_and(|v| {
        v.as_str().is_none_or(|v| {
            v.is_empty() || v.len() > 32 || !v.split('.').all(|n| n.parse::<u32>().is_ok())
        })
    }) {
        return Err(bad("目标软件版本请填写点分数字"));
    }
    if a.get("start_frame")
        .is_some_and(|v| v.as_u64().is_none_or(|n| n > 10_368_000))
    {
        return Err(bad("请核对起始时间码帧号"));
    }
    let track = p.primary_video_track().ok_or_else(ws::conflict)?;
    if track.clips.is_empty()
        || p.tracks
            .iter()
            .filter(|v| v.kind == "video" && !v.clips.is_empty())
            .count()
            != 1
        || p.audio_clips
            .iter()
            .any(|v| !is_valid_audio_track_id(&v.track_id))
    {
        return Err(bad("请核对交接轨道，目前支持一条主画面和 A1–A6"));
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut ordered: Vec<_> = track.clips.iter().collect();
    ordered.sort_by_key(|c| c.start_ms);
    let mut cursor = 0;
    let rate = Rate::project(p);
    for c in ordered {
        if !seen.insert(&c.clip_id)
            || c.start_ms < cursor
            || !(0.25..=4.).contains(&c.speed)
            || rate.frame(c.end_ms()) <= rate.frame(c.start_ms)
        {
            return Err(bad(
                "主轨有重叠、不足一帧、重复片段或无效变速，请复核时间线",
            ));
        }
        cursor = c.end_ms();
    }
    let output = target(path, k, a)?;
    let root = output.parent().ok_or_else(ws::conflict)?;
    ws::editable(p)?;
    ws::check_base(path, p)?;
    if !path.is_file() {
        return Err(bad("请先保存本地工程"));
    }
    let bytes = if a["media_mode"] == "link" {
        0
    } else {
        super::av_sync::snapshot(p)?
            .values()
            .fold(0u64, |sum, s| sum.saturating_add(s.size))
    };
    if super::queue::available(root)? < bytes.saturating_add(1024 * 1024) {
        return Err(EditorError::io_error("交接目录空间不足"));
    }
    let sources = media_index::sources(p)?;
    if let Some(id) = a.get("version_id") {
        let v = review::version(p, id.as_str().ok_or_else(ws::conflict)?)?;
        if v.revision != p.revision
            || v.timeline != hex::encode(super::av_sync::timeline_key(p)?)
            || v.sources != sources
        {
            return Err(ws::conflict());
        }
        review::movie(path, v)?;
    }
    authorize(p, k, a)
}
#[derive(Clone, Copy, Serialize)]
struct Rate(u64, u64);
impl Rate {
    fn new(v: f64) -> Self {
        let (n, d) = super::time_map::rate_pair(v);
        Self(n.into(), d.into())
    }
    fn project(p: &ProjectFile) -> Self {
        let (n, d) = super::time_map::project_rate(p);
        Self(n.into(), d.into())
    }
    fn fps(self) -> f64 {
        self.0 as f64 / self.1 as f64
    }
    fn frame(self, ms: u64) -> u64 {
        (ms as f64 * self.fps() / 1000.).round() as u64
    }
}
#[derive(Serialize)]
struct Asset {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    frame_pts_us: Vec<u64>,
    path: String,
    source_name: String,
    sha256: String,
    relative: Option<String>,
    rate: Rate,
    ms: u64,
    w: u32,
    h: u32,
    channels: u64,
    color: Value,
    alpha: bool,
}
impl Asset {
    fn frame_at(&self, ms: u64) -> u64 {
        if self.frame_pts_us.is_empty() {
            return self.rate.frame(ms);
        }
        self.frame_pts_us
            .partition_point(|&pts| pts.saturating_add(500) < ms.saturating_mul(1000))
            as u64
    }
}
#[derive(Serialize, Clone)]
struct Part {
    id: String,
    name: String,
    asset: usize,
    track: String,
    start: u64,
    end: u64,
    source_ms: u64,
    source_end_ms: u64,
    speed: f64,
    volume: f64,
    pair: Option<String>,
}
impl Part {
    fn len(&self) -> u64 {
        self.end - self.start
    }
}
#[derive(Serialize)]
struct Timeline {
    name: String,
    rate: Rate,
    w: u32,
    h: u32,
    start: u64,
    end: u64,
    assets: Vec<Asset>,
    parts: Vec<Part>,
    markers: Vec<(u64, String)>,
    prerendered: Vec<Value>,
    dropped: Vec<Value>,
    warnings: Vec<Value>,
    handles: Vec<Value>,
}
impl Timeline {
    fn add(&mut self, mut part: Part) -> Result<()> {
        if !part.speed.is_finite() || part.speed <= 0. || !part.volume.is_finite() {
            return Err(bad("素材速度或音量无效"));
        }
        if part.end > self.end {
            self.warnings.push(json!({"clip_id":part.id,"reason":"超过画面末端，按成片时长截断","end_frame":part.end}));
            part.end = self.end;
            let span = (part.end.saturating_sub(part.start) as f64 * 1000. * part.speed
                / self.rate.fps())
            .round() as u64;
            part.source_end_ms = part.source_end_ms.min(part.source_ms.saturating_add(span));
        }
        if part.start >= part.end {
            return Err(bad("存在不足一帧或越界的片段，无法无损交接"));
        }
        let base = part.track.clone();
        let mut n = 1;
        while self
            .parts
            .iter()
            .any(|c| c.track == part.track && c.start < part.end && part.start < c.end)
        {
            if base == "V1" {
                return Err(bad("主轨有重叠片段"));
            }
            n += 1;
            part.track = format!("{base}.{n}");
        }
        self.parts.push(part);
        Ok(())
    }
    fn asset(&mut self, ctx: &Context, path: &Path, alpha: bool, generated: bool) -> Result<usize> {
        let path = dunce::canonicalize(path).map_err(ws::io_error)?;
        let sha = delivery::fingerprint(&path)?;
        if let Some(i) = self.assets.iter().position(|v| v.sha256 == sha) {
            return Ok(i);
        }
        let name = path
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or_else(ws::conflict)?;
        let relative = if generated || ctx.copy {
            let file = if generated {
                format!("Media/{name}")
            } else {
                let mut short = name.to_string();
                if short.len() > 175 {
                    let suffix = path
                        .extension()
                        .and_then(|v| v.to_str())
                        .filter(|v| v.len() <= 16)
                        .unwrap_or("media");
                    short = format!("source.{suffix}");
                }
                format!("Media/{sha}-{short}")
            };
            let to = ctx.stage.join(&file);
            if !generated {
                fs::copy(&path, &to).map_err(ws::io_error)?;
                if delivery::fingerprint(&to)? != sha {
                    return Err(ws::conflict());
                }
            }
            Some(file)
        } else {
            None
        };
        let dest = relative
            .as_ref()
            .map(|file| ctx.dest.join(file))
            .unwrap_or(path.clone());
        let result=ffmpeg::make_command(&ctx.tools.ffprobe_bin).args(["-v","error","-show_entries","format=duration:stream=index,codec_type,width,height,r_frame_rate,avg_frame_rate,color_primaries,color_transfer,color_space,channels,pix_fmt,start_pts,time_base:stream_disposition=attached_pic","-of","json"]).arg(&path).output().map_err(ws::io_error)?;
        if !result.status.success() {
            return Err(bad("交接素材无法回读"));
        }
        let data: Value = serde_json::from_slice(&result.stdout).map_err(|_| ws::conflict())?;
        let streams = data["streams"].as_array().ok_or_else(ws::conflict)?;
        let video = ffmpeg::selected_video(streams);
        let audio = streams.iter().find(|v| v["codec_type"] == "audio");
        let v = video.unwrap_or(&Value::Null);
        let fps = v["avg_frame_rate"]
            .as_str()
            .and_then(|s| s.split_once('/'))
            .and_then(|(a, b)| Some(a.parse::<f64>().ok()? / b.parse::<f64>().ok()?))
            .filter(|n| n.is_finite() && *n > 0.)
            .unwrap_or(self.rate.fps());
        let ms = (data["format"]["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or_default()
            * 1000.)
            .round() as u64;
        let channels = audio.and_then(|v| v["channels"].as_u64()).unwrap_or(0);
        if ms == 0
            || video.is_none() && channels == 0
            || alpha && !v["pix_fmt"].as_str().is_some_and(|s| s.contains('a'))
        {
            return Err(bad("素材轨道、时长或透明通道无效"));
        }
        // 变帧率按显示时间而非解码顺序保留原帧映射。旧 XML 使用帧序号。
        let mut frame_pts_us = vec![];
        if video.is_some() && v["r_frame_rate"] != v["avg_frame_rate"] {
            let pts = super::picture::video_pts(&ctx.tools, &path)?;
            let zero = pts[0];
            frame_pts_us = pts.into_iter().map(|t| t.abs_diff(zero)).collect();
            self.warnings.push(json!({"sha256":sha,"reason":"可能为变帧率，清单附原帧时间戳，目标软件重采样需复核"}));
        }
        let local = dunce::simplified(&dest).to_str().ok_or_else(ws::conflict)?;
        let target_path = if cfg!(windows) {
            local.replace(char::from(92), "/")
        } else {
            local.to_owned()
        };
        self.assets.push(Asset{frame_pts_us,path:target_path,source_name:name.to_owned(),sha256:sha,relative,rate:v["avg_frame_rate"].as_str().and_then(ffmpeg::ratio).map_or_else(||Rate::new(fps),|(n,d)|Rate(n.into(),d.into())),ms,w:v["width"].as_u64().unwrap_or(0)as u32,h:v["height"].as_u64().unwrap_or(0)as u32,channels,
 color:json!({"stream_clock":if video.is_some(){Some(ffmpeg::source_clock(streams)?)}else{None},"primaries":v["color_primaries"],"transfer":v["color_transfer"],"space":v["color_space"],"avg_rate":v["avg_frame_rate"],"nominal_rate":v["r_frame_rate"]}),alpha});
        Ok(self.assets.len() - 1)
    }
}
struct Context {
    stage: PathBuf,
    dest: PathBuf,
    copy: bool,
    tools: ffmpeg::FfmpegTools,
}
fn layers(p: &ProjectFile, ctx: &Context, t: &mut Timeline, a: &Value) -> Result<()> {
    use super::{artwork, styles::Frame};
    let skip = a["overlay_mode"] == "skip";
    let frame = Frame::from(p);
    let mut emit = |id: &str, l: artwork::Layer| -> Result<()> {
        let start = t.rate.frame(l.start_ms);
        let end = t.rate.frame(l.end_ms).min(t.end);
        if start >= end {
            return Err(bad("图层超出交接范围"));
        }
        let tmp = tempfile::tempdir_in(&ctx.stage).map_err(ws::io_error)?;
        let img = tmp.path().join("layer.png");
        l.image.save_png(&img)?;
        let out = ctx.stage.join(format!("Media/alpha-{}.mov", t.parts.len()));
        let fps = t.rate.fps();
        let d = (end - start) as f64 / fps;
        let m = l.motion;
        let entry = (m.fade_in_ms / 1000.).min(d * 0.28);
        let exit = (m.fade_out_ms / 1000.).min(d * 0.28);
        let mut chain = "format=rgba".to_string();
        if entry > 0. {
            chain.push_str(&format!(",fade=t=in:st=0:d={entry}:alpha=1"))
        }
        if exit > 0. {
            chain.push_str(&format!(",fade=t=out:st={}:d={exit}:alpha=1", d - exit))
        }
        let coord = |x: i32, dx: f64| {
            if entry > 0. {
                format!("'{x}+round({dx}*pow(1-clip(t/{entry},0,1),2))'")
            } else {
                x.to_string()
            }
        };
        let vf = format!(
            "[1:v]{chain}[fg];[0:v][fg]overlay=x={}:y={}:format=rgb:alpha=straight,format=argb",
            coord(l.x, m.dx),
            coord(l.y, m.dy)
        );
        let ok = ffmpeg::make_command(&ctx.tools.ffmpeg_bin)
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                &format!("color=black@0.0:s={}x{}:r={fps},format=rgba", t.w, t.h),
                "-loop",
                "1",
                "-framerate",
                &fps.to_string(),
                "-i",
            ])
            .arg(&img)
            .args([
                "-filter_complex",
                &vf,
                "-frames:v",
                &(end - start).to_string(),
                "-an",
                "-c:v",
                "qtrle",
            ])
            .arg(&out)
            .status()
            .map_err(ws::io_error)?;
        if !ok.success() {
            return Err(bad("透明包装层生成失败"));
        }
        let asset = t.asset(ctx, &out, true, true)?;
        t.prerendered
            .push(json!({"clip_id":id,"reason":"straight_alpha","truncated":l.truncated}));
        if l.truncated {
            t.warnings
                .push(json!({"clip_id":id,"reason":"文字截断，请复核"}))
        }
        t.add(Part {
            id: id.into(),
            name: id.into(),
            asset,
            track: "V2".into(),
            start,
            end,
            source_ms: 0,
            source_end_ms: (end - start) * 1000 * t.rate.1 / t.rate.0,
            speed: 1.,
            volume: 0.,
            pair: None,
        })
    };
    let jumps = super::time_map::black_inserts(p);
    let mut omitted = vec![];
    for ov in &p.overlays {
        let Some((s, e)) = p.shift_interval_for_time_jumps(ov.start_ms, ov.end_ms) else {
            continue;
        };
        if jumps.values().any(|j| {
            j.spec.dedupe_scene_card
                && ov.slot_type == "plot_caption"
                && s >= j.start_ms.saturating_sub(500)
                && s <= j.end_ms + 500
        }) {
            continue;
        }
        if skip {
            omitted.push(json!({"clip_id":ov.overlay_id,"reason":"skip"}));
            continue;
        }
        let mut o = ov.clone();
        o.start_ms = s;
        o.end_ms = e;
        emit(
            &o.overlay_id,
            artwork::card(
                &frame,
                &o,
                p.subtitles
                    .iter()
                    .any(|c| c.start_ms < ov.end_ms && c.end_ms > ov.start_ms),
            )?,
        )?;
    }
    for (idx, j) in jumps {
        let (s, e) = if j.spec.mode == "cinematic_title_card" {
            (j.start_ms, j.end_ms)
        } else {
            (j.end_ms, j.end_ms + j.spec.card_duration_ms)
        };
        if let Some(o) = super::render::build_time_jump_overlay(&j.spec, s, e) {
            let id = format!("jump-{idx}");
            if skip {
                omitted.push(json!({"clip_id":id,"reason":"skip"}))
            } else {
                emit(&id, artwork::card(&frame, &o, false)?)?
            }
        }
    }
    let cues = p.output_subtitles();
    if a["burn_subtitles"] == true {
        for c in &cues {
            for layer in artwork::subtitle_layers(&frame, c)? {
                emit(&c.cue_id, layer)?
            }
        }
    } else if !cues.is_empty() {
        fs::write(
            ctx.stage.join("timeline.srt"),
            super::stems::format_srt_from_cues(&cues),
        )
        .map_err(ws::io_error)?
    }
    t.dropped.extend(omitted);
    Ok(())
}
fn build(p: &ProjectFile, ctx: &Context, k: &str, a: &Value) -> Result<Timeline> {
    let rate = Rate::project(p);
    let segments = super::post_finish::plan_cut_isolated_segments(p);
    let mut t = Timeline {
        name: p.name.clone(),
        rate,
        w: p.width,
        h: p.height,
        start: a["start_frame"].as_u64().unwrap_or(0),
        end: segments.last().ok_or_else(ws::conflict)?.end_frame,
        assets: vec![],
        parts: vec![],
        markers: p
            .markers
            .iter()
            .map(|m| {
                (
                    rate.frame(p.shift_ms_for_time_jumps(m.at_ms)),
                    m.label.clone(),
                )
            })
            .collect(),
        prerendered: vec![],
        dropped: vec![],
        warnings: vec![
            json!({"reason":"未做目标软件回片，HDR、色域及监看转换未经验证；派生片按 SDR 处理。混音母带、自动压低及响度处理需重建。"}),
        ],
        handles: vec![],
    };
    let track = p.primary_video_track().ok_or_else(ws::conflict)?;
    if k == "premiere_xml" && rate.1 != 1 && rate.1 != 1001 {
        t.warnings.push(json!({"reason":"旧版 XML 的整数时基不能精确表达工程帧率，导入后需复核时长","fps":p.fps}));
    }
    let (mute, gain, _) = effective_audio_track_export_state(p, "a1");
    for s in segments {
        let Some(id) = s.clip_id else {
            if s.kind == "planned_freeze" {
                let c = track
                    .clips
                    .iter()
                    .max_by_key(|c| c.end_ms())
                    .ok_or_else(ws::conflict)?;
                let tmp = tempfile::tempdir_in(&ctx.stage).map_err(ws::io_error)?;
                let out = ctx.stage.join("Media/ending.mp4");
                super::picture::ending(&ctx.tools, p, c, s.end_ms - s.start_ms, tmp.path(), &out)?;
                let asset = t.asset(ctx, &out, false, true)?;
                t.add(Part {
                    id: "ending".into(),
                    name: "片尾定格".into(),
                    asset,
                    track: "V1".into(),
                    start: s.start_frame,
                    end: s.end_frame,
                    source_ms: 0,
                    source_end_ms: s.end_ms - s.start_ms,
                    speed: 1.,
                    volume: 0.,
                    pair: None,
                })?;
                t.prerendered
                    .push(json!({"clip_id":"ending","reason":"片尾定格"}));
                if let Some(ep) = &p.ending_preset {
                    if ep.flash_duration_ms > 0 {
                        t.dropped
                            .push(json!({"clip_id":"ending","reason":"片尾闪光"}))
                    }
                    if let Some(file) = &ep.ending_sfx_path {
                        let asset = t.asset(ctx, Path::new(file), false, false)?;
                        let start =
                            rate.frame(s.start_ms.saturating_add_signed(ep.ending_sfx_offset_ms));
                        t.add(Part {
                            id: "ending_sfx".into(),
                            name: "片尾音效".into(),
                            asset,
                            track: "A5".into(),
                            start,
                            end: start + rate.frame(t.assets[asset].ms),
                            source_ms: 0,
                            source_end_ms: t.assets[asset]
                                .ms
                                .min(t.end.saturating_sub(start) * 1000 * rate.1 / rate.0),
                            speed: 1.,
                            volume: 10f64.powf(ep.ending_sfx_gain_db / 20.),
                            pair: None,
                        })?;
                        if ep.ending_sfx_fade_out_ms > 0 {
                            t.dropped
                                .push(json!({"clip_id":"ending_sfx","reason":"淡出"}))
                        }
                    }
                }
            }
            continue;
        };
        let c = track
            .clips
            .iter()
            .find(|v| v.clip_id == id)
            .ok_or_else(ws::conflict)?;
        let m = p.find_media(&c.media_id).ok_or_else(ws::conflict)?;
        let asset = t.asset(ctx, Path::new(&m.path), false, false)?;
        if m.has_audio != (t.assets[asset].channels > 0) {
            return Err(bad("素材音轨与工程记录不一致，请重新核对素材"));
        }
        let paired = m.has_audio && !mute && !c.muted && gain * c.volume * track.volume > 0.;
        let part = Part {
            id: id.clone(),
            name: c.label.clone(),
            asset,
            track: "V1".into(),
            start: s.start_frame,
            end: s.end_frame,
            source_ms: c.source_in_ms,
            source_end_ms: c
                .source_in_ms
                .checked_add(c.source_used_ms())
                .ok_or_else(ws::conflict)?,
            speed: c.speed,
            volume: 0.,
            pair: paired.then(|| id.clone()),
        };
        t.add(part.clone())?;
        if paired {
            t.add(Part {
                track: "A1".into(),
                volume: gain * c.volume * track.volume,
                ..part
            })?
        }
        let origin = p.workspace.edits.picture.get(&c.media_id);
        if origin.is_some() || c.media_id.starts_with("speed_") {
            t.prerendered.push(json!({"clip_id":id,"reason":"派生素材","reverse":c.reverse,"source":origin.map(|o|(&o.sha256,o.source_in_ms,o.source_end_ms))}))
        }
        t.handles.push(json!({"clip_id":id,"in_ms":c.source_in_ms,"tail_ms":m.duration_ms.saturating_sub(c.source_in_ms+c.source_used_ms()),"required_ms":c.transition_duration_ms,"offset_ms":s.start_frame as f64*1000./rate.fps()-p.shift_ms_for_time_jumps(c.start_ms) as f64}));
        for (yes, reason) in [
            (c.transition.is_some(), "转场"),
            (c.visual_effect.is_some(), "特效与闪回"),
            (c.rotation != 0 || c.flip_horizontal, "几何变换"),
            (c.fade_in_ms + c.fade_out_ms > 0, "淡化"),
        ] {
            if yes {
                t.dropped.push(json!({"clip_id":id,"reason":reason}))
            }
        }
    }
    for c in p.split_audio_clips_across_time_jumps(p.audio_clips.clone()) {
        let (mute, gain, _) = effective_audio_track_export_state(p, &c.track_id);
        if mute || c.muted || gain * c.volume <= 0. {
            continue;
        }
        let asset = t.asset(ctx, Path::new(&c.path), false, false)?;
        if !c.gain_points.is_empty() || c.fade_in_ms + c.fade_out_ms > 0 {
            t.dropped
                .push(json!({"clip_id":c.clip_id,"reason":"音频包络或淡化"}))
        }
        t.add(Part {
            id: c.clip_id.clone(),
            name: c.label.clone(),
            asset,
            track: c.track_id.to_ascii_uppercase(),
            start: rate.frame(c.start_ms),
            end: rate.frame(c.end_ms()),
            source_ms: c.source_in_ms,
            source_end_ms: c
                .source_in_ms
                .checked_add((c.duration_ms as f64 * c.speed).round() as u64)
                .ok_or_else(ws::conflict)?,
            speed: c.speed,
            volume: gain * c.volume,
            pair: None,
        })?;
    }
    layers(p, ctx, &mut t, a)?;
    t.parts.sort_by_key(|c| (c.track.clone(), c.start));
    for c in &t.parts {
        let src = &t.assets[c.asset];
        if c.track.starts_with('A') && src.channels > 2 && k == "premiere_xml" {
            return Err(bad("Premiere XML 只支持单声道或双声道素材，请先分轨"));
        }
        if (c.track.starts_with('A') && src.channels == 0)
            || (c.track.starts_with('V') && src.w == 0)
            || c.source_ms >= src.ms
            || c.source_end_ms <= c.source_ms
            || c.source_end_ms
                > src
                    .ms
                    .saturating_add((1000. / src.rate.fps()).ceil() as u64)
        {
            return Err(bad("素材缺轨或源区间越界，请复核入出点"));
        }
        if k != "fcpxml" && c.volume > 0. && (c.volume - 1.).abs() > 0.0001 {
            t.dropped
                .push(json!({"clip_id":c.id,"reason":"增益仅记录于清单"}))
        }
    }
    Ok(t)
}
pub(super) fn export(p: &mut ProjectFile, path: &Path, k: &str, a: &Value) -> Result<Value> {
    let before = delivery::input_key(p, false)?;
    let target = target(path, k, a)?;
    let parent = target
        .parent()
        .ok_or_else(ws::conflict)?
        .canonicalize()
        .map_err(ws::io_error)?;
    let dest = parent.join(target.file_name().ok_or_else(ws::conflict)?);
    let pending = tempfile::Builder::new()
        .prefix(".hm-nle-stage-")
        .tempdir_in(&parent)
        .map_err(ws::io_error)?;
    let stage = pending.path().to_owned();
    fs::create_dir_all(stage.join("Media")).map_err(ws::io_error)?;
    let ctx = Context {
        stage,
        dest,
        copy: a["media_mode"] != "link",
        tools: ffmpeg::resolve_ffmpeg_tools()?,
    };
    let t = build(p, &ctx, k, a)?;
    let (app, filename) = match k {
        "otio" => ("DaVinci Resolve", "timeline.otio"),
        "fcpxml" => ("Final Cut Pro", "timeline.fcpxml"),
        "premiere_xml" => ("Premiere Pro", "timeline.xml"),
        _ => return Err(ws::conflict()),
    };
    let version = match k {
        "fcpxml" => option(a, "fcpxml_version", &["1.10", "1.11"])?,
        "premiere_xml" => "xmeml-5",
        _ => "OTIO Timeline.1",
    };
    let file = ctx.stage.join(filename);
    let text = formats::encode(&t, k, version)?;
    if text
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\t' | '\r'))
    {
        return Err(bad("标签或路径含无效字符"));
    }
    fs::write(&file, text).map_err(ws::io_error)?;
    readback::verify(
        &fs::read_to_string(&file).map_err(ws::io_error)?,
        k,
        version,
        &t,
    )?;
    for asset in &t.assets {
        let media = asset
            .relative
            .as_ref()
            .map(|r| ctx.stage.join(r))
            .unwrap_or_else(|| asset.path.clone().into());
        if delivery::fingerprint(&media)? != asset.sha256 {
            return Err(ws::conflict());
        }
    }
    let seal = json!({"inputs":before,"project_id":p.project_id,"revision":p.revision,"write_seq":p.write_seq.get(),"version_id":a["version_id"],"sources":media_index::sources(p)?,"timeline":hex::encode(super::av_sync::timeline_key(p)?)});
    let relink_map=t.assets.iter().map(|v|json!({"source_name":v.source_name,"sha256":v.sha256,"relative":v.relative,"mode":if v.relative.is_some(){"copy"}else{"link"},"verified_on_disk":true})).collect::<Vec<_>>();
    let report = json!({"schema_version":1,"relink_map":relink_map,
        "color_policy":{"hdr":"unverified","source_color":"see_media","monitor_transform":"not_exported","sdr_bake":"generated_layers_only"},"application":app,"application_version":a["application_version"],"application_version_verified":false,"format":k,"format_version":version,"native_roundtrip":"unverified","relink":"unverified","structure":"passed","complete":false,
 "project_file":filename,"project_sha256":delivery::fingerprint(&file)?,"seal":seal,"seal_hash":ws::digest(&seal)?,"media_mode":if ctx.copy{"copy"}else{"link"},"overlay_mode":if a["overlay_mode"]=="skip"{"skip"}else{"baked_alpha"},"burn_subtitles":a["burn_subtitles"]==true,
 "editable":t.parts,"prerendered":t.prerendered,"dropped":t.dropped,"warnings":t.warnings,"media":t.assets,"transition_handles":t.handles,"rate":t.rate,"start_frame":t.start,"duration_frames":t.end,"markers":t.markers});
    ws::write(&ctx.stage.join("interchange_report.json"), &report)?;
    if delivery::input_key(p, false)? != before {
        return Err(ws::conflict());
    }
    super::entitlement::require_commercial_feature(FEATURE)?;
    authorize(p, k, a)?;
    if p.last_nle_export.as_ref().is_some_and(|v| !v.is_object()) {
        return Err(ws::conflict());
    }
    ws::enqueue_directory(p, &ctx.stage, &ctx.dest)?;
    let _staged = pending.keep();
    let root = dunce::simplified(&ctx.dest);
    let result = json!({"requested_format":k,"actual_format":k,"output_path":root.join(filename),"directory":root,"report_path":root.join("interchange_report.json"),"dropped":t.dropped,"warnings":t.warnings,"seal":report["seal_hash"],"native_roundtrip":"unverified","revision":p.revision});
    let mut records = p.last_nle_export.take().unwrap_or_else(|| json!({}));
    records[k] = result.clone();
    records["latest"] = json!(k);
    p.last_nle_export = Some(records);
    p.touch();
    Ok(result)
}
