import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Icon } from "./EditorIcon";
import { buildMediaUrl, formatClock, publicErr, registerMediaHandle } from "./editorTools";
import {
  formatBackfillSummary,
  formatVocalClassLabel,
  previewSeekMsForEntry,
  VOCAL_FILTER_OPTIONS,
  type LocalLibraryBackfillResponse,
  type LocalLibrarySearchResponse,
  type LocalLibraryStatus,
  type LocalSoundEntry,
  type LocalVocalFilter,
} from "./localLibraryModel";
import type { EditorActionResult } from "./LocalEditor";
import "./SoundLibraryDrawer.css";

export interface CloudSoundLibraryItem {
  id: string;
  kind: "bgm" | "sfx" | string;
  title: string;
  title_en: string;
  category: string;
  tags: string[];
  bpm?: number | null;
  duration_ms: number;
  file_size: number;
  filename: string;
  sha256: string;
  license: string;
  author: string;
  attribution: string;
  preview_url: string;
}

interface CloudSoundLibraryResponse {
  items: CloudSoundLibraryItem[];
  total: number;
  categories: string[];
}

interface CloudSoundPreviewResult {
  sound_id: string;
  path: string;
  media_handle?: string | null;
}

interface SoundLibraryDrawerProps {
  mediaBaseUrl?: string;
  mediaToken?: string;
  playheadMs: number;
  disabled: boolean;
  hasProject: boolean;
  refreshKey?: number;
  onLibraryMutated?: () => void;
  onImportComplete: (res: EditorActionResult, message: string) => void;
  onOpenCloudLogin: () => void;
  onError: (msg: string) => void;
}

export function SoundLibraryDrawer({
  mediaBaseUrl,
  mediaToken,
  playheadMs,
  disabled,
  hasProject,
  refreshKey = 0,
  onLibraryMutated,
  onImportComplete,
  onOpenCloudLogin,
  onError,
}: SoundLibraryDrawerProps) {
  const [sourceTab, setSourceTab] = useState<"local" | "cloud">("local");
  const [localFilter, setLocalFilter] = useState<LocalVocalFilter>("all");
  const [localItems, setLocalItems] = useState<LocalSoundEntry[]>([]);
  const [libStatus, setLibStatus] = useState<LocalLibraryStatus | null>(null);
  const [libBusy, setLibBusy] = useState(false);
  const [kind, setKind] = useState<"all" | "bgm" | "sfx">("all");
  const [search, setSearch] = useState("");
  const [items, setItems] = useState<CloudSoundLibraryItem[]>([]);
  const [loading, setLoading] = useState(false);
  const [needAuth, setNeedAuth] = useState(false);
  const [errorText, setErrorText] = useState("");
  const [previewingId, setPreviewingId] = useState<string | null>(null);
  const [previewLoadingId, setPreviewLoadingId] = useState<string | null>(null);
  const [importingId, setImportingId] = useState<string | null>(null);
  const [removingId, setRemovingId] = useState<string | null>(null);
  const [confirmRemoveId, setConfirmRemoveId] = useState<string | null>(null);
  const [backfilling, setBackfilling] = useState(false);
  const [backfillNote, setBackfillNote] = useState("");
  const audioRef = useRef<HTMLAudioElement | null>(null);
  const localSearchSeqRef = useRef(0);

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
    setPreviewingId(null);
  }, []);

  useEffect(() => stopPreview, [stopPreview]);

  useEffect(() => {
    let alive = true;
    invoke<LocalLibraryStatus>("editor_library_status")
      .then((res) => {
        if (alive) setLibStatus(res);
      })
      .catch(() => {});
    return () => {
      alive = false;
    };
  }, [refreshKey]);

  const loadLocal = useCallback(async (q: string, vf: LocalVocalFilter) => {
    const seq = ++localSearchSeqRef.current;
    setLoading(true);
    setErrorText("");
    try {
      const res = await invoke<LocalLibrarySearchResponse>("editor_library_search", {
        params: { query: q.trim(), vocal_filter: vf, limit: 40 },
      });
      if (seq !== localSearchSeqRef.current) return;
      setLocalItems(Array.isArray(res.items) ? res.items : []);
    } catch (err) {
      if (seq !== localSearchSeqRef.current) return;
      setErrorText(publicErr(err, "读取本地曲库失败，请先挂载本地曲库目录"));
      setLocalItems([]);
    } finally {
      if (seq === localSearchSeqRef.current) setLoading(false);
    }
  }, []);

  const loadLibrary = useCallback(async (q: string, k: "all" | "bgm" | "sfx") => {
    setLoading(true);
    setErrorText("");
    setNeedAuth(false);
    try {
      const res = await invoke<CloudSoundLibraryResponse>("editor_cloud_sound_library", {
        query: q.trim() || null,
        kind: k === "all" ? null : k,
        category: null,
        limit: 48,
      });
      setItems(Array.isArray(res.items) ? res.items : []);
    } catch (err) {
      const msg = publicErr(err, "暂时无法读取云端音效库，请稍后重试");
      if (/登录|AUTH_REQUIRED|AUTH_EXPIRED|401/i.test(String(err)) || /登录/.test(msg)) {
        setNeedAuth(true);
      } else {
        setErrorText(msg);
      }
      setItems([]);
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    setConfirmRemoveId(null);
  }, [sourceTab, search, localFilter]);

  useEffect(() => {
    const timer = window.setTimeout(() => {
      if (sourceTab === "local") {
        void loadLocal(search, localFilter);
      } else {
        void loadLibrary(search, kind);
      }
    }, 180);
    return () => window.clearTimeout(timer);
  }, [sourceTab, search, kind, localFilter, refreshKey, loadLocal, loadLibrary]);

  const handleToggleLocalPreview = useCallback(
    async (entry: LocalSoundEntry) => {
      const pid = `local:${entry.bank_id}`;
      if (previewingId === pid) {
        stopPreview();
        return;
      }
      if (!mediaBaseUrl || !mediaToken) {
        onError("本地媒体服务尚未就绪，暂无法试听");
        return;
      }
      stopPreview();
      setPreviewLoadingId(pid);
      try {
        const handle = await invoke<string | null>("editor_register_media_handle", { path: entry.path });
        if (handle) registerMediaHandle(entry.path, handle);
        const src = buildMediaUrl(mediaBaseUrl, mediaToken, entry.path);
        const el = audioRef.current ?? new Audio();
        audioRef.current = el;
        const seekMs = previewSeekMsForEntry(entry);
        // 先绑定事件再赋值 src，避免本地快速缓存触发同步 metadata 后漏掉跳转
        el.onloadedmetadata = () => {
          if (seekMs > 0) {
            try { el.currentTime = seekMs / 1000; } catch {}
          }
        };
        el.onended = () => setPreviewingId(null);
        el.onerror = () => {
          setPreviewingId(null);
          onError("试听本地音频失败");
        };
        el.src = src;
        await el.play();
        setPreviewingId(pid);
      } catch (err) {
        onError(publicErr(err, "暂时无法试听该本地音频"));
      } finally {
        setPreviewLoadingId(null);
      }
    },
    [mediaBaseUrl, mediaToken, onError, previewingId, stopPreview],
  );

  const handleImportLocal = useCallback(
    async (entry: LocalSoundEntry) => {
      if (!hasProject || disabled || importingId) return;
      stopPreview();
      const iid = `local:${entry.bank_id}`;
      setImportingId(iid);
      try {
        const prof = entry.mood_tags[0] || "suspense";
        const stemOrigin =
          entry.vocal_class === "vocal_chinese"
            ? `vocal_song_cn:${prof}`
            : entry.vocal_class === "vocal_foreign_or_hum"
              ? `vocal_song_foreign:${prof}`
              : `dramatic_bgm:${prof}`;
        const res = await invoke<EditorActionResult>("editor_add_audio_clip", {
          params: {
            track_id: "a3",
            path: entry.path,
            label: entry.title,
            start_ms: Math.max(0, Math.round(playheadMs)),
            source_in_ms: entry.active_start_ms || 0,
            stem_origin: stemOrigin,
          },
        });
        onImportComplete(res, `已加入「${entry.title}」至 A3（跳过曲首空白）`);
      } catch (err) {
        onError(publicErr(err, "导入本地音乐失败"));
      } finally {
        setImportingId(null);
      }
    },
    [disabled, hasProject, importingId, onError, onImportComplete, playheadMs, stopPreview],
  );

  const handleRemoveManaged = useCallback(
    async (entry: LocalSoundEntry) => {
      const rid = `local:${entry.bank_id}`;
      if (disabled || removingId) return;
      if (previewingId === rid) stopPreview();
      setRemovingId(rid);
      try {
        const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
          params: { action: "remove_managed_entry", bank_id: entry.bank_id },
        });
        setLibStatus(next);
        setConfirmRemoveId(null);
        await loadLocal(search, localFilter);
        onLibraryMutated?.();
      } catch (err) {
        onError(publicErr(err, "移除归档 AI 配乐失败"));
      } finally {
        setRemovingId(null);
      }
    },
    [disabled, loadLocal, localFilter, onError, onLibraryMutated, previewingId, removingId, search, stopPreview],
  );

  const handleMountFolder = useCallback(async () => {
    if (libBusy) return;
    setLibBusy(true);
    try {
      const next = await invoke<LocalLibraryStatus | null>("editor_library_pick_and_add_root", {
        policy: "auto_and_manual",
      });
      if (!next) return;
      setLibStatus(next);
      await loadLocal(search, localFilter);
      onLibraryMutated?.();
    } catch (err) {
      onError(publicErr(err, "挂载本地曲库目录失败"));
    } finally {
      setLibBusy(false);
    }
  }, [libBusy, loadLocal, localFilter, onError, onLibraryMutated, search]);

  const handleRescan = useCallback(async () => {
    if (libBusy) return;
    setLibBusy(true);
    try {
      const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
        params: { action: "rescan" },
      });
      setLibStatus(next);
      await loadLocal(search, localFilter);
      onLibraryMutated?.();
    } catch (err) {
      onError(publicErr(err, "重新扫描本地曲库失败"));
    } finally {
      setLibBusy(false);
    }
  }, [libBusy, loadLocal, localFilter, onError, onLibraryMutated, search]);

  const handleBackfillAi = useCallback(async () => {
    if (backfilling) return;
    setBackfilling(true);
    setBackfillNote("");
    try {
      const res = await invoke<LocalLibraryBackfillResponse>("editor_library_configure", {
        params: { action: "backfill_ai" },
      });
      setLibStatus(res);
      const b = res?.backfill;
      if (b) {
        setBackfillNote(formatBackfillSummary(b));
        if (b.newly_archived_count > 0) {
          onLibraryMutated?.();
        }
      }
      await loadLocal(search, localFilter);
    } catch (err) {
      onError(publicErr(err, "补齐历史 AI 配乐失败"));
    } finally {
      setBackfilling(false);
    }
  }, [backfilling, loadLocal, localFilter, onError, onLibraryMutated, search]);

  const visibleItems = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return items;
    return items.filter((item) =>
      [item.title, item.title_en, item.category, ...(item.tags || [])]
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  }, [items, search]);

  const handleTogglePreview = useCallback(
    async (item: CloudSoundLibraryItem) => {
      if (previewingId === item.id) {
        stopPreview();
        return;
      }
      if (!mediaBaseUrl || !mediaToken) {
        onError("本地媒体服务尚未就绪，暂无法试听");
        return;
      }
      stopPreview();
      setPreviewLoadingId(item.id);
      try {
        const res = await invoke<CloudSoundPreviewResult>("editor_cloud_preview_sound", {
          soundId: item.id,
          filename: item.filename || null,
          sha256: item.sha256 || null,
        });
        if (res.media_handle) {
          registerMediaHandle(res.path, res.media_handle);
        }
        const src = buildMediaUrl(mediaBaseUrl, mediaToken, res.path);
        const el = audioRef.current ?? new Audio();
        audioRef.current = el;
        el.src = src;
        el.onended = () => setPreviewingId(null);
        el.onerror = () => {
          setPreviewingId(null);
          onError("试听音频加载失败，请稍后重试");
        };
        await el.play();
        setPreviewingId(item.id);
      } catch (err) {
        onError(publicErr(err, "暂时无法试听该音频，请稍后重试"));
      } finally {
        setPreviewLoadingId(null);
      }
    },
    [mediaBaseUrl, mediaToken, onError, previewingId, stopPreview],
  );

  const handleImport = useCallback(
    async (item: CloudSoundLibraryItem) => {
      if (!hasProject || disabled || importingId) return;
      stopPreview();
      setImportingId(item.id);
      try {
        const targetTrack = item.kind === "sfx" ? "a5" : "a3";
        const res = await invoke<EditorActionResult>("editor_cloud_import_sound", {
          soundId: item.id,
          title: item.title || item.title_en || item.id,
          kind: item.kind,
          filename: item.filename || null,
          sha256: item.sha256 || null,
          startMs: Math.max(0, Math.round(playheadMs)),
          trackId: targetTrack,
        });
        onImportComplete(res, `已加入「${item.title}」至 ${targetTrack.toUpperCase()}（${formatClock(playheadMs)}）`);
      } catch (err) {
        onError(publicErr(err, "导入音效失败，请稍后重试"));
      } finally {
        setImportingId(null);
      }
    },
    [disabled, hasProject, importingId, onError, onImportComplete, playheadMs, stopPreview],
  );

  return (
    <section className="hm-tool-card hm-sound-lib" aria-label="本地曲库与云端 CC0 音效库">
      <div className="hm-inspector-head">
        <h3>{sourceTab === "local" ? "本地音乐 / 歌曲库" : "免费云端音效库"}</h3>
        <button
          type="button"
          className="hm-icon-btn"
          disabled={loading}
          aria-label="刷新音库"
          title="刷新音库"
          onClick={() => void (sourceTab === "local" ? loadLocal(search, localFilter) : loadLibrary(search, kind))}
        >
          <Icon name="replay" size={14} />
        </button>
      </div>

      <div className="hm-sound-lib__filters" role="group" aria-label="音源切换">
        <button
          type="button"
          className={`hm-sound-lib__chip${sourceTab === "local" ? " is-active" : ""}`}
          aria-pressed={sourceTab === "local"}
          onClick={() => { stopPreview(); setSourceTab("local"); }}
        >
          本地曲库
        </button>
        <button
          type="button"
          className={`hm-sound-lib__chip${sourceTab === "cloud" ? " is-active" : ""}`}
          aria-pressed={sourceTab === "cloud"}
          onClick={() => { stopPreview(); setSourceTab("cloud"); }}
        >
          云端免费库
        </button>
      </div>

      {sourceTab === "local" ? (
        <>
          <div className="hm-sound-lib__status">
            <span className="hm-sound-lib__status-text">
              {libStatus
                ? `纯配乐 ${libStatus.instrumental_count} · 歌曲 ${libStatus.vocal_cn_count + libStatus.vocal_foreign_count}${
                    (libStatus.managed_ai_count ?? 0) > 0 ? ` · AI沉淀 ${libStatus.managed_ai_count}` : ""
                  } · 目录 ${libStatus.roots.length}`
                : "只读零拷贝索引，自动剔除音效与 <15s 短音"}
            </span>
            <div className="hm-sound-lib__status-actions">
              <button
                type="button"
                className="hm-sound-lib__chip"
                disabled={libBusy || backfilling}
                onClick={() => void handleMountFolder()}
              >
                ＋ 挂载目录
              </button>
              <button
                type="button"
                className="hm-sound-lib__chip"
                disabled={libBusy || backfilling}
                onClick={() => void handleRescan()}
              >
                {libBusy ? "扫描中…" : "重扫"}
              </button>
            </div>
          </div>
          <div className="hm-sound-lib__filters" role="group" aria-label="人声类型筛选">
            {VOCAL_FILTER_OPTIONS.map(([val, label]) => (
              <button
                key={val}
                type="button"
                className={`hm-sound-lib__chip${localFilter === val ? " is-active" : ""}`}
                aria-pressed={localFilter === val}
                onClick={() => setLocalFilter(val)}
              >
                {label}
              </button>
            ))}
            <button
              type="button"
              className="hm-sound-lib__chip"
              disabled={backfilling || loading || libBusy}
              title="扫描历史在线配乐并归档 ≥15s 原始母带至本地曲库（M4A）"
              onClick={() => void handleBackfillAi()}
            >
              {backfilling ? "归档中…" : "补齐历史AI"}
            </button>
          </div>
        </>
      ) : (
        <div className="hm-sound-lib__filters" role="group" aria-label="音频类型筛选">
          {(
            [
              ["all", "全部"],
              ["bgm", "配乐 BGM"],
              ["sfx", "音效 SFX"],
            ] as const
          ).map(([val, label]) => (
            <button
              key={val}
              type="button"
              className={`hm-sound-lib__chip${kind === val ? " is-active" : ""}`}
              aria-pressed={kind === val}
              onClick={() => setKind(val)}
            >
              {label}
            </button>
          ))}
        </div>
      )}

      <div className="hm-bin-search">
        <div>
          <Icon name="search" size={14} />
          <input
            type="text"
            placeholder={sourceTab === "local" ? "搜索情绪/剧名/乐器（支持“不要电音”）" : "搜索氛围、乐器或音效"}
            aria-label={sourceTab === "local" ? "搜索本地曲库" : "搜索云端音效库"}
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            onKeyDown={(e) => {
              if (e.key === "Escape") setSearch("");
            }}
          />
          {search && (
            <button
              type="button"
              className="hm-icon-btn"
              aria-label="清空搜索"
              onClick={() => setSearch("")}
            >
              <Icon name="close" size={13} />
            </button>
          )}
        </div>
      </div>

      {sourceTab === "local" ? (
        <>
        {backfillNote && <p className="hm-muted-note">{backfillNote}</p>}
        {errorText ? (
          <div className="hm-sound-lib__empty">
            <p role="alert">{errorText}</p>
            <button type="button" className="hm-btn hm-btn-sm" onClick={() => void loadLocal(search, localFilter)}>重试</button>
          </div>
        ) : loading && localItems.length === 0 ? (
          <p className="hm-muted-note">正在检索本地曲库…</p>
        ) : localItems.length === 0 ? (
          <div className="hm-sound-lib__empty">
            <p>暂无匹配的本地音乐。可直接挂载本地曲库目录（自动剔除音效目录与 &lt;15s 短音），或补齐历史 AI 配乐。</p>
            <div className="hm-sound-lib__filters">
              <button
                type="button"
                className="hm-btn hm-btn-primary hm-btn-sm"
                disabled={libBusy || backfilling}
                onClick={() => void handleMountFolder()}
              >
                ＋ 挂载目录
              </button>
              <button
                type="button"
                className="hm-btn hm-btn-sm"
                disabled={backfilling || libBusy}
                onClick={() => void handleBackfillAi()}
              >
                {backfilling ? "正在补齐…" : "补齐历史AI"}
              </button>
            </div>
          </div>
        ) : (
          <ul className="hm-sound-lib__list">
            {localItems.map((entry) => {
              const pid = `local:${entry.bank_id}`;
              const isPlaying = previewingId === pid;
              const isLoadingPreview = previewLoadingId === pid;
              const isImporting = importingId === pid;
              const isRemoving = removingId === pid;
              return (
                <li key={pid} className="hm-sound-lib__item">
                  <button
                    type="button"
                    className={`hm-sound-lib__play${isPlaying ? " is-playing" : ""}`}
                    disabled={isLoadingPreview}
                    aria-label={isPlaying ? `停止试听 ${entry.title}` : `试听 ${entry.title}`}
                    title={entry.vocal_class !== "instrumental" ? "从副歌锚点试听" : "跳过空白试听"}
                    onClick={() => void handleToggleLocalPreview(entry)}
                  >
                    <Icon name={isPlaying ? "pause" : "play"} size={13} />
                  </button>
                  <div className="hm-sound-lib__meta">
                    <strong className="hm-ellipsis" title={entry.path}>{entry.title}</strong>
                    <span className="hm-sound-lib__sub">
                      <i className="hm-sound-lib__tag">
                        {formatVocalClassLabel(entry.vocal_class)}
                      </i>
                      {entry.is_managed_ai ? <i className="hm-sound-lib__tag is-ai">AI生成</i> : null}
                      {entry.paired_bank_id != null ? <span>有伴奏</span> : null}
                      {entry.bpm ? <span>{Math.round(entry.bpm)} BPM</span> : null}
                      {entry.duration_ms > 0 ? <span>{formatClock(entry.duration_ms)}</span> : null}
                    </span>
                  </div>
                  <div className="hm-sound-lib__actions">
                    {entry.is_managed_ai ? (
                      confirmRemoveId === pid ? (
                        <>
                          <button
                            type="button"
                            className="hm-btn hm-btn-sm"
                            disabled={disabled || isRemoving}
                            aria-label={`确认移除 ${entry.title}`}
                            onClick={() => void handleRemoveManaged(entry)}
                          >
                            {isRemoving ? "…" : "确认"}
                          </button>
                          <button
                            type="button"
                            className="hm-icon-btn"
                            disabled={isRemoving}
                            aria-label={`取消移除 ${entry.title}`}
                            title="取消"
                            onClick={() => setConfirmRemoveId(null)}
                          >
                            <Icon name="close" size={12} />
                          </button>
                        </>
                      ) : (
                        <button
                          type="button"
                          className="hm-icon-btn"
                          disabled={disabled || isRemoving}
                          aria-label={`从本地曲库移除 ${entry.title}`}
                          title="从本地曲库移除（若正被工程引用将提示保护）"
                          onClick={() => setConfirmRemoveId(pid)}
                        >
                          <Icon name="trash" size={12} />
                        </button>
                      )
                    ) : null}
                    <button
                      type="button"
                      className="hm-btn hm-btn-sm hm-sound-lib__add"
                      disabled={!hasProject || disabled || isImporting || isRemoving}
                      title="插入播放头位置（A3，自动跳过曲首空白）"
                      onClick={() => void handleImportLocal(entry)}
                    >
                      {isImporting ? "…" : "+"}
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
        </>
      ) : needAuth ? (
        <div className="hm-sound-lib__empty">
          <p>登录慧梦云端账号后，可试听并一键导入免费 CC0 配乐与音效。</p>
          <button type="button" className="hm-btn hm-btn-sm hm-btn-primary" onClick={onOpenCloudLogin}>
            登录云端账号
          </button>
        </div>
      ) : errorText ? (
        <div className="hm-sound-lib__empty">
          <p role="alert">{errorText}</p>
          <button
            type="button"
            className="hm-btn hm-btn-sm"
            onClick={() => void loadLibrary(search, kind)}
          >
            重试
          </button>
        </div>
      ) : loading && items.length === 0 ? (
        <p className="hm-muted-note">正在加载音效库…</p>
      ) : visibleItems.length === 0 ? (
        <p className="hm-muted-note">暂无匹配的音效素材，请更换关键词。</p>
      ) : (
        <ul className="hm-sound-lib__list">
          {visibleItems.map((item) => {
            const isPlaying = previewingId === item.id;
            const isLoadingPreview = previewLoadingId === item.id;
            const isImporting = importingId === item.id;
            return (
              <li key={item.id} className="hm-sound-lib__item">
                <button
                  type="button"
                  className={`hm-sound-lib__play${isPlaying ? " is-playing" : ""}`}
                  disabled={isLoadingPreview}
                  aria-label={isPlaying ? `停止试听 ${item.title}` : `试听 ${item.title}`}
                  title={isPlaying ? "停止试听" : "试听"}
                  onClick={() => void handleTogglePreview(item)}
                >
                  <Icon name={isPlaying ? "pause" : "play"} size={13} />
                </button>
                <div className="hm-sound-lib__meta">
                  <strong className="hm-ellipsis" title={item.title}>
                    {item.title}
                  </strong>
                  <span className="hm-sound-lib__sub">
                    <i className="hm-sound-lib__tag">{item.kind === "sfx" ? "SFX" : "BGM"}</i>
                    {item.bpm ? <span>{item.bpm} BPM</span> : null}
                    <span>{formatClock(item.duration_ms)}</span>
                    {item.license ? <span>{item.license}</span> : null}
                  </span>
                </div>
                <button
                  type="button"
                  className="hm-btn hm-btn-sm hm-sound-lib__add"
                  disabled={!hasProject || disabled || isImporting}
                  title="插入当前播放头位置（背景音乐轨 A3）"
                  onClick={() => void handleImport(item)}
                >
                  {isImporting ? "…" : "+"}
                </button>
              </li>
            );
          })}
        </ul>
      )}
    </section>
  );
}
