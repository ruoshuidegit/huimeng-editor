//! 只读取固定安装元数据，绝不执行宿主命令或加载插件。
use serde_json::{json, Value};
use std::{fs, path::Path};
pub(super) const HOSTS: [(&str, &str, &str); 9] = [
    ("Codex", ".codex", "Codex"),
    ("Claude", ".claude", "Claude"),
    ("Antigravity", ".gemini/config", "Antigravity"),
    ("Cursor", ".cursor", "Cursor"),
    ("WorkBuddy", ".workbuddy", "WorkBuddy"),
    ("Kimi", ".kimi", "Kimi"),
    ("Qwen", ".qwen", "Qwen"),
    ("OpenCode", ".config/opencode", "OpenCode"),
    ("DeepSeek", ".deepseek", "DeepSeek Harness"),
];
fn regular(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= 1024 * 1024)
}
fn clean(root: &Path, rel: &str) -> bool {
    let mut path = root.to_owned();
    Path::new(rel).iter().all(|part| {
        path.push(part);
        !path.is_symlink()
    })
}
fn metadata(root: &Path, app: &str) -> Option<String> {
    let rel = format!("{app}.app/Contents/Info.plist");
    let file = root.join(&rel);
    if !clean(root, &rel) || !regular(&file) {
        return None;
    }
    let info = plist::Value::from_file(file).ok()?;
    let m = info.as_dictionary()?;
    if m.get("CFBundleName")?.as_string()? != app {
        return None;
    }
    let v = m.get("CFBundleShortVersionString")?.as_string()?;
    (v.len() <= 32
        && v.split('.').count() >= 2
        && v.split('.')
            .all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())))
    .then(|| v.into())
}
fn managed(dest: &Path) -> bool {
    let marker = dest.join(".huimeng-cli-managed.json");
    let skill = dest.join("SKILL.md");
    if !regular(&marker) || !regular(&skill) {
        return false;
    }
    let Some(record) = fs::read(marker)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
    else {
        return false;
    };
    if record["product"] != "huimeng-cli" || record["version"].as_str().is_none_or(str::is_empty) {
        return false;
    }
    match record.get("skill_sha256") {
        None => true, // 未登记摘要的旧安装包仍可识别。
        Some(expected) => fs::read(skill).is_ok_and(|v| expected == &super::workspace::hash(&v)),
    }
}
pub(super) fn hosts(home: &Path, apps: &Path) -> Vec<Value> {
    let user_apps = home.join("Applications");
    let current_home = dirs::home_dir().as_deref() == Some(home);
    HOSTS
        .iter()
        .map(|&(name, dir, app)| {
            let key = match name {
                "Codex" => Some("CODEX_HOME"),
                "Claude" => Some("CLAUDE_CONFIG_DIR"),
                "WorkBuddy" => Some("WORKBUDDY_HOME"),
                _ => None,
            };
            let override_dir = key
                .filter(|_| current_home)
                .and_then(std::env::var_os)
                .filter(|v| !v.is_empty())
                .map(std::path::PathBuf::from);
            let base = override_dir.unwrap_or_else(|| home.join(dir));
            let rel = "skills/huimeng-cli";
            let dest = base.join(rel);
            let safe = base.is_absolute()
                && base
                    .ancestors()
                    .take_while(|v| *v != home)
                    .all(|v| !v.is_symlink())
                && clean(&base, rel);
            let present = safe && base.is_dir();
            let configured = present && managed(&dest);
            let bundle = format!("{app}.app");
            let install = [apps, user_apps.as_path()].into_iter().find(|root| {
                !root.is_symlink() && clean(root, &bundle) && root.join(&bundle).is_dir()
            });
            let version = install.and_then(|root| metadata(root, app));
            json!({
               "host":name,"detected":install.is_some()||present,"installation":install.is_some(),
               "version_verified":version.is_some(),"version":version,
               "skill_configured":configured,"conflict":!safe||dest.exists()&&!configured
            })
        })
        .collect()
}
pub(super) fn label(method: &str) -> Option<&'static str> {
    Some(match method {
        "project.inspect" | "project.summary" => "读取工程",
        "job.start" => "提交作业",
        "draft.apply" => "采纳草案",
        "history.undo" | "draft.undo" => "撤回编辑",
        "clip.reverse" | "clip.freeze_frame" | "clip.trim" | "timeline.plan" => "编辑画面",
        "review.add" | "review.verify" => "审片批注",
        "audio.mix" | "audio.denoise" => "处理声音",
        "export.otio" | "export.fcpxml" | "export.premiere_xml" => "交接工程",
        "render.mp4" | "render.post_finish" => "导出成片",
        "export.jianying" | "export.stems" | "export.clips_zip" => "导出素材",
        _ => return None,
    })
}
