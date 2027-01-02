//! 共享的工程提交边界。编辑版本用于剪辑，写序号同时覆盖批注、草案与回执。
use super::model::*;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

#[derive(Debug, Default)]
pub struct WriteSeq(Mutex<(u64, Option<String>)>);
impl Clone for WriteSeq {
    fn clone(&self) -> Self {
        Self(Mutex::new(self.0.lock().unwrap().clone()))
    }
}
impl Serialize for WriteSeq {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(self.get())
    }
}
impl<'de> Deserialize<'de> for WriteSeq {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(Self(Mutex::new((u64::deserialize(d)?, None))))
    }
}
impl WriteSeq {
    pub fn get(&self) -> u64 {
        self.0.lock().unwrap().0
    }
    pub fn bind(&self, raw: &str) {
        self.0.lock().unwrap().1 = Some(hash(raw.as_bytes()));
    }
    pub(crate) fn digest(&self) -> Option<String> {
        self.0.lock().unwrap().1.clone()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SourceState {
    pub media: Vec<MediaAsset>,
    pub binding: Option<CloudBinding>,
    pub episodes: BTreeMap<String, Value>,
    pub identities: BTreeMap<String, String>,
    pub characters: Vec<CloudCharacterRef>,
}
impl SourceState {
    pub fn capture(p: &ProjectFile) -> Self {
        Self {
            media: p.source_media.clone(),
            binding: p.cloud_binding.clone(),
            episodes: p.workspace.episodes.clone(),
            identities: p.workspace.identities.clone(),
            characters: p.cloud_characters.clone(),
        }
    }
    pub fn restore(self, p: &mut ProjectFile) {
        p.source_media = self.media;
        p.cloud_binding = self.binding;
        p.workspace.episodes = self.episodes;
        p.workspace.identities = self.identities;
        p.cloud_characters = self.characters;
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub digest: String,
    pub result: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct State {
    #[serde(skip_serializing_if="super::editorial::Edits::empty")]
    pub edits:super::editorial::Edits,
    #[serde(skip_serializing_if="super::sound_style::State::empty")]
    pub sound_style:super::sound_style::State,
    #[serde(skip_serializing_if="BTreeMap::is_empty")]
    pub acceptance:BTreeMap<String,Value>,
    #[serde(skip_serializing_if="super::words::Guidance::empty")]
    pub guidance: super::words::Guidance,
    pub required: Vec<String>,
    pub requests: BTreeMap<String, Request>,
    pub episodes: BTreeMap<String, Value>,
    pub identities: BTreeMap<String, String>,
    pub versions: Vec<super::review::Version>,
    pub decisions: Vec<super::review::Change>,
    #[serde(skip_serializing_if="BTreeMap::is_empty")]
    pub beat_drafts:BTreeMap<String,String>,
    pub draft_inputs: BTreeMap<String, String>,
    pub note_versions: BTreeMap<String, BTreeMap<String, u64>>,
    pub origin: Option<String>,
    pub portable: bool,
}
const FEATURES: &[&str] = &["commit-v1", "review-v1", "media-v1"];
pub(super) fn validate_required(raw: &Value) -> Result<(), EditorError> {
    if raw.as_array().is_none_or(|items| {
        items
            .iter()
            .any(|key| key.as_str().is_none_or(|v| !supported(v)))
    }) {
        return Err(EditorError::new(
            "PROJECT_UPGRADE_REQUIRED",
            409,
            "工程包含未支持的必要能力，请升级客户端",
        ));
    }
    Ok(())
}
fn supported(key:&str)->bool{FEATURES.contains(&key)||key=="timed-evidence-v1"||key=="editorial-v1"||key=="sound-style-v1"||key=="picture-v1"}
impl Default for State {
    fn default() -> Self {
        Self {
            sound_style:Default::default(),edits:Default::default(),acceptance:Default::default(),
            guidance:Default::default(),
            required: FEATURES.iter().map(|s| s.to_string()).collect(),
            requests: Default::default(),
            episodes: Default::default(),
            identities: Default::default(),
            versions: vec![],
            decisions: vec![],
            beat_drafts:Default::default(),draft_inputs: Default::default(),
            note_versions: Default::default(),
            origin: None,
            portable: false,
        }
    }
}
impl State {
    pub fn validate(&self) -> Result<(), EditorError> {
        if self
            .required
            .iter()
            .any(|key| !supported(key))
        {
            return Err(EditorError::new(
                "PROJECT_UPGRADE_REQUIRED",
                409,
                "工程包含新版能力，请升级客户端，原件未改动",
            ));
        }
        Ok(())
    }
}
pub fn hash(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}
pub fn digest<T: Serialize>(v: &T) -> Result<String, EditorError> {
    serde_json::to_vec(v)
        .map(|b| hash(&b))
        .map_err(|_| EditorError::invalid_input("不能计算输入摘要"))
}
pub fn scope(path: &Path) -> String {
    hash(path.file_name().unwrap_or_default().as_encoded_bytes())[..24].into()
}
pub fn root(path: &Path) -> PathBuf {
    path.parent()
        .unwrap_or(Path::new("."))
        .join(".hm_data")
        .join(scope(path))
}
pub fn io_error(e: io::Error) -> EditorError {
    if e.kind() == io::ErrorKind::StorageFull {
        return EditorError::new("DISK_FULL", 409, "目标盘空间不足，请释放空间后继续");
    }
    EditorError::io_error(format!(
        "工程读写失败，请检查可用空间和权限（{}）",
        e.kind()
    ))
}
pub fn dir(path: &Path) -> Result<(), EditorError> {
    for part in path.ancestors().filter(|x| !x.as_os_str().is_empty()) {
        if matches!(part.to_str(), Some("/tmp" | "/var" | "/private")) {
            break;
        }
        if part.is_symlink() {
            return Err(EditorError::invalid_input("工程内部目录不能经过符号链接"));
        }
    }
    fs::create_dir_all(path).map_err(io_error)
}
pub fn checked_id(s: &str) -> Result<&str, EditorError> {
    if s.is_empty()
        || s.len() > 128
        || !s
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(EditorError::invalid_input("无效的记录标识"));
    }
    Ok(s)
}
fn lock_file(path: &Path) -> Result<fs::File, EditorError> {
    dir(path.parent().unwrap_or(Path::new(".")))?;
    if path.is_symlink() {
        return Err(EditorError::invalid_input("锁文件不能是符号链接"));
    }
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(io_error)?;
    Ok(f)
}

pub fn lock(path: &Path) -> Result<fs::File, EditorError> {
    let f = lock_file(path)?;
    f.lock().map_err(io_error)?;
    Ok(f)
}

// 清理只尝试获取一次，不能等渲染结束后继续使用先前的缓存清单。
pub(super) fn try_cache_lock(dir: &Path) -> Result<fs::File, EditorError> {
    let f = lock_file(&dir.join("render.lock"))?;
    f.try_lock().map_err(|_| EditorError::io_error("工程正在合成或清理，请稍后重试"))?;
    Ok(f)
}

pub fn atomic(path: &Path, bytes: &[u8]) -> Result<(), EditorError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(io_error)?;
    let mut t = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    t.write_all(bytes).map_err(io_error)?;
    t.as_file().sync_all().map_err(io_error)?;
    t.persist(path).map_err(|e| io_error(e.error))?;
    #[cfg(unix)]
    fs::File::open(parent)
        .and_then(|d| d.sync_all())
        .map_err(io_error)?;
    Ok(())
}
pub fn write<T: Serialize>(path: &Path, v: &T) -> Result<(), EditorError> {
    atomic(
        path,
        &serde_json::to_vec_pretty(v).map_err(|_| EditorError::io_error("无法保存工程数据"))?,
    )
}
pub fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, EditorError> {
    if path.is_symlink() {
        return Err(EditorError::invalid_input("记录不能是符号链接"));
    }
    serde_json::from_slice(&fs::read(path).map_err(io_error)?)
        .map_err(|_| EditorError::invalid_input("记录缺失或格式损坏"))
}
pub fn conflict() -> EditorError {
    EditorError::new("PROJECT_CHANGED", 409, "工程或素材已变更，请刷新后重新预览")
}
pub fn editable(p: &ProjectFile) -> Result<(), EditorError> {
    if p.schema_version != SCHEMA_VERSION {
        return Err(EditorError::new(
            "PROJECT_UPGRADE_REQUIRED",
            409,
            "请先创建新版工程副本，旧工程仅供读取",
        ));
    }
    p.workspace.validate()
}
pub fn check_base(path: &Path, p: &ProjectFile) -> Result<(), EditorError> {
    if path.is_symlink() {
        return Err(conflict());
    }
    if !path.try_exists().map_err(io_error)? {
        return if p.write_seq.digest().is_some() {
            Err(conflict())
        } else {
            Ok(())
        };
    }
    let old = load_project(path)?;
    if old.project_id != p.project_id
        || old.write_seq.get() != p.write_seq.get()
        || old.write_seq.digest() != p.write_seq.digest()
        || old.revision > p.revision
    {
        return Err(conflict());
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Output {
    pub staged: PathBuf,
    pub target: PathBuf,
    pub sha256: String,
    #[serde(default)]
    pub directory: bool,
}
#[derive(Debug, Default)]
pub struct Staged(pub Mutex<Vec<Output>>);
impl Clone for Staged {
    fn clone(&self) -> Self {
        Self(Mutex::new(self.0.lock().unwrap().clone()))
    }
}
/// 同盘独立暂存。默认导出自动选取新名称，不替换已有成果。
pub fn stage(target: &Path) -> Result<(PathBuf, PathBuf), EditorError> {
    let parent = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(io_error)?;
    let parent = dunce::canonicalize(parent).map_err(io_error)?;
    let name = target
        .file_name()
        .ok_or_else(|| EditorError::invalid_input("缺少导出文件名"))?;
    let mut dest = parent.join(name);
    if dest.try_exists().map_err(io_error)? {
        let stem = target.file_stem().unwrap_or(name).to_string_lossy();
        let ext = target.extension().unwrap_or_default().to_string_lossy();
        for n in 2..10000 {
            dest = parent.join(format!("{stem} ({n}).{ext}"));
            if !dest.try_exists().map_err(io_error)? {
                break;
            }
        }
    }
    let tmp = parent.join(format!(".hm-output-{}", uuid::Uuid::new_v4()));
    fs::create_dir(&tmp).map_err(io_error)?;
    Ok((tmp.join(dest.file_name().unwrap()), dest))
}
pub fn enqueue(p: &ProjectFile, staged: &Path, target: &Path) -> Result<(), EditorError> {
    let sha256 = super::delivery::fingerprint(staged)?;
    p.staged.0.lock().unwrap().push(Output {
        staged: staged.into(),
        target: target.into(),
        sha256,
        directory: false,
    });
    Ok(())
}
#[derive(Serialize, Deserialize)]
struct Journal {
    state: String,
    project_id: String,
    base_hash: Option<String>,
    next_hash: String,
    outputs: Vec<Output>,
    id: String,
}
pub(super) fn directory_digest(root: &Path) -> Result<String, EditorError> {
    fn visit(
        dir: &Path,
        root: &Path,
        rows: &mut BTreeMap<PathBuf, String>,
    ) -> Result<(), EditorError> {
        for entry in fs::read_dir(dir).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let f = entry.path();
            let ty = entry.file_type().map_err(io_error)?;
            if ty.is_dir() {
                visit(&f, root, rows)?
            } else if ty.is_file() {
                rows.insert(
                    f.strip_prefix(root).map_err(|_| conflict())?.into(),
                    super::delivery::fingerprint(&f)?,
                );
            } else {
                return Err(conflict());
            }
        }
        Ok(())
    }
    let mut rows = BTreeMap::new();
    visit(root, root, &mut rows)?;
    let nle=rows.contains_key(Path::new("interchange_report.json")) && ["timeline.otio","timeline.fcpxml","timeline.xml"].iter().any(|f|rows.contains_key(Path::new(f)));
    if !nle && (!rows.contains_key(Path::new("draft_content.json"))
        || !rows.contains_key(Path::new("draft_meta_info.json")))
    {
        return Err(conflict());
    }
    digest(&rows)
}
pub(super) fn enqueue_directory(
    p: &ProjectFile,
    staged: &Path,
    target: &Path,
) -> Result<(), EditorError> {
    let sha256 = directory_digest(staged)?;
    let staged = dunce::canonicalize(staged).map_err(io_error)?;
    let target = dunce::canonicalize(target.parent().ok_or_else(conflict)?)
        .map_err(io_error)?
        .join(target.file_name().ok_or_else(conflict)?);
    p.staged.0.lock().unwrap().push(Output {
        staged,
        target,
        sha256,
        directory: true,
    });
    Ok(())
}
fn publish(j: &Output) -> Result<(), EditorError> {
    let src = j.staged.parent().ok_or_else(conflict)?;
    if j.directory {
        let dest = j.target.parent().ok_or_else(conflict)?;
        if !j
            .staged
            .file_name()
            .is_some_and(|s| s.to_string_lossy().starts_with(".hm-jy-stage-") || (src==dest && s.to_string_lossy().starts_with(".hm-nle-stage-")))
            || (src != dest && dest.parent() != Some(src))
            || j.target.is_symlink()
            || j.staged.is_symlink()
            || src.is_symlink()
            || dest.is_symlink()
        {
            return Err(conflict());
        }
        if !j.target.try_exists().map_err(io_error)? {
            if directory_digest(&j.staged)? != j.sha256 {
                return Err(conflict());
            }
            fs::rename(&j.staged, &j.target).map_err(io_error)?;
        }
        if directory_digest(&j.target)? != j.sha256 {
            return Err(conflict());
        }
        return Ok(());
    }
    if j.target.is_symlink()
        || j.staged.is_symlink()
        || src.is_symlink()
        || src.parent() != j.target.parent()
        || !src
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with(".hm-output-"))
        || j.target.file_name() != j.staged.file_name()
    {
        return Err(conflict());
    }
    if !j.target.try_exists().map_err(io_error)? {
        if super::delivery::fingerprint(&j.staged)? != j.sha256 {
            return Err(conflict());
        }
        fs::OpenOptions::new()
            .write(true)
            .open(&j.staged)
            .and_then(|f| f.sync_all())
            .map_err(io_error)?;
        fs::hard_link(&j.staged, &j.target).map_err(io_error)?;
    }
    if super::delivery::fingerprint(&j.target)? != j.sha256 {
        return Err(conflict());
    }
    Ok(())
}
/// 先检查整批输出，再发布第一件。恢复时已经发布的目标也必须与日志逐字节一致。
fn check_outputs(p: &ProjectFile, outputs: &[Output], recovering: bool) -> Result<(), EditorError> {
    let mut seen = std::collections::BTreeSet::new();
    for out in outputs {
        if !seen.insert(&out.target) || out.target.is_symlink() || out.staged.is_symlink() {
            return Err(conflict());
        }
        let published = out.target.try_exists().map_err(io_error)?;
        if published && !recovering {
            return Err(conflict());
        }
        let source = if published { &out.target } else { &out.staged };
        let digest = if out.directory {
            directory_digest(source)?
        } else {
            super::delivery::fingerprint(source)?
        };
        if digest != out.sha256 {
            return Err(conflict());
        }
        super::joint_qc::check_publication(p, out)?;
    }
    Ok(())
}

fn finish(path: &Path, j: &mut Journal, record: &Path) -> Result<(), EditorError> {
    let pending = root(path).join("prepared.json");
    let current = if path.exists() {
        Some(super::render_store::digest(path)?)
    } else {
        None
    };
    if current.as_deref() != Some(&j.next_hash) && current != j.base_hash {
        return Err(conflict());
    }
    if pending.is_symlink() || path.is_symlink() {
        return Err(conflict());
    }
    let bytes = fs::read(&pending).map_err(io_error)?;
    if hash(&bytes) != j.next_hash {
        return Err(conflict());
    }
    let p = load_project_at(&pending, path)?;
    if !matches!(j.state.as_str(), "prepared" | "published") || j.outputs.is_empty() {
        return Err(conflict());
    }
    checked_id(&j.id)?;
    if current.as_deref() != Some(&j.next_hash) {
        if let Some(r) = &p.last_delivery {
            let output_target = dunce::simplified(Path::new(&r.output_path));
            if j.outputs
                .iter()
                .any(|v| dunce::simplified(&v.target) == output_target)
                && (!r.inputs_match(&p)
                    || !j
                        .outputs
                        .iter()
                        .any(|v| dunce::simplified(&v.target) == output_target && v.sha256 == r.sha256))
            {
                return Err(conflict());
            }
        }
    }
    editable(&p)?;
    check_project_capacity(&p)?;
    if p.project_id != j.project_id {
        return Err(conflict());
    }
    if current.as_deref() != Some(&j.next_hash) {
        let old = load_project(path)?;
        if old.project_id != p.project_id
            || old.write_seq.get().checked_add(1) != Some(p.write_seq.get())
        {
            return Err(conflict());
        }
    }
    check_outputs(&p,&j.outputs,true)?;
    for out in &j.outputs {
        publish(out)?;
    }
    j.state = "published".into();
    write(record, j)?;
    if current.as_deref() != Some(&j.next_hash) {
        atomic(path, &bytes)?;
    }
    j.state = "committed".into();
    write(
        &root(path).join(format!("receipt-{}.json", checked_id(&j.id)?)),
        j,
    )?;
    write(record, j)?;
    for out in &j.outputs {
        if !out.staged.is_file()
            || super::delivery::fingerprint(&out.staged).ok().as_ref() != Some(&out.sha256)
        {
            continue;
        }
        if let Err(e) = fs::remove_file(&out.staged) {
            eprintln!("暂存文件回收失败: {}", e.kind());
        }
        if let Some(d) = out.staged.parent() {
            if let Err(e) = fs::remove_dir(d) {
                if e.kind() != io::ErrorKind::NotFound
                    && e.kind() != io::ErrorKind::DirectoryNotEmpty
                {
                    eprintln!("暂存目录回收失败: {}", e.kind());
                }
            }
        }
    }
    Ok(())
}
pub fn recover(path: &Path) -> Result<Value, EditorError> {
    let home = root(path);
    let _lock = lock(&home.join("write.lock"))?;
    let rec = home.join("publication.json");
    if !rec.is_file() {
        return Ok(json!({"state":"none"}));
    }
    let mut j: Journal = read(&rec)?;
    if load_project(path)?.project_id != j.project_id {
        return Err(conflict());
    }
    if j.state != "committed" {
        finish(path, &mut j, &rec)?
    }
    Ok(json!({"state":j.state,"id":j.id}))
}
/// 发布只合入本次任务拥有的字段，保留同版新增批注和草案。
pub fn merge_render(
    active: &ProjectFile,
    rendered: ProjectFile,
) -> Result<ProjectFile, EditorError> {
    if active.project_id != rendered.project_id
        || active.revision != rendered.revision
        || super::av_sync::timeline_key(active)? != super::av_sync::timeline_key(&rendered)?
    {
        return Err(conflict());
    }
    let mut latest = active.clone();
    latest.last_render = rendered.last_render;
    latest.last_delivery = rendered.last_delivery;
    latest.staged = rendered.staged;
    latest.touch();
    Ok(latest)
}
pub fn commit(path: &Path, p: &ProjectFile) -> Result<(), EditorError> {
    editable(p)?;
    check_project_capacity(p)?;
    let home = root(path);
    let _lock = lock(&home.join("write.lock"))?;
    check_base(path, p)?;
    let rec = home.join("publication.json");
    if rec.is_file() && read::<Journal>(&rec)?.state != "committed" {
        return Err(EditorError::new(
            "RECOVERY_REQUIRED",
            409,
            "上次发布尚未提交，请先恢复",
        ));
    }
    if p.staged.0.lock().unwrap().is_empty() && p.write_seq.digest().is_some() {
        let bytes = serde_json::to_vec_pretty(p).map_err(|_| conflict())?;
        if Some(hash(&bytes)) == p.write_seq.digest() {
            return Ok(());
        }
    }
    let seq = p.write_seq.get().checked_add(1).ok_or_else(conflict)?;
    let mut next = p.clone();
    next.write_seq = WriteSeq(Mutex::new((seq, None)));
    let bytes =
        serde_json::to_vec_pretty(&next).map_err(|_| EditorError::io_error("无法序列化工程"))?;
    let next_hash = hash(&bytes);
    let mut outputs = p.staged.0.lock().unwrap();
    if outputs.is_empty() {
        atomic(path, &bytes)?;
    } else {
        check_outputs(p,&outputs,false)?;
        if let Some(r) = &p.last_delivery {
            let output_target = dunce::simplified(Path::new(&r.output_path));
            if outputs
                .iter()
                .any(|v| dunce::simplified(&v.target) == output_target)
                && !r.inputs_match(p)
            {
                return Err(conflict());
            }
        }
        let mut j = Journal {
            state: "prepared".into(),
            project_id: p.project_id.clone(),
            id: uuid::Uuid::new_v4().to_string(),
            base_hash: p.write_seq.digest(),
            next_hash: next_hash.clone(),
            outputs: outputs.clone(),
        };
        atomic(&home.join("prepared.json"), &bytes)?;
        write(&rec, &j)?;
        finish(path, &mut j, &rec)?;
        outputs.clear();
    }
    *p.write_seq.0.lock().unwrap() = (seq, Some(next_hash));
    Ok(())
}
