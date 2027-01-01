//! 只信任编译进应用的清单。查询不触碰权重；写操作必须由桌面原生确认框逐次授权。
use super::{
    media_index::required,
    model::{editor_data_root, EditorError},
    workspace as ws,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};
use url::Url;
type Result<T> = std::result::Result<T, EditorError>;
pub const CATALOG: &str = include_str!("../../resources/model_catalog.json");
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Resource {
    name: String,
    #[serde(default)]
    folder: String,
    size_bytes: u64,
    sha256: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Entry {
    pub id: String,
    pub version: String,
    display_name: String,
    group: String,
    source: String,
    size_bytes: u64,
    installed_bytes: u64,
    min_ram_mb: u64,
    capability: Vec<String>,
    platforms: Vec<String>,
    files: Vec<Resource>,
    #[serde(rename = "codeTrust")]
    trust: String,
    #[serde(flatten)]
    info: BTreeMap<String, Value>,
}
fn error(code: &str, msg: &str) -> EditorError {
    EditorError::new(code, 409, msg)
}
fn denied() -> EditorError {
    EditorError::new(
        "MODEL_AUTHORIZATION_REQUIRED",
        403,
        "请在桌面模型中心核对来源并单独确认本次操作",
    )
}
fn cancelled() -> EditorError {
    error("MODEL_CANCELLED", "操作已撤销，未派发后续步骤")
}
fn network() -> EditorError {
    error(
        "MODEL_DOWNLOAD_INTERRUPTED",
        "传输未完成，已保留可续传部分，请检查网络后重新确认",
    )
}
fn invalid() -> EditorError {
    error("MODEL_INVALID_CATALOG", "资源清单或文件路径无效")
}
fn busy() -> EditorError {
    error("MODEL_BUSY", "当前版本正在使用，请稍后重试")
}
fn catalog() -> Result<Vec<Entry>> {
    let entries: Vec<Entry> = serde_json::from_str(CATALOG).map_err(|_| invalid())?;
    for e in &entries {
        ws::checked_id(&e.id)?;
        ws::checked_id(&e.version)?;
        let mut names = std::collections::BTreeSet::new();
        if e.trust != "data-only"
            || e.files.is_empty()
            || e.files.iter().map(|f| f.size_bytes).sum::<u64>() != e.size_bytes
            || e.installed_bytes != e.size_bytes
            || e.version.len() != 40
            || !allowed(&Url::parse(&e.source).map_err(|_| invalid())?)
        {
            return Err(invalid());
        }
        for f in &e.files {
            if f.size_bytes == 0
                || f.sha256.len() != 64
                || !f.sha256.bytes().all(|b| b.is_ascii_hexdigit())
                || !names.insert(&f.name)
                || !f
                    .name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                || !matches!(
                    Path::new(&f.name).extension().and_then(|s| s.to_str()),
                    Some("onnx" | "txt")
                )
                || !matches!(f.folder.as_str(), "" | "PP-OCRv4/")
            {
                return Err(invalid());
            }
        }
    }
    Ok(entries)
}
fn allowed(u: &Url) -> bool {
    u.scheme() == "https"
        && u.username().is_empty()
        && u.password().is_none()
        && u.port_or_known_default() == Some(443)
        && matches!(
            u.host_str(),
            Some(
                "huggingface.co"
                    | "cdn-lfs.huggingface.co"
                    | "cdn-lfs.hf.co"
                    | "cas-bridge.xethub.hf.co"
                    | "us.aws.cdn.hf.co"
                    | "us-east-1.aws.cdn.hf.co"
            )
        )
}
fn find(id: &str) -> Result<Entry> {
    catalog()?
        .into_iter()
        .find(|e| e.id == id)
        .ok_or_else(invalid)
}
fn root() -> Result<PathBuf> {
    Ok(editor_data_root()?.join("models"))
}
fn home(base: &Path, e: &Entry) -> PathBuf {
    base.join(&e.id)
}
fn staged(base: &Path, e: &Entry) -> PathBuf {
    home(base, e).join(format!(".stage-{}", e.version))
}
fn installed(base: &Path, e: &Entry) -> PathBuf {
    home(base, e).join(&e.version)
}
fn current(base: &Path, e: &Entry) -> PathBuf {
    home(base, e).join("current.json")
}
fn regular(path: &Path) -> bool {
    !path.is_symlink() && path.is_file()
}
fn complete(dir: &Path, e: &Entry) -> bool {
    !dir.is_symlink()
        && e.files.iter().all(|f| {
            let p = dir.join(&f.name);
            regular(&p) && p.metadata().is_ok_and(|v| v.len() == f.size_bytes)
        })
}
fn selected(base: &Path, e: &Entry) -> bool {
    let ptr = current(base, e);
    regular(&ptr)
        && ws::read::<Value>(&ptr).is_ok_and(|v| v["version"] == e.version)
        && complete(&installed(base, e), e)
}
pub fn query(method: &str, args: &Value) -> Result<Value> {
    if !matches!(method, "model.list" | "model.status") {
        return Err(denied());
    }
    let base = root()?;
    let mut list = vec![];
    for e in catalog()? {
        if method == "model.status" && e.id != required(args, "id")? {
            continue;
        }
        let mut row = json!(e);
        let dir = installed(&base, &e);
        let part = staged(&base, &e);
        let downloaded = e
            .files
            .iter()
            .map(|f| {
                let file = part.join(&f.name);
                let file = if regular(&file) {
                    file
                } else {
                    part.join(format!("{}.part", f.name))
                };
                if regular(&file) {
                    file.metadata()
                        .map(|v| v.len().min(f.size_bytes))
                        .unwrap_or(0)
                } else {
                    0
                }
            })
            .sum::<u64>();
        row["directory"] = json!(dir);
        row["confirmed_for_inference"] = json!(false);
        row["runtime_accepted"] = json!(false);
        row["enabled_scope"] = json!("foreground_once");
        row["background_available"] = json!(false);
        row["installed"] = json!(selected(&base, &e));
        row["downloaded"] = json!(complete(&part, &e) || complete(&dir, &e));
        row["partial_bytes"] = json!(downloaded);
        row["background_enabled"] = json!(false);
        row["pending_removal"] = json!(home(&base, &e).join("remove.pending").is_file());
        row["last_operation"] = json!(recent().lock().unwrap().get(&e.id));
        row["active"] = json!(active().lock().unwrap().get(&e.id));
        row["supported"] = json!(e.platforms.contains(&platform()));
        row["approval_scope"] = json!("单项操作、单次前台任务。撤销后停止继续派发。");
        list.push(row);
    }
    // 候选后端只有说明，不进入可下载清单；应用没有已核验资源时绝不派发。
    let mut pending=vec![];
    for (id,name,group) in [("dpdfnet2-48k","对白降噪 · DPDFNet2","denoise"),("beat-this","节拍与重拍 · Beat This","music"),("clap-music","曲库标签 · CLAP","music")]{
        if method=="model.list"||args["id"]==id{
            pending.push(json!({"id":id,"group":group,"display_name":name,"supported":false,"validation":"pending_evidence","runtime_accepted":false,"background_available":false,"installed":false,"downloaded":false,"confirmed_for_inference":false,"active":null,"capability":[],"reason":"模型文件与收益待独立验收，尚未开放下载或推理"}));
        }
    }
    if method == "model.status" {
        return list.pop().or_else(||pending.pop()).ok_or_else(invalid);
    }
    Ok(json!({"groups":["speech","vision","denoise","music"],"items":list,"pending":pending}))
}
fn platform() -> String {
    format!("{}-{}", std::env::consts::OS, std::env::consts::ARCH)
}
fn active() -> &'static Mutex<BTreeMap<String, Value>> {
    static MAP: OnceLock<Mutex<BTreeMap<String, Value>>> = OnceLock::new();
    MAP.get_or_init(Default::default)
}
fn lease(path: &Path) -> Result<File> {
    ws::dir(path.parent().ok_or_else(invalid)?)?;
    if path.is_symlink() {
        return Err(invalid());
    }
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(ws::io_error)?;
    file.try_lock().map_err(|_| busy())?;
    Ok(file)
}
fn epoch(base: &Path, e: &Entry) -> Result<String> {
    let p = home(base, e).join("epoch.json");
    if !p.exists() {
        Ok(String::new())
    } else {
        ws::read(&p)
    }
}
/// 对话框显示前只允许取得请求号，不具备文件或推理操作能力。
pub(crate) struct PendingApproval(Approval);
impl PendingApproval {
    pub(crate) fn job_id(&self) -> String {
        self.0.job.clone()
    }
    pub(crate) fn decide(self, approved: bool, method: &str, args: &Value) -> Result<Approval> {
        let a = self.0;
        if !approved
            || a.method != method
            || ws::digest(args)? != a.params
            || a.started.elapsed() > Duration::from_secs(300)
        {
            return Err(denied());
        }
        if epoch(&a.base, &a.e)? != a.epoch {
            return Err(cancelled());
        }
        Ok(a)
    }
}
pub(crate) struct Approval {
    consumed: AtomicBool,
    base: PathBuf,
    e: Entry,
    method: String,
    epoch: String,
    started: Instant,
    job: String,
    params: String,
}
impl Approval {
    pub(crate) fn check(&self) -> Result<()> {
        if epoch(&self.base, &self.e)? != self.epoch
            || home(&self.base, &self.e).join("remove.pending").exists()
        {
            return Err(cancelled());
        }
        Ok(())
    }
    // 网络无响应时也须能撤销，不能等整个 HTTP 超时后才停止调度。
    async fn wait<T>(&self, work: impl std::future::Future<Output = T>) -> Result<T> {
        self.check()?;
        tokio::pin!(work);
        loop {
            tokio::select! {
                result=&mut work=>{self.check()?;return Ok(result)}
                _=tokio::time::sleep(Duration::from_millis(100))=>self.check()?,
            }
        }
    }
    fn progress(&self, done: u64) -> Value {
        json!({"id":self.e.id,"job_id":self.job,"operation":self.method,"completed_bytes":done,"total_bytes":self.e.size_bytes})
    }
    fn audit(&self, status: &str) -> Result<()> {
        let folder = home(&self.base, &self.e).join("audit");
        ws::dir(&folder)?;
        ws::write(
            &folder.join(format!("{}-{status}.json", self.job)),
            &json!({"job_id":self.job,"operation":self.method,"version":self.e.version,
        "at":super::model::now_iso(),"status":status,"scope":self.params}),
        )
    }
}
/// 准备待确认的请求，回环参数和工程 JSON 均不能携带授权。
pub(crate) fn prepare(method: &str, args: &Value) -> Result<(PendingApproval, String)> {
    let e = find(required(args, "id")?)?;
    let base = root()?;
    if !e.platforms.contains(&platform()) {
        return Err(error("MODEL_UNSUPPORTED", "当前平台未列入该能力清单"));
    }
    let label = match method {
        "model.download" => "下载并校验（仅清单中的 HTTPS 源与受控分发节点）",
        "model.install" => "安装已验证的数据文件（不联网）",
        "model.remove" => "卸载所选版本并清理该版本暂存文件，保留素材与人工结果",
        "model.cancel" => "撤销在途授权，停止后续处理",
        "model.enable" => {
            let op = required(args, "operation")?;
            if !e.capability.iter().any(|v| v == op)
                || args.get("background").is_some_and(|v| v != false)
                || args["expected_revision"].as_u64().is_none()
                || args["expected_write_seq"].as_u64().is_none()
                || args["start_ms"]
                    .as_u64()
                    .zip(args["end_ms"].as_u64())
                    .is_none_or(|(a, b)| b <= a || b - a > 30000)
                || (op == "speech.align" && required(args, "text")?.chars().count() > 2048)
                || (op == "layout.detect"
                    && required(args, "clip_id")?.chars().any(char::is_control))
                || required(args, "source_version")?.len() != 64
                || ["expected_project_id", "media_id"].iter().any(|k| {
                    args[k].as_str().is_none_or(|s| {
                        s.is_empty() || s.len() > 180 || s.chars().any(char::is_control)
                    })
                })
            {
                return Err(denied());
            }
            "仅为所示区间加载并前台推理一次，不上传、不启用后台任务"
        }
        _ => return Err(denied()),
    };
    let text=format!("{} · {}\n{}\n用途：{}\n来源：{} @ {}\n下载 {:.2} MB，安装 {:.2} MB，建议可用内存 {} MB\n目录：{}\n依赖：无共享文件。{}\n本次{}\n可在本地模型中心撤销。是否确认？",
   e.display_name,e.version,label,e.capability.join(" / "),e.source,e.version,e.size_bytes as f64/1e6,
   e.installed_bytes as f64/1e6,e.min_ram_mb,installed(&base,&e).display(),e.info["license"].as_str().unwrap_or("许可待核"),
   if method=="model.enable"{format!("{}，工程 {}（r{}），素材 {}，源区间 {}–{} ms",required(args,"operation")?,required(args,"expected_project_id")?,args["expected_revision"],required(args,"media_id")?,args["start_ms"],args["end_ms"])}else{format!("只授权当前操作，预计卸载可释放 {:.2} MB",if selected(&base,&e){e.installed_bytes as f64/1e6}else{0.})});
    let generation = epoch(&base, &e)?;
    Ok((
        PendingApproval(Approval {
            consumed: AtomicBool::new(false),
            base,
            e,
            epoch: generation,
            method: method.into(),
            started: Instant::now(),
            job: uuid::Uuid::new_v4().to_string(),
            params: ws::digest(args)?,
        }),
        text,
    ))
}
fn reserve(base: &Path, e: &Entry, free: u64) -> Result<()> {
    let part = staged(base, e);
    let recorded = e
        .files
        .iter()
        .map(|r| {
            let file = part.join(&r.name);
            let temp = if regular(&file) {
                file
            } else {
                part.join(format!("{}.part", r.name))
            };
            temp.metadata()
                .map(|v| v.len().min(r.size_bytes))
                .unwrap_or(0)
        })
        .sum::<u64>();
    if free
        < e.size_bytes
            .saturating_sub(recorded)
            .saturating_add(8 << 20)
    {
        return Err(error("DISK_FULL", "模型目录空间不足"));
    }
    Ok(())
}
fn verify(file: &Path, r: &Resource) -> Result<()> {
    if !regular(file)
        || file.metadata().map_err(ws::io_error)?.len() != r.size_bytes
        || super::delivery::fingerprint(file)? != r.sha256
    {
        return Err(error(
            "MODEL_CHECKSUM_MISMATCH",
            "资源长度或摘要不符，无法使用",
        ));
    }
    Ok(())
}
fn quarantine(path: &Path) -> Result<()> {
    if path.exists() {
        let dir = path.parent().ok_or_else(invalid)?.join(".invalid");
        ws::dir(&dir)?;
        fs::rename(path, dir.join(uuid::Uuid::new_v4().to_string())).map_err(ws::io_error)?;
    }
    Ok(())
}

/// 独立于网络传输的续传状态机。只接受完整的剩余字节范围，弱 ETag 不用于续传。
struct Transfer<'a> {
    resource: &'a Resource,
    tmp: PathBuf,
    final_path: PathBuf,
    tag: PathBuf,
}
impl<'a> Transfer<'a> {
    fn new(dir: &Path, r: &'a Resource) -> Result<Self> {
        ws::dir(dir)?;
        let tmp = dir.join(format!("{}.part", r.name));
        let tag = dir.join(format!("{}.etag", r.name));
        let final_path = dir.join(&r.name);
        if [&tmp, &tag, &final_path].iter().any(|p| p.is_symlink()) {
            return Err(invalid());
        }
        Ok(Self {
            resource: r,
            tmp,
            final_path,
            tag,
        })
    }
    fn resume(&self) -> Result<(u64, String)> {
        let len = if regular(&self.tmp) {
            self.tmp.metadata().map_err(ws::io_error)?.len()
        } else {
            0
        };
        if len == 0 || len >= self.resource.size_bytes || !self.tag.is_file() {
            return Ok((0, String::new()));
        }
        let tag: String = ws::read(&self.tag)?;
        if !tag.starts_with('"') || !tag.ends_with('"') {
            return Ok((0, String::new()));
        }
        Ok((len, tag))
    }
    fn begin(&self, status: u16, etag: &str, range: &str, len: Option<u64>) -> Result<(File, u64)> {
        let (old, tag) = self.resume()?;
        let size = self.resource.size_bytes;
        let from = match status {
            200 if range.is_empty() => 0,
            206 if old > 0
                && etag == tag
                && range == format!("bytes {old}-{}/{size}", size - 1) =>
            {
                old
            }
            206 | 412 | 416 => {
                ws::write(&self.tag, &"")?;
                return Err(error(
                    "MODEL_RANGE_CHANGED",
                    "续传版本或字节范围变化，请从头重新下载",
                ));
            }
            _ => return Err(network()),
        };
        if len.is_some_and(|v| v != size - from) {
            return Err(network());
        }
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(from == 0)
            .append(from > 0)
            .open(&self.tmp)
            .map_err(ws::io_error)?;
        ws::write(&self.tag, &etag)?;
        Ok((file, from))
    }
    fn append(&self, file: &mut File, at: &mut u64, chunk: &[u8]) -> Result<()> {
        let next = at.checked_add(chunk.len() as u64).ok_or_else(invalid)?;
        if next > self.resource.size_bytes {
            return Err(error("MODEL_SIZE_EXCEEDED", "响应超出清单长度"));
        }
        file.write_all(chunk).map_err(ws::io_error)?;
        *at = next;
        Ok(())
    }
    fn finish(&self, approval: &Approval) -> Result<()> {
        approval.check()?;
        if self.tmp.metadata().map_err(ws::io_error)?.len() < self.resource.size_bytes {
            return Err(network());
        }
        if let Err(e) = verify(&self.tmp, self.resource) {
            quarantine(&self.tmp)?;
            return Err(e);
        }
        let _policy = approval.commit_guard()?;
        fs::rename(&self.tmp, &self.final_path).map_err(ws::io_error)?;
        Ok(())
    }
}

async fn download(a: &Approval, proxy: Option<&Url>, emit: &impl Fn(Value)) -> Result<Value> {
    let e = &a.e;
    let dir = staged(&a.base, e);
    let _writer = lease(&home(&a.base, e).join("transfer.lock"))?;
    let _bandwidth = lease(&a.base.join("network.lock"))?;
    ws::dir(&dir)?;
    reserve(&a.base, e, super::queue::available(&dir)?)?;
    let base = a.base.clone();
    let entry = e.clone();
    let generation = a.epoch.clone();
    let client = super::cloud::http_client_builder(&e.source, proxy, 300)?
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() < 5
                && allowed(attempt.url())
                && epoch(&base, &entry).is_ok_and(|v| v == generation)
                && !home(&base, &entry).join("remove.pending").exists()
            {
                attempt.follow()
            } else {
                attempt.stop()
            }
        }))
        .build()
        .map_err(|_| network())?;
    let mut done = 0;
    let mut bytes = 0u64;
    let now = Instant::now();
    for r in &e.files {
        a.check()?;
        let t = Transfer::new(&dir, r)?;
        if t.final_path.exists() {
            if verify(&t.final_path, r).is_ok() {
                done += r.size_bytes;
                continue;
            }
            quarantine(&t.final_path)?;
        }
        if t.tmp.metadata().is_ok_and(|v| v.len() >= r.size_bytes) {
            t.finish(a)?;
            done += r.size_bytes;
            continue;
        }
        let (offset, tag) = t.resume()?;
        let url = format!("{}/resolve/{}/{}{}", e.source, e.version, r.folder, r.name);
        let mut req = client.get(url).header("Accept-Encoding", "identity");
        if offset > 0 {
            req = req
                .header("Range", format!("bytes={offset}-"))
                .header("If-Range", tag);
        }
        a.check()?;
        let mut response = a.wait(req.send()).await?.map_err(|_| network())?;
        a.check()?;
        let header = |name: &str| {
            response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
        };
        if !matches!(header("Content-Encoding"), "" | "identity") {
            return Err(network());
        }
        if response.status().as_u16() == 200 && offset > 0 {
            let remaining = super::queue::available(&dir)?;
            if remaining.saturating_add(offset) < r.size_bytes.saturating_add(8 << 20) {
                return Err(error("DISK_FULL", "整包响应所需空间不足"));
            }
        }
        let (mut stream, mut n) = t.begin(
            response.status().as_u16(),
            header("ETag"),
            header("Content-Range"),
            response.content_length(),
        )?;
        let mut last = Instant::now();
        loop {
            a.check()?;
            let Some(chunk) = a.wait(response.chunk()).await?.map_err(|_| network())? else {
                break;
            };
            a.check()?;
            t.append(&mut stream, &mut n, &chunk)?;
            bytes += chunk.len() as u64;
            let budget = Duration::from_secs_f64(bytes as f64 / (12. * 1024. * 1024.));
            if budget > now.elapsed() {
                a.wait(tokio::time::sleep(budget.saturating_sub(now.elapsed())))
                    .await?
            }
            if last.elapsed() >= Duration::from_millis(200) {
                emit(a.progress(done + n));
                last = Instant::now();
            }
        }
        a.check()?;
        stream.sync_all().map_err(ws::io_error)?;
        drop(stream);
        t.finish(a)?;
        done += r.size_bytes;
        emit(a.progress(done));
    }
    a.check()?;
    Ok(json!({"status":"downloaded","bytes":done}))
}
fn install(a: &Approval) -> Result<Value> {
    let e = &a.e;
    let dir = home(&a.base, e);
    let _write = lease(&dir.join("transfer.lock"))?;
    let _session = lease(&dir.join("in-use.lock"))?;
    let src = staged(&a.base, e);
    let dest = installed(&a.base, e);
    if dest.is_symlink() || src.is_symlink() {
        return Err(invalid());
    }
    let published = complete(&dest, e);
    let source = if published { &dest } else { &src };
    for r in &e.files {
        a.check()?;
        let file = source.join(&r.name);
        if let Err(err) = verify(&file, r) {
            if source == &src {
                quarantine(&file)?;
            }
            return Err(err);
        }
    }
    // 耗时的校验在锁外进行。文件发布和指针切换共用同一个授权边界。
    let _policy = a.commit_guard()?;
    if !published {
        // 只发布已验证的数据文件。ETag、隔离件和任何未登记文件都不得进入安装目录。
        // 上传中断或卸载后目录内可能仍有人工文件，仅处理清单中的文件。
        let tmp = if !dest.exists() {
            Some(
                tempfile::Builder::new()
                    .prefix(".install-")
                    .tempdir_in(&dir)
                    .map_err(ws::io_error)?,
            )
        } else {
            None
        };
        let target = tmp.as_ref().map_or(dest.as_path(), |d| d.path());
        for r in &e.files {
            let path = target.join(&r.name);
            if path.try_exists().map_err(ws::io_error)? {
                verify(&path, r)?;
            } else {
                fs::hard_link(src.join(&r.name), &path).map_err(ws::io_error)?;
            }
        }
        if let Some(tmp) = tmp {
            fs::rename(tmp.path(), &dest).map_err(ws::io_error)?;
            let _ = tmp.keep();
        }
    }
    ws::write(
        &current(&a.base, e),
        &json!({"version":e.version,"catalog":ws::hash(CATALOG.as_bytes())}),
    )?;
    if !published {
        for r in &e.files {
            if let Err(err) = fs::remove_file(src.join(&r.name)) {
                eprintln!("已安装，暂存副本待回收：{}", err.kind());
            }
        }
    }
    Ok(json!({"status":"installed","enabled":false}))
}
fn remove_idle(base: &Path, e: &Entry) -> Result<Value> {
    let dir = home(base, e);
    let pending = dir.join("remove.pending");
    let mut locks = vec![];
    for name in ["transfer.lock", "in-use.lock"] {
        match lease(&dir.join(name)) {
            Ok(guard) => locks.push(guard),
            Err(e) if e.code == "MODEL_BUSY" => return Ok(json!({"status":"pending_removal"})),
            Err(e) => return Err(e),
        }
    }
    let _policy = ws::lock(&dir.join("policy.lock"))?;
    if !pending.is_file() || ws::read::<String>(&pending)? != e.version {
        return Err(denied());
    }
    let mut files = Vec::new();
    let version = installed(base, e);
    let staging = staged(base, e);
    if version.is_symlink() || staging.is_symlink() {
        return Err(invalid());
    }
    for r in &e.files {
        files.extend([
            version.join(&r.name),
            staging.join(&r.name),
            staging.join(format!("{}.part", r.name)),
            staging.join(format!("{}.etag", r.name)),
        ]);
    }
    let quarantine = staging.join(".invalid");
    if quarantine.is_symlink() {
        return Err(invalid());
    }
    if quarantine.is_dir() {
        for item in fs::read_dir(&quarantine).map_err(ws::io_error)? {
            let item = item.map_err(ws::io_error)?;
            if item
                .file_name()
                .to_str()
                .is_some_and(|n| uuid::Uuid::parse_str(n).is_ok())
            {
                files.push(item.path())
            }
        }
    }
    if files.iter().any(|p| p.is_symlink() || p.is_dir()) {
        return Err(invalid());
    }
    let ptr = current(base, e);
    if regular(&ptr) && ws::read::<Value>(&ptr)?["version"] == e.version {
        fs::remove_file(ptr).map_err(ws::io_error)?
    }
    for path in files {
        if regular(&path) {
            fs::remove_file(path).map_err(ws::io_error)?;
        }
    }
    for folder in [quarantine, staging, version] {
        if let Err(err) = fs::remove_dir(folder) {
            if !matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
            ) {
                return Err(ws::io_error(err));
            }
        }
    }
    fs::remove_file(&pending).map_err(ws::io_error)?;
    Ok(json!({"status":"removed"}))
}
fn revoke(a: &Approval) -> Result<Value> {
    let dir = home(&a.base, &a.e);
    let lock = ws::lock(&dir.join("policy.lock"))?;
    if epoch(&a.base, &a.e)? != a.epoch {
        return Err(cancelled());
    }
    ws::write(&dir.join("epoch.json"), &uuid::Uuid::new_v4().to_string())?;
    if a.method == "model.remove" {
        ws::write(&dir.join("remove.pending"), &a.e.version)?;
        drop(lock);
        return remove_idle(&a.base, &a.e);
    }
    Ok(json!({"status":"revoked"}))
}
struct Running<'a>(&'a Approval);
impl Drop for Running<'_> {
    fn drop(&mut self) {
        let a = self.0;
        active().lock().unwrap().remove(&a.e.id);
        if home(&a.base, &a.e).join("remove.pending").is_file() {
            if let Err(e) = remove_idle(&a.base, &a.e) {
                eprintln!("延迟卸载待重试：{}", e.code);
            }
        }
    }
}
fn start(a: &Approval) -> Result<Running<'_>> {
    if a.started.elapsed() > Duration::from_secs(300) || a.consumed.swap(true, Ordering::AcqRel) {
        return Err(denied());
    }
    a.check()?;
    let mut map = active().lock().unwrap();
    if map.contains_key(&a.e.id) {
        return Err(busy());
    }
    a.audit("authorized")?;
    map.insert(a.e.id.clone(), a.progress(0));
    Ok(Running(a))
}
pub(crate) async fn perform(
    a: Approval,
    proxy: Option<Url>,
    emit: impl Fn(Value),
) -> Result<Value> {
    ws::dir(&home(&a.base, &a.e))?;
    if a.started.elapsed() > Duration::from_secs(300) {
        return Err(denied());
    }
    let result = if matches!(a.method.as_str(), "model.cancel" | "model.remove") {
        a.audit("authorized")?;
        revoke(&a)
    } else {
        let _running = start(&a)?;
        match a.method.as_str() {
            "model.download" => download(&a, proxy.as_ref(), &emit).await,
            "model.install" => install(&a),
            _ => Err(denied()),
        }
    };
    a.audit(if result.is_ok() {
        "completed"
    } else {
        "failed"
    })?;
    result
}
// 只允许在清单支持的平台做显式前台分析。资源信息不可读时不启动。
fn check_memory(min_mb: u64) -> Result<()> {
    let low = || {
        error(
            "MODEL_MEMORY_LIMIT",
            "系统可用资源不足或无法核实，请关闭其他任务后重试",
        )
    };
    #[cfg(target_os = "macos")]
    {
        let read = |name: &str| -> Option<u64> {
            let out = std::process::Command::new("/usr/sbin/sysctl")
                .args(["-n", name])
                .output()
                .ok()?;
            if !out.status.success() {
                return None;
            }
            String::from_utf8(out.stdout).ok()?.trim().parse().ok()
        };
        if read("hw.memsize").ok_or_else(low)? < min_mb * 1_000_000
            || read("kern.memorystatus_vm_pressure_level").is_some_and(|v| v > 1)
        {
            return Err(low());
        }
    }
    #[cfg(windows)]
    {
        #[repr(C)]
        struct Memory {
            length: u32,
            load: u32,
            total: u64,
            available: u64,
            rest: [u64; 5],
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GlobalMemoryStatusEx(memory: *mut Memory) -> i32;
        }
        let mut m = Memory {
            length: std::mem::size_of::<Memory>() as u32,
            load: 0,
            total: 0,
            available: 0,
            rest: [0; 5],
        };
        // SAFETY: 结构与 MEMORYSTATUSEX 同布局，调用期间内存可写。
        if unsafe { GlobalMemoryStatusEx(&mut m) } == 0 || m.available < min_mb * 1_000_000 {
            return Err(low());
        }
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = min_mb;
        return Err(low());
    }
    #[cfg(any(target_os = "macos", windows))]
    Ok(())
}
pub(crate) fn with_session<T>(
    a: &Approval,
    args: &Value,
    run: impl FnOnce(&Path, &Approval) -> Result<T>,
) -> Result<T> {
    if a.method != "model.enable"
        || ws::digest(args)? != a.params
        || !a.e.capability.iter().any(|v| args["operation"] == *v)
    {
        return Err(denied());
    }
    a.check()?;
    if !selected(&a.base, &a.e) {
        return Err(error("MODEL_NOT_INSTALLED", "请先独立授权下载、校验和安装"));
    }
    let _running = start(&a)?;
    let result = (|| {
        check_memory(a.e.min_ram_mb)?;
        let _machine = lease(&a.base.join("foreground.lock"))?;
        let _family = lease(&a.base.join(format!("{}.lock", a.e.group)))?;
        let _in_use = lease(&home(&a.base, &a.e).join("in-use.lock"))?;
        if !selected(&a.base, &a.e) {
            return Err(cancelled());
        }
        let folder = installed(&a.base, &a.e);
        for r in &a.e.files {
            a.check()?;
            verify(&folder.join(&r.name), r)?;
        }
        a.check()?;
        let result = run(&folder, &a)?;
        a.check()?;
        Ok(result)
    })();
    a.audit(if result.is_ok() {
        "completed"
    } else {
        "failed"
    })?;
    result
}
impl Approval {
    pub(crate) fn commit_guard(&self) -> Result<File> {
        let policy = ws::lock(&home(&self.base, &self.e).join("policy.lock"))?;
        self.check()?;
        Ok(policy)
    }
    pub(crate) fn identity(&self) -> String {
        format!("{}@{}:tract-onnx", self.e.id, self.e.version)
    }
}

fn recent() -> &'static Mutex<BTreeMap<String, Value>> {
    static RECENT: OnceLock<Mutex<BTreeMap<String, Value>>> = OnceLock::new();
    RECENT.get_or_init(Default::default)
}
pub(crate) fn remember(id: &Value, payload: &Value) {
    if let Some(key) = id.as_str() {
        recent()
            .lock()
            .unwrap()
            .insert(key.to_owned(), payload.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const BYTES: &[u8] = b"synthetic bytes only";
    fn sample() -> Entry {
        let mut e = catalog().unwrap().remove(0);
        e.id = "fixture".into();
        e.version = "v2".into();
        e.files = vec![Resource {
            name: "sample.bin".into(),
            folder: String::new(),
            size_bytes: BYTES.len() as u64,
            sha256: ws::hash(BYTES),
        }];
        e.size_bytes = BYTES.len() as u64;
        e.installed_bytes = e.size_bytes;
        e
    }
    fn ticket(root: &Path, e: &Entry, method: &str) -> Approval {
        Approval {
            consumed: AtomicBool::new(false),
            base: root.into(),
            e: e.clone(),
            method: method.into(),
            epoch: epoch(root, e).unwrap(),
            started: Instant::now(),
            job: uuid::Uuid::new_v4().to_string(),
            params: "fixture".into(),
        }
    }
    #[test]
    fn catalog_is_data_only_and_caller_cannot_grant_or_inject_source() {
        let entries = catalog().unwrap();
        assert_eq!(entries.len(), 2);
        assert!(!allowed(
            &Url::parse("https://huggingface.co.example.invalid/redirect").unwrap()
        ));
        assert!(!allowed(&Url::parse("http://huggingface.co/file").unwrap()));
        for op in [
            "model.download",
            "model.install",
            "model.enable",
            "model.remove",
        ] {
            assert_eq!(
                query(op, &json!({"confirm":true})).unwrap_err().code,
                "MODEL_AUTHORIZATION_REQUIRED"
            );
        }
        assert!(find("../outside").is_err());
    }
    #[test]
    fn synthetic_transfer_resume_range_etag_reset_and_corruption() {
        let dir = tempfile::tempdir().unwrap();
        let e = sample();
        let r = &e.files[0];
        let t = Transfer::new(dir.path(), r).unwrap();
        let size = r.size_bytes;
        let a = "\"a\"";
        let b = "\"b\"";
        let (mut stream, mut at) = t.begin(200, a, "", Some(size)).unwrap();
        t.append(&mut stream, &mut at, &BYTES[..5]).unwrap();
        drop(stream);
        assert!(t.finish(&ticket(dir.path(), &e, "model.download")).is_err());
        assert_eq!(t.resume().unwrap(), (5, a.into()));
        let range = format!("bytes 5-{}/{size}", size - 1);
        assert!(t.begin(206, a, "bytes 1-4/5", Some(4)).is_err());
        let (mut stream, mut at) = t.begin(200, a, "", Some(size)).unwrap();
        t.append(&mut stream, &mut at, &BYTES[..5]).unwrap();
        drop(stream);
        assert_eq!(
            t.begin(206, b, &range, Some(size - 5)).unwrap_err().code,
            "MODEL_RANGE_CHANGED"
        );
        assert_eq!(t.resume().unwrap().0, 0);
        let (mut stream, mut at) = t.begin(200, b, "", None).unwrap();
        t.append(&mut stream, &mut at, &BYTES[..5]).unwrap();
        drop(stream);
        assert!(t.begin(200, a, "", Some(size + 1)).is_err());
        let (mut stream, mut at) = t.begin(206, b, &range, Some(size - 5)).unwrap();
        assert_eq!(at, 5);
        t.append(&mut stream, &mut at, &BYTES[5..]).unwrap();
        drop(stream);
        t.finish(&ticket(dir.path(), &e, "model.download")).unwrap();
        assert_eq!(fs::read(&t.final_path).unwrap(), BYTES);
        let (mut stream, mut at) = t.begin(200, b, "", Some(size)).unwrap();
        t.append(&mut stream, &mut at, &BYTES[..5]).unwrap();
        drop(stream);
        let (mut stream, mut at) = t.begin(200, a, "", Some(size)).unwrap();
        assert_eq!(at, 0);
        let mut bad = BYTES.to_vec();
        bad[2] ^= 1;
        t.append(&mut stream, &mut at, &bad).unwrap();
        drop(stream);
        assert_eq!(
            t.finish(&ticket(dir.path(), &e, "model.download"))
                .unwrap_err()
                .code,
            "MODEL_CHECKSUM_MISMATCH"
        );
        assert!(!t.tmp.exists());
        assert_eq!(fs::read(&t.final_path).unwrap(), BYTES);
    }
    #[test]
    fn synthetic_install_is_atomic_exclusive_revocable_and_defers_removal() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path();
        let e = sample();
        let stage = staged(base, &e);
        ws::dir(&stage).unwrap();
        let lock = lease(&home(base, &e).join("transfer.lock")).unwrap();
        let other = home(base, &e).join("transfer.lock");
        assert!(std::thread::spawn(move || lease(&other).is_err())
            .join()
            .unwrap());
        drop(lock);
        assert_eq!(reserve(base, &e, 1).unwrap_err().code, "DISK_FULL");
        ws::write(&current(base, &e), &json!({"version":"v1"})).unwrap();
        fs::write(stage.join("sample.bin"), b"wrong").unwrap();
        assert!(install(&ticket(base, &e, "model.install")).is_err());
        assert_eq!(
            ws::read::<Value>(&current(base, &e)).unwrap()["version"],
            "v1"
        );
        fs::write(stage.join("sample.bin"), BYTES).unwrap();
        install(&ticket(base, &e, "model.install")).unwrap();
        assert!(selected(base, &e));
        assert_eq!(fs::read_dir(installed(base, &e)).unwrap().count(), 1);
        assert!(stage.join(".invalid").is_dir());
        let pending = ticket(base, &e, "model.enable");
        revoke(&ticket(base, &e, "model.cancel")).unwrap();
        assert_eq!(pending.check().unwrap_err().code, "MODEL_CANCELLED");
        let current_job = ticket(base, &e, "model.enable");
        let running = start(&current_job).unwrap();
        let in_use = lease(&home(base, &e).join("in-use.lock")).unwrap();
        assert_eq!(
            revoke(&ticket(base, &e, "model.remove")).unwrap()["status"],
            "pending_removal"
        );
        assert!(selected(base, &e));
        assert!(current_job.check().is_err());
        drop(in_use);
        drop(running);
        assert!(!installed(base, &e).exists());
    }

    #[test]
    fn audit_rejected_resume_never_repeats_invalid_range() {
        let dir = tempfile::tempdir().unwrap();
        let e = sample();
        let r = &e.files[0];
        let t = Transfer::new(dir.path(), r).unwrap();
        let (mut stream, mut at) = t.begin(200, "\"a\"", "", Some(r.size_bytes)).unwrap();
        t.append(&mut stream, &mut at, &BYTES[..4]).unwrap();
        drop(stream);
        assert!(t.begin(416, "", "bytes */0", None).is_err());
        assert_eq!(t.resume().unwrap().0, 0);
        assert_eq!(fs::read(&t.tmp).unwrap(), BYTES[..4]);
    }
    #[test]
    fn audit_revoke_does_not_discard_unmanaged_data() {
        let dir = tempfile::tempdir().unwrap();
        let e = sample();
        let base = dir.path();
        let stage = staged(base, &e);
        ws::dir(&stage).unwrap();
        fs::write(stage.join("sample.bin"), BYTES).unwrap();
        install(&ticket(base, &e, "model.install")).unwrap();
        let note = installed(base, &e).join("personal-note.txt");
        fs::write(&note, b"synthetic note").unwrap();
        revoke(&ticket(base, &e, "model.remove")).unwrap();
        assert!(note.is_file(), "手工文件必须保留");
        assert!(!selected(base, &e));
        assert!(!installed(base, &e).join("sample.bin").exists());
    }
    #[test]
    fn audit_resume_cannot_overwrite_a_stale_approval() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let e = sample();
        let old = ticket(base, &e, "model.remove");
        revoke(&ticket(base, &e, "model.cancel")).unwrap();
        let stage = staged(base, &e);
        ws::dir(&stage).unwrap();
        fs::write(stage.join("sample.bin"), BYTES).unwrap();
        install(&ticket(base, &e, "model.install")).unwrap();
        assert!(revoke(&old).is_err());
        assert!(selected(base, &e));
    }

    #[test]
    fn audit_declined_expired_or_mismatched_prompt_cannot_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut e = sample();
        e.id = "pending-fixture".into();
        let method = "model.download";
        let args = json!({"id":e.id});
        let pending = || {
            let mut a = ticket(dir.path(), &e, method);
            a.params = ws::digest(&args).unwrap();
            PendingApproval(a)
        };
        assert!(pending().decide(false, method, &args).is_err());
        assert!(pending().decide(true, "model.install", &args).is_err());
        assert!(pending()
            .decide(true, method, &json!({"id":"other"}))
            .is_err());
        let mut expired = pending();
        expired.0.started -= Duration::from_secs(301);
        assert!(expired.decide(true, method, &args).is_err());
        assert!(!home(dir.path(), &e).exists());
        let a = pending().decide(true, method, &args).unwrap();
        drop(start(&a).unwrap());
        assert!(start(&a).is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn audit_cancel_stops_a_stalled_transfer_and_prevents_new_dispatch() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let mut e = sample();
        e.id = "stalled-fixture".into();
        let a = ticket(base, &e, "model.download");
        let signal = ticket(base, &e, "model.cancel");
        let slow = async {
            revoke(&signal).unwrap();
            std::future::pending::<()>().await;
        };
        let err = tokio::time::timeout(Duration::from_secs(1), a.wait(slow))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.code, "MODEL_CANCELLED");
        let mut ran = false;
        assert!(a.wait(async { ran = true }).await.is_err());
        assert!(!ran);
    }
}
