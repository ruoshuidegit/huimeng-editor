import { useCallback, useEffect, useId, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Icon } from "./EditorIcon";
import { buildMediaUrl, formatClock, publicErr, registerMediaHandle } from "./editorTools";
import {
  basenameFromPath,
  ERA_FILTER_OPTIONS,
  formatBackfillSummary,
  formatEraTag,
  formatMoodTag,
  formatRootPolicyLabel,
  formatVocalClassLabel,
  MOOD_FILTER_OPTIONS,
  previewSeekMsForEntry,
  VOCAL_FILTER_OPTIONS,
  type LibraryRootSummary,
  type LocalLibraryBackfillResponse,
  type LocalLibrarySearchResponse,
  type LocalLibraryStatus,
  type LocalSoundEntry,
  type LocalVocalFilter,
} from "./localLibraryModel";
import "./LocalMusicLibraryPage.css";

const SEARCH_LIMIT = 60;

export interface LocalMusicLibraryPageProps {
  mediaBaseUrl: string;
  mediaToken: string;
  status: LocalLibraryStatus | null;
  loadingStatus: boolean;
  onStatusChange: (next: LocalLibraryStatus) => void;
  onLibraryMutated?: () => void;
  onNotifyOk: (msg: string) => void;
  onNotifyError: (msg: string) => void;
}

export default function LocalMusicLibraryPage({
  mediaBaseUrl,
  mediaToken,
  status,
  loadingStatus,
  onStatusChange,
  onLibraryMutated,
  onNotifyOk,
  onNotifyError,
}: LocalMusicLibraryPageProps) {
  const searchId = useId();
  const moodId = useId();
  const eraId = useId();

  const [query, setQuery] = useState("");
  const [vocalFilter, setVocalFilter] = useState<LocalVocalFilter>("all");
  const [moodFilter, setMoodFilter] = useState("");
  const [eraFilter, setEraFilter] = useState("");
  const [items, setItems] = useState<LocalSoundEntry[]>([]);
  const [searchLoading, setSearchLoading] = useState(false);
  const [searchError, setSearchError] = useState("");
  const [actionBusy, setActionBusy] = useState<string | null>(null);
  const [backfillNote, setBackfillNote] = useState("");
  const [confirmRemoveRoot, setConfirmRemoveRoot] = useState<string | null>(null);
  const [confirmRemoveBankId, setConfirmRemoveBankId] = useState<number | null>(null);
  const [previewingEntry, setPreviewingEntry] = useState<LocalSoundEntry | null>(null);
  const [previewLoadingId, setPreviewLoadingId] = useState<number | null>(null);

  const audioRef = useRef<HTMLAudioElement | null>(null);
  const searchSeqRef = useRef(0);

  const stopPreview = useCallback(() => {
    const el = audioRef.current;
    if (el) {
      el.onloadedmetadata = null;
      el.onended = null;
      el.onerror = null;
      el.pause();
      el.removeAttribute("src");
      el.load();
    }
    setPreviewingEntry(null);
  }, []);

  useEffect(() => stopPreview, [stopPreview]);

  const runSearch = useCallback(
    async (q: string, vf: LocalVocalFilter, mood: string, era: string) => {
      const seq = ++searchSeqRef.current;
      setSearchLoading(true);
      setSearchError("");
      try {
        const res = await invoke<LocalLibrarySearchResponse>("editor_library_search", {
          params: {
            query: q.trim(),
            vocal_filter: vf,
            mood: mood || undefined,
            era: era || undefined,
            limit: SEARCH_LIMIT,
          },
        });
        if (seq !== searchSeqRef.current) return;
        setItems(Array.isArray(res.items) ? res.items : []);
      } catch (err) {
        if (seq !== searchSeqRef.current) return;
        setSearchError(publicErr(err, "检索本地配乐库失败"));
        setItems([]);
      } finally {
        if (seq === searchSeqRef.current) setSearchLoading(false);
      }
    },
    [],
  );

  useEffect(() => {
    setConfirmRemoveBankId(null);
  }, [query, vocalFilter, moodFilter, eraFilter]);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      void runSearch(query, vocalFilter, moodFilter, eraFilter);
    }, 180);
    return () => window.clearTimeout(timer);
  }, [query, vocalFilter, moodFilter, eraFilter, runSearch]);

  const refreshAfterMutation = useCallback(async () => {
    onLibraryMutated?.();
    await runSearch(query, vocalFilter, moodFilter, eraFilter);
  }, [onLibraryMutated, runSearch, query, vocalFilter, moodFilter, eraFilter]);

  const handleMountRoot = useCallback(async () => {
    if (actionBusy) return;
    setActionBusy("mount");
    try {
      const next = await invoke<LocalLibraryStatus | null>("editor_library_pick_and_add_root", {
        policy: "auto_and_manual",
      });
      if (!next) return;
      onStatusChange(next);
      await refreshAfterMutation();
      onNotifyOk(`已挂载曲库目录，当前共 ${next.total_music} 首可用音乐`);
    } catch (err) {
      onNotifyError(publicErr(err, "挂载本地曲库目录失败"));
    } finally {
      setActionBusy(null);
    }
  }, [actionBusy, onStatusChange, refreshAfterMutation, onNotifyOk, onNotifyError]);

  const handleRescan = useCallback(async () => {
    if (actionBusy) return;
    setActionBusy("rescan");
    try {
      const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
        params: { action: "rescan" },
      });
      onStatusChange(next);
      await refreshAfterMutation();
      onNotifyOk(`曲库重新扫描完成，当前共 ${next.total_music} 首可用音乐`);
    } catch (err) {
      onNotifyError(publicErr(err, "重新扫描本地曲库失败"));
    } finally {
      setActionBusy(null);
    }
  }, [actionBusy, onStatusChange, refreshAfterMutation, onNotifyOk, onNotifyError]);

  const handleBackfillAi = useCallback(async () => {
    if (actionBusy) return;
    setActionBusy("backfill");
    setBackfillNote("");
    try {
      const res = await invoke<LocalLibraryBackfillResponse>("editor_library_configure", {
        params: { action: "backfill_ai" },
      });
      onStatusChange(res);
      const b = res.backfill;
      if (b) {
        const msg = formatBackfillSummary(b);
        setBackfillNote(msg);
        onNotifyOk(msg);
        if (b.newly_archived_count > 0) {
          onLibraryMutated?.();
        }
      }
      await runSearch(query, vocalFilter, moodFilter, eraFilter);
    } catch (err) {
      onNotifyError(publicErr(err, "补齐历史 AI 配乐失败"));
    } finally {
      setActionBusy(null);
    }
  }, [actionBusy, onStatusChange, onNotifyOk, onNotifyError, onLibraryMutated, runSearch, query, vocalFilter, moodFilter, eraFilter]);

  const handleSetRootState = useCallback(
    async (
      root: LibraryRootSummary,
      patch: { enabled?: boolean; policy?: LibraryRootSummary["policy"] },
    ) => {
      if (actionBusy) return;
      setActionBusy(`root:${root.path}`);
      try {
        const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
          params: {
            action: "set_root_state",
            path: root.path,
            ...(patch.enabled !== undefined ? { enabled: patch.enabled } : {}),
            ...(patch.policy !== undefined ? { policy: patch.policy } : {}),
          },
        });
        onStatusChange(next);
        await refreshAfterMutation();
        const name = root.label || basenameFromPath(root.path);
        if (patch.policy !== undefined) {
          onNotifyOk(`已将「${name}」切换为${formatRootPolicyLabel(patch.policy)}`);
        } else if (patch.enabled !== undefined) {
          onNotifyOk(`已${patch.enabled ? "启用" : "停用"}曲库目录「${name}」`);
        }
      } catch (err) {
        onNotifyError(publicErr(err, "更新曲库目录设置失败"));
      } finally {
        setActionBusy(null);
      }
    },
    [actionBusy, onStatusChange, refreshAfterMutation, onNotifyOk, onNotifyError],
  );

  const handleRemoveRoot = useCallback(
    async (root: LibraryRootSummary) => {
      if (actionBusy) return;
      if (previewingEntry?.root_path === root.path) stopPreview();
      setActionBusy(`remove-root:${root.path}`);
      try {
        const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
          params: { action: "remove_root", path: root.path },
        });
        setConfirmRemoveRoot(null);
        onStatusChange(next);
        await refreshAfterMutation();
        onNotifyOk(`已移除目录挂载「${root.label || basenameFromPath(root.path)}」（磁盘原文件已保留）`);
      } catch (err) {
        onNotifyError(publicErr(err, "移除曲库目录挂载失败"));
      } finally {
        setActionBusy(null);
      }
    },
    [actionBusy, previewingEntry, stopPreview, onStatusChange, refreshAfterMutation, onNotifyOk, onNotifyError],
  );

  const handleRemoveManagedEntry = useCallback(
    async (entry: LocalSoundEntry) => {
      if (actionBusy) return;
      if (previewingEntry?.bank_id === entry.bank_id) stopPreview();
      setActionBusy(`remove-entry:${entry.bank_id}`);
      try {
        const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
          params: { action: "remove_managed_entry", bank_id: entry.bank_id },
        });
        setConfirmRemoveBankId(null);
        onStatusChange(next);
        await refreshAfterMutation();
        onNotifyOk(`已从本地曲库移除「${entry.title}」`);
      } catch (err) {
        onNotifyError(publicErr(err, "移除归档 AI 配乐失败"));
      } finally {
        setActionBusy(null);
      }
    },
    [actionBusy, previewingEntry, stopPreview, onStatusChange, refreshAfterMutation, onNotifyOk, onNotifyError],
  );

  const handleTogglePreview = useCallback(
    async (entry: LocalSoundEntry) => {
      if (previewingEntry?.bank_id === entry.bank_id) {
        stopPreview();
        return;
      }
      if (!mediaBaseUrl || !mediaToken) {
        onNotifyError("本地媒体服务尚未就绪，暂无法试听");
        return;
      }
      stopPreview();
      setPreviewLoadingId(entry.bank_id);
      try {
        const handle = await invoke<string | null>("editor_register_media_handle", { path: entry.path });
        if (handle) registerMediaHandle(entry.path, handle);
        const src = buildMediaUrl(mediaBaseUrl, mediaToken, entry.path);
        const el = audioRef.current ?? new Audio();
        audioRef.current = el;
        const seekMs = previewSeekMsForEntry(entry);
        // 先绑定事件再赋值 src，避免本地缓存同步触发 metadata 后漏跳锚点
        el.onloadedmetadata = () => {
          if (seekMs > 0) {
            try { el.currentTime = seekMs / 1000; } catch {}
          }
        };
        el.onended = () => setPreviewingEntry(null);
        el.onerror = () => {
          setPreviewingEntry(null);
          onNotifyError("试听本地音频失败");
        };
        el.src = src;
        await el.play();
        setPreviewingEntry(entry);
      } catch (err) {
        onNotifyError(publicErr(err, "暂时无法试听该本地音频"));
      } finally {
        setPreviewLoadingId(null);
      }
    },
    [previewingEntry, mediaBaseUrl, mediaToken, stopPreview, onNotifyError],
  );

  const handleRevealPath = useCallback(
    async (path: string) => {
      try {
        await invoke("editor_reveal_path", { path });
      } catch (err) {
        onNotifyError(publicErr(err, "无法在文件管理器中定位该路径"));
      }
    },
    [onNotifyError],
  );

  const roots = status?.roots ?? [];
  const offlineRoots = status?.diagnostics?.offline_roots ?? [];
  const vocalTotal = (status?.vocal_cn_count ?? 0) + (status?.vocal_foreign_count ?? 0);
  const isolatedTotal = (status?.excluded_sfx_count ?? 0) + (status?.short_stinger_count ?? 0);
  const diag = status?.diagnostics;
  const hasDiagNote = Boolean(
    diag &&
      (diag.deduped_copies > 0 ||
        diag.unplayable_encrypted_count > 0 ||
        diag.unextracted_archive_count > 0 ||
        diag.scan_duration_ms > 0),
  );
  const activeSeekMs = previewingEntry ? previewSeekMsForEntry(previewingEntry) : 0;
  const busyAll = Boolean(actionBusy);

  return (
    <div className="hm-mlib">
      <header className="hm-mlib-header">
        <div className="hm-mlib-header-copy">
          <h2 className="hm-mlib-title">本地配乐库</h2>
          <p className="hm-mlib-subtitle">
            多目录零拷贝只读挂载，自动剔除音效与 &lt;15s 短音，AI 配乐可自动沉淀复用
          </p>
        </div>
        <div className="hm-mlib-header-actions">
          <button
            type="button"
            className="hm-btn hm-btn-primary hm-btn-sm"
            disabled={busyAll}
            onClick={() => void handleMountRoot()}
          >
            {actionBusy === "mount" ? "挂载中…" : "＋ 挂载目录"}
          </button>
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={busyAll}
            onClick={() => void handleBackfillAi()}
          >
            {actionBusy === "backfill" ? "归档中…" : "补齐历史 AI"}
          </button>
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={busyAll}
            onClick={() => void handleRescan()}
          >
            {actionBusy === "rescan" ? "扫描中…" : "重新扫描"}
          </button>
        </div>
      </header>

      {backfillNote && (
        <p className="hm-mlib-banner" role="status" aria-live="polite">
          {backfillNote}
        </p>
      )}

      {loadingStatus && !status ? (
        <p className="hm-mlib-muted" role="status">
          正在读取本地配乐库统计…
        </p>
      ) : (
        <div className="hm-mlib-stats">
          <div className="hm-mlib-stat">
            <span className="hm-mlib-stat-label">可用曲目</span>
            <strong className="hm-mlib-stat-val">{status?.total_music ?? 0}</strong>
            <span className="hm-mlib-stat-sub">已挂载 {roots.length} 个外部目录</span>
          </div>
          <div className="hm-mlib-stat">
            <span className="hm-mlib-stat-label">纯器乐 BGM</span>
            <strong className="hm-mlib-stat-val">{status?.instrumental_count ?? 0}</strong>
            <span className="hm-mlib-stat-sub">可直接参与自动铺轨</span>
          </div>
          <div className="hm-mlib-stat">
            <span className="hm-mlib-stat-label">歌曲 / 插曲</span>
            <strong className="hm-mlib-stat-val">{vocalTotal}</strong>
            <span className="hm-mlib-stat-sub">
              华语 {status?.vocal_cn_count ?? 0} · 外语/吟唱 {status?.vocal_foreign_count ?? 0} · 伴奏{" "}
              {status?.paired_song_count ?? 0}
            </span>
          </div>
          <div className="hm-mlib-stat">
            <span className="hm-mlib-stat-label">AI 沉淀</span>
            <strong className="hm-mlib-stat-val">{status?.managed_ai_count ?? 0}</strong>
            <span className="hm-mlib-stat-sub hm-ellipsis" title="~/.huimeng/editor/sound-library">
              ~/.huimeng/editor/sound-library
            </span>
          </div>
          <div className="hm-mlib-stat">
            <span className="hm-mlib-stat-label">自动隔离</span>
            <strong className="hm-mlib-stat-val">{isolatedTotal}</strong>
            <span className="hm-mlib-stat-sub">
              音效 {status?.excluded_sfx_count ?? 0} · 短音 {status?.short_stinger_count ?? 0}
              {(status?.offline_count ?? 0) > 0 && (
                <span className="hm-mlib-stat-warn"> · 离线 {status?.offline_count}</span>
              )}
            </span>
          </div>
        </div>
      )}

      <section className="hm-mlib-card">
        <div className="hm-mlib-card-head">
          <h3>已挂载曲库目录（{roots.length}）</h3>
        </div>
        {roots.length === 0 ? (
          <div className="hm-mlib-empty">
            <p>
              尚未挂载外部音乐目录。挂载后仅做只读零拷贝索引，不会移动或修改磁盘原文件；即使暂不挂载外部目录，历史和新建的 AI 配乐也会自动沉淀至此。
            </p>
            <button
              type="button"
              className="hm-btn hm-btn-primary hm-btn-sm"
              disabled={busyAll}
              onClick={() => void handleMountRoot()}
            >
              ＋ 挂载本地音乐目录
            </button>
          </div>
        ) : (
          <ul role="list" className="hm-mlib-roots">
            {roots.map((root) => {
              const displayName = root.label || basenameFromPath(root.path);
              const isOffline = offlineRoots.includes(root.path);
              const nextPolicy: LibraryRootSummary["policy"] =
                root.policy === "auto_and_manual"
                  ? "highlight_and_manual_only"
                  : "auto_and_manual";
              const isConfirming = confirmRemoveRoot === root.path;
              return (
                <li key={root.path} className={`hm-mlib-root${root.enabled ? "" : " is-disabled"}`}>
                  <div className="hm-mlib-root-info">
                    <div className="hm-mlib-root-title-row">
                      <strong className="hm-ellipsis" title={displayName}>
                        {displayName}
                      </strong>
                      {isOffline && (
                        <span className="hm-mlib-badge is-warn">目录离线</span>
                      )}
                      <span className={`hm-mlib-badge${root.enabled ? " is-ok" : " is-muted"}`}>
                        {root.enabled ? "已启用" : "已停用"}
                      </span>
                      <span className="hm-mlib-badge is-accent">
                        {formatRootPolicyLabel(root.policy)}
                      </span>
                    </div>
                    <span className="hm-mlib-root-path hm-ellipsis" title={root.path}>
                      {root.path}
                    </span>
                  </div>
                  <div className="hm-mlib-root-actions">
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      disabled={busyAll}
                      aria-label={`${displayName} ${root.policy === "auto_and_manual" ? "切为仅高光" : "切为主力"}`}
                      onClick={() => void handleSetRootState(root, { policy: nextPolicy })}
                    >
                      {root.policy === "auto_and_manual" ? "切为仅高光" : "切为主力"}
                    </button>
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      disabled={busyAll}
                      aria-label={`${root.enabled ? "停用" : "启用"} ${displayName}`}
                      onClick={() => void handleSetRootState(root, { enabled: !root.enabled })}
                    >
                      {root.enabled ? "停用" : "启用"}
                    </button>
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      aria-label={`打开目录 ${displayName}`}
                      onClick={() => void handleRevealPath(root.path)}
                    >
                      目录
                    </button>
                    {isConfirming ? (
                      <>
                        <button
                          type="button"
                          className="hm-btn hm-btn-sm hm-mlib-btn-danger"
                          disabled={busyAll}
                          aria-label={`确认移除挂载 ${displayName}`}
                          onClick={() => void handleRemoveRoot(root)}
                        >
                          确认移除
                        </button>
                        <button
                          type="button"
                          className="hm-btn hm-btn-sm"
                          disabled={busyAll}
                          aria-label={`取消移除挂载 ${displayName}`}
                          onClick={() => setConfirmRemoveRoot(null)}
                        >
                          取消
                        </button>
                      </>
                    ) : (
                      <button
                        type="button"
                        className="hm-btn hm-btn-sm"
                        disabled={busyAll}
                        title="仅从曲库索引移除，不删除本地磁盘文件"
                        aria-label={`移除挂载 ${displayName}`}
                        onClick={() => setConfirmRemoveRoot(root.path)}
                      >
                        移除挂载
                      </button>
                    )}
                  </div>
                </li>
              );
            })}
          </ul>
        )}
        {hasDiagNote && diag && (
          <p className="hm-mlib-diag">
            扫描诊断：已扫描 {diag.scanned_files} 文件
            {diag.deduped_copies > 0 ? ` · 去重 ${diag.deduped_copies}` : ""}
            {diag.unplayable_encrypted_count > 0 ? ` · 跳过加密音频 ${diag.unplayable_encrypted_count}` : ""}
            {diag.unextracted_archive_count > 0 ? ` · 跳过压缩包 ${diag.unextracted_archive_count}` : ""}
            {diag.scan_duration_ms > 0 ? ` · 耗时 ${diag.scan_duration_ms} ms` : ""}
          </p>
        )}
      </section>

      <section className="hm-mlib-card">
        <div className="hm-mlib-card-head">
          <h3>曲目检索与试听</h3>
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            disabled={searchLoading}
            aria-label="刷新曲目列表"
            onClick={() => void runSearch(query, vocalFilter, moodFilter, eraFilter)}
          >
            <Icon name="replay" size={13} />
            刷新
          </button>
        </div>

        <div className="hm-mlib-controls">
          <div className="hm-mlib-search-wrap">
            <label className="hm-visually-hidden" htmlFor={searchId}>
              搜索本地配乐
            </label>
            <Icon name="search" size={14} />
            <input
              id={searchId}
              type="search"
              className="hm-mlib-search-input"
              placeholder="搜索情绪 / 剧名 / 乐器 / #编号（支持“不要电音”）"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === "Escape") setQuery("");
              }}
            />
            {query && (
              <button
                type="button"
                className="hm-mlib-icon-btn"
                aria-label="清空搜索"
                onClick={() => setQuery("")}
              >
                <Icon name="close" size={13} />
              </button>
            )}
          </div>

          <label className="hm-visually-hidden" htmlFor={moodId}>
            情绪筛选
          </label>
          <select
            id={moodId}
            className="hm-hub-select"
            value={moodFilter}
            onChange={(e) => setMoodFilter(e.target.value)}
          >
            {MOOD_FILTER_OPTIONS.map(([val, label]) => (
              <option key={val || "all"} value={val}>
                {label}
              </option>
            ))}
          </select>

          <label className="hm-visually-hidden" htmlFor={eraId}>
            年代筛选
          </label>
          <select
            id={eraId}
            className="hm-hub-select"
            value={eraFilter}
            onChange={(e) => setEraFilter(e.target.value)}
          >
            {ERA_FILTER_OPTIONS.map(([val, label]) => (
              <option key={val || "all"} value={val}>
                {label}
              </option>
            ))}
          </select>
        </div>

        <div className="hm-mlib-chips" role="group" aria-label="人声类型筛选">
          {VOCAL_FILTER_OPTIONS.map(([val, label]) => (
            <button
              key={val}
              type="button"
              className={`hm-mlib-chip${vocalFilter === val ? " is-active" : ""}`}
              aria-pressed={vocalFilter === val}
              onClick={() => setVocalFilter(val)}
            >
              {label}
            </button>
          ))}
        </div>

        {previewingEntry && (
          <div className="hm-mlib-now-playing" role="status" aria-live="polite">
            <div className="hm-mlib-now-playing-info">
              <span className="hm-mlib-badge is-accent">正在试听</span>
              <strong className="hm-ellipsis" title={previewingEntry.title}>
                {previewingEntry.title}
              </strong>
              <span className="hm-mlib-muted">
                {activeSeekMs > 0
                  ? previewingEntry.vocal_class !== "instrumental"
                    ? `已跳至副歌锚点 ${formatClock(activeSeekMs)}`
                    : `已跳过曲首空白 ${formatClock(activeSeekMs)}`
                  : "从曲首播放"}
              </span>
            </div>
            <button type="button" className="hm-btn hm-btn-sm" onClick={stopPreview}>
              <Icon name="pause" size={12} />
              停止试听
            </button>
          </div>
        )}

        <p className="hm-mlib-search-status" aria-live="polite">
          {searchLoading
            ? "正在检索本地曲库…"
            : items.length >= SEARCH_LIMIT && (status?.total_music ?? 0) > SEARCH_LIMIT
              ? `显示前 ${items.length} 条匹配（曲库共 ${status?.total_music ?? 0} 首），可通过关键词、情绪、年代或 #编号进一步缩小范围`
              : `共匹配 ${items.length} 首曲目`}
        </p>

        {searchError ? (
          <div className="hm-mlib-empty">
            <p role="alert">{searchError}</p>
            <button
              type="button"
              className="hm-btn hm-btn-sm"
              onClick={() => void runSearch(query, vocalFilter, moodFilter, eraFilter)}
            >
              重试
            </button>
          </div>
        ) : !searchLoading && items.length === 0 ? (
          <div className="hm-mlib-empty">
            <p>暂无匹配的本地曲目。可调整筛选条件、清空关键词，或挂载新的本地音乐目录。</p>
            <div className="hm-mlib-empty-actions">
              {(query || vocalFilter !== "all" || moodFilter || eraFilter) && (
                <button
                  type="button"
                  className="hm-btn hm-btn-sm"
                  onClick={() => {
                    setQuery("");
                    setVocalFilter("all");
                    setMoodFilter("");
                    setEraFilter("");
                  }}
                >
                  重置筛选
                </button>
              )}
              <button
                type="button"
                className="hm-btn hm-btn-primary hm-btn-sm"
                disabled={busyAll}
                onClick={() => void handleMountRoot()}
              >
                ＋ 挂载目录
              </button>
            </div>
          </div>
        ) : (
          <ul role="list" className="hm-mlib-tracks">
            {items.map((entry) => {
              const isPlaying = previewingEntry?.bank_id === entry.bank_id;
              const isLoadingPreview = previewLoadingId === entry.bank_id;
              const isConfirming = confirmRemoveBankId === entry.bank_id;
              const eraLabel = formatEraTag(entry.era);
              return (
                <li key={entry.bank_id} className={`hm-mlib-track${isPlaying ? " is-playing" : ""}`}>
                  <button
                    type="button"
                    className={`hm-mlib-play${isPlaying ? " is-playing" : ""}`}
                    disabled={isLoadingPreview}
                    aria-label={isPlaying ? `停止试听 ${entry.title}` : `试听 ${entry.title}`}
                    title={
                      entry.vocal_class !== "instrumental" ? "从副歌锚点试听" : "跳过空白试听"
                    }
                    onClick={() => void handleTogglePreview(entry)}
                  >
                    <Icon name={isPlaying ? "pause" : "play"} size={13} />
                  </button>
                  <div className="hm-mlib-track-meta">
                    <div className="hm-mlib-track-title-row">
                      <strong className="hm-ellipsis" title={entry.path}>
                        {entry.title}
                      </strong>
                      <span className="hm-mlib-bank-id">#{entry.bank_id}</span>
                    </div>
                    <div className="hm-mlib-track-tags">
                      <span className="hm-mlib-badge is-accent">
                        {formatVocalClassLabel(entry.vocal_class)}
                      </span>
                      {entry.is_managed_ai && (
                        <span className="hm-mlib-badge is-ok">AI沉淀</span>
                      )}
                      {entry.paired_bank_id != null && (
                        <span className="hm-mlib-badge is-muted">有伴奏</span>
                      )}
                      {eraLabel && <span className="hm-mlib-badge is-muted">{eraLabel}</span>}
                      {entry.mood_tags.slice(0, 3).map((m) => (
                        <span key={m} className="hm-mlib-tag-text">
                          {formatMoodTag(m)}
                        </span>
                      ))}
                      {(entry.instruments ?? []).slice(0, 2).map((inst) => (
                        <span key={inst} className="hm-mlib-tag-text is-inst">
                          {inst}
                        </span>
                      ))}
                      {entry.bpm ? (
                        <span className="hm-mlib-num">{Math.round(entry.bpm)} BPM</span>
                      ) : null}
                      {entry.duration_ms > 0 && (
                        <span className="hm-mlib-num">{formatClock(entry.duration_ms)}</span>
                      )}
                    </div>
                  </div>
                  <div className="hm-mlib-track-actions">
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm"
                      aria-label={`在文件管理器中显示 ${entry.title}`}
                      onClick={() => void handleRevealPath(entry.path)}
                    >
                      目录
                    </button>
                    {entry.is_managed_ai &&
                      (isConfirming ? (
                        <>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm hm-mlib-btn-danger"
                            disabled={busyAll}
                            aria-label={`确认移除 ${entry.title}`}
                            onClick={() => void handleRemoveManagedEntry(entry)}
                          >
                            确认
                          </button>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            disabled={busyAll}
                            aria-label={`取消移除 ${entry.title}`}
                            onClick={() => setConfirmRemoveBankId(null)}
                          >
                            取消
                          </button>
                        </>
                      ) : (
                        <button
                          type="button"
                          className="hm-mlib-icon-btn"
                          disabled={busyAll}
                          title="从本地曲库移除（若正被工程引用将提示保护）"
                          aria-label={`移除 ${entry.title}`}
                          onClick={() => setConfirmRemoveBankId(entry.bank_id)}
                        >
                          <Icon name="trash" size={13} />
                        </button>
                      ))}
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </section>
    </div>
  );
}
