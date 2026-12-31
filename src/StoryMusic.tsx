import { useEffect, useMemo, useState, type CSSProperties } from "react";
import { invoke } from "@tauri-apps/api/core";
import { formatDurationShort, publicErr } from "./editorTools";
import type { AudioMixSettings, ProjectFile } from "./LocalEditor";
import { musicDensityNames, type MusicDensity } from "./scriptProfile";
import { Icon } from "./EditorIcon";

type Span = [number, number];
interface Ducking {
  spans: Span[];
  system_spans?: Span[];
  detected: number;
  attack_ms: number;
  release_ms: number;
  gain: number;
  system_gain?: number;
  continuous_ambient_detected?: boolean;
}
type Scene = {
  start_ms: number; end_ms: number; profile: string; name: string; emotion: string; evidence: string;
  intensity: number; sound_role?: string; dramatic_function?: string; rectified_from_silence?: boolean;
  local_silence_tail_ms?: number; local_silence_head_ms?: number;
  picks: { name: string; bpm: number | null; offset_ms: number; duration_ms: number }[];
};
interface MicroFlag {
  code: string;
  level: string;
  start_ms: number;
  end_ms: number;
  reduce_db?: number;
  message: string;
}
interface MusicAuditSummary {
  audible_bgm_coverage_ratio?: number;
  bgm_coverage_ratio?: number;
  unique_track_count?: number;
  passed?: boolean;
  anomalies?: { code: string; severity: string; message: string }[];
  micro_flags?: MicroFlag[];
}
interface LibraryRootSummary {
  path: string;
  enabled: boolean;
  policy: "auto_and_manual" | "highlight_and_manual_only";
  label: string;
}
interface LocalLibraryStatus {
  roots: LibraryRootSummary[];
  total_music: number;
  instrumental_count: number;
  vocal_cn_count: number;
  vocal_foreign_count: number;
  paired_song_count: number;
  excluded_sfx_count: number;
  offline_count: number;
  managed_ai_count?: number;
}
interface Plan {
  project_id: string;
  revision: number;
  tracks: number;
  music_density?: MusicDensity;
  rectified_silence_count?: number;
  ducking: Ducking;
  scenes: Scene[];
  library_coverage?: { missing_moods?: { dramatic_function: string; licensed_library_suggestion: string }[] };
  music_audit?: MusicAuditSummary;
}

function spanGainAt(spans: Span[], gain: number, attack: number, release: number, at: number) {
  if (!spans.length || gain >= 1) return 1;
  // 有序区间互不重叠；二分定位下一句，避免整集播放时逐帧遍历全部字幕。
  let lo = 0, hi = spans.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (spans[mid][1] + release <= at) lo = mid + 1;
    else hi = mid;
  }
  const span = spans[lo];
  if (!span || at + attack < span[0]) return 1;
  const phase = Math.max(0, (span[0] - at) / attack, (at - span[1]) / release);
  return gain + (1 - gain) * (0.5 - 0.5 * Math.cos(Math.PI * phase));
}

export function autoLevel(curve: Ducking, at: number) {
  const { attack_ms: attack, release_ms: release } = curve;
  const base = spanGainAt(curve.spans, curve.gain, attack, release, at);
  if (!curve.system_spans?.length || curve.system_gain === undefined || curve.system_gain >= base) return base;
  return Math.min(base, spanGainAt(curve.system_spans, curve.system_gain, attack, release, at));
}

export function useStoryMusic(project: ProjectFile | null, mix: AudioMixSettings) {
  const [library, setLibrary] = useState<{ id: string; paths: string[] }>();
  const [plan, setPlan] = useState<Plan | null>(null);
  const [error, setError] = useState("");
  const [scan, setScan] = useState(0);
  const [loading, setLoading] = useState(false);
  const id = project?.project_id;
  const paths = useMemo(() => library && library.id === id ? library.paths : [], [library, id]);
  const density: MusicDensity = (mix.music_density as MusicDensity | undefined) || "standard";
  const vocalPolicy = mix.vocal_policy || "auto";

  useEffect(() => {
    if (!project) return;
    let current = true;
    setLoading(true);
    setError("");
    const timer = window.setTimeout(() => {
      invoke<Plan>("editor_music_plan", { paths, musicDensity: density, vocalPolicy }).then((next) => {
        if (current && next.project_id === project.project_id && next.revision === project.revision) setPlan(next);
      }).catch((err) => {
        if (current) setError(publicErr(err, "无法分析当前素材，请重新选择配乐"));
      }).finally(() => { if (current) setLoading(false); });
    }, 80);
    return () => { current = false; window.clearTimeout(timer); };
  }, [project, paths, density, vocalPolicy, scan]);

  const valid = plan && plan.project_id === id && plan.revision === project?.revision ? plan : null;
  const ducking = useMemo<Ducking>(() => {
    const attack = mix.music_attack_ms ?? 500;
    const release = mix.music_release_ms ?? 1200;
    const bridgeGap = mix.music_bridge_gap_ms ?? 4500;
    const gain = mix.music_duck === false ? 1 : 10 ** (-(mix.music_duck_db ?? 4.8) / 20);
    if (
      valid &&
      valid.ducking.attack_ms === attack &&
      valid.ducking.release_ms === release &&
      (mix.music_bridge_gap_ms == null ||
        mix.music_bridge_gap_ms === (project?.audio_mix?.music_bridge_gap_ms ?? null))
    ) {
      return { ...valid.ducking, gain };
    }
    // 后台检测返回前或手动覆写预卷/桥接时，即时使用时间轴已有的对白区间。
    const cues: Span[] = [];
    if (project && !mix.mute_original_audio && mix.original_volume > 0) {
      const track = project.tracks.find((t) => t.kind === "video");
      if (track && !track.muted && track.volume > 0) {
        const sources = new Set(project.source_media.filter((m) => m.has_audio).map((m) => m.media_id));
        for (const c of track.clips) {
          if (c.muted || c.volume <= 0 || !sources.has(c.media_id)) continue;
          for (const sub of project.subtitles) {
            const a = Math.max(c.start_ms, sub.start_ms), b = Math.min(c.start_ms + c.duration_ms, sub.end_ms);
            if (b > a) cues.push([a, b]);
          }
        }
      }
    }
    for (const c of project?.audio_clips ?? []) {
      if (c.track_id === "a2" && mix.dub_volume > 0 && !c.muted && c.volume > 0) cues.push([c.start_ms, c.start_ms + c.duration_ms]);
    }
    const spans: Span[] = [];
    for (const cue of cues.sort((a,b) => a[0] - b[0])) {
      const last = spans[spans.length - 1];
      if (last && cue[0] <= last[1] + bridgeGap) last[1] = Math.max(last[1], cue[1]);
      else spans.push(cue);
    }
    return { spans, gain, attack_ms: attack, release_ms: release, detected: 0 };
  }, [valid, mix, project]);

  const pick = async () => {
    if (!id) return;
    try {
      const files = await invoke<string[] | null>("editor_pick_music_pool");
      if (files?.length) {
        setPlan(null);
        setLibrary({ id, paths: files });
      }
    } catch (err) {
      setError(publicErr(err, "读取配乐失败"));
    }
  };
  return {
    ducking, plan: valid, error, loading, paths, pick, retry: () => setScan((n) => n + 1),
    reset: () => { setPlan(null); setLibrary(undefined); },
  };
}
type MusicState = ReturnType<typeof useStoryMusic>;

function withCurrentOption(base: number[], cur: number): number[] {
  return base.includes(cur) ? base : [...base, cur].sort((a, b) => a - b);
}

export function DuckControls({ curve, mix, change, time, busy }: {
  curve: Ducking; mix: AudioMixSettings; change: (patch: Partial<AudioMixSettings>) => void;
  time: number; busy: boolean;
}) {
  const on = mix.music_duck !== false;
  const db = mix.music_duck_db ?? 4.8;
  const attack = mix.music_attack_ms ?? 500;
  const release = mix.music_release_ms ?? 1200;
  const bridgeGap = mix.music_bridge_gap_ms ?? 4500;
  const dbOpts = withCurrentOption([3.2, 4.5, 4.8, 5.5, 6.5, 8, 10, 12, 15, 18], db);
  const relOpts = withCurrentOption([350, 500, 720, 1000, 1200, 1400, 1500, 1600, 2000], release);
  const atkOpts = withCurrentOption([120, 160, 250, 350, 500, 650, 800], attack);
  const gapOpts = withCurrentOption([0, 500, 1200, 2500, 4000, 4500, 6000, 9000], bridgeGap);
  const level = autoLevel(curve, time);
  return <section className="hm-tool-card hm-duck-controls">
    <label className="hm-check-row">
      <input type="checkbox" checked={on} disabled={busy} onChange={(e) => change({ music_duck: e.target.checked })} />
      <strong>对白自动避让</strong>
      <span className="hm-duck-meter">{!on ? "已关闭" : level < .999 ? (20 * Math.log10(level)).toFixed(1) + " dB" : "原音量"}</span>
    </label>
    {on && <>
      <div className="hm-time-pair">
        <label className="hm-field">配乐降低
          <select value={db} disabled={busy} onChange={(e) => change({ music_duck_db: +e.target.value })}>
            {dbOpts.map((v) => <option key={v} value={v}>−{v} dB</option>)}
          </select>
        </label>
        <label className="hm-field">平滑恢复
          <select value={release} disabled={busy} onChange={(e) => change({ music_release_ms: +e.target.value })}>
            {relOpts.map((v) => <option key={v} value={v}>{v} ms</option>)}
          </select>
        </label>
      </div>
      <div className="hm-time-pair">
        <label className="hm-field">提前淡入
          <select value={attack} disabled={busy} onChange={(e) => change({ music_attack_ms: +e.target.value })}>
            {atkOpts.map((v) => <option key={v} value={v}>{v} ms</option>)}
          </select>
        </label>
        <label className="hm-field">句间桥接
          <select value={bridgeGap} disabled={busy} onChange={(e) => change({ music_bridge_gap_ms: +e.target.value })}>
            {gapOpts.map((v) => <option key={v} value={v}>{v} ms</option>)}
          </select>
        </label>
      </div>
      <small>{curve.spans.length ? "已识别 " + curve.spans.length + " 段对白 · 提前 " + curve.attack_ms + " ms 降低配乐" :
        "将依据字幕和本机人声检测调整配乐"}{curve.detected > 0 && "（含人声检测）"}
        {(curve.system_spans?.length ?? 0) > 0 && ` · 系统播报独立保护 ${curve.system_spans!.length} 段`}
      </small>
    </>}
  </section>;
}

export function StoryPanel({ state, mix, time, change, seek, apply, busy, locked, refreshKey = 0, onLibraryMutated }: {
  state: MusicState; time: number; mix: AudioMixSettings; change: (patch: Partial<AudioMixSettings>) => void;
  seek: (t: number) => void; apply: () => void; busy: boolean; locked: boolean;
  refreshKey?: number; onLibraryMutated?: () => void;
}) {
  const { plan, ducking, error, loading, pick } = state;
  const active = plan?.scenes.find((row) => time >= row.start_ms && time < row.end_ms) ?? plan?.scenes[0];
  const density: MusicDensity = (mix.music_density as MusicDensity | undefined) || "standard";
  const vocalPolicy = mix.vocal_policy || "auto";
  const [freshAudit, setFreshAudit] = useState<{ projectId: string; revision: number; data: MusicAuditSummary } | null>(null);
  const [auditing, setAuditing] = useState(false);
  const [auditErr, setAuditErr] = useState("");
  const audit =
    freshAudit && plan && freshAudit.projectId === plan.project_id && freshAudit.revision === plan.revision
      ? freshAudit.data
      : plan?.music_audit;
  const missingMoods = plan?.library_coverage?.missing_moods ?? [];
  const microFlags = audit?.micro_flags ?? [];
  const [mapMode, setMapMode] = useState<"mood" | "duck">("mood");
  const [libStatus, setLibStatus] = useState<LocalLibraryStatus | null>(null);
  const [libBusy, setLibBusy] = useState(false);
  const [backfillMsg, setBackfillMsg] = useState("");

  const refreshAudit = async () => {
    if (!plan || auditing) return;
    setAuditing(true);
    setAuditErr("");
    try {
      const next = await invoke<MusicAuditSummary>("editor_music_audit", {
        musicDensity: density,
        persistAudit: false,
      });
      setFreshAudit({ projectId: plan.project_id, revision: plan.revision, data: next });
    } catch (err) {
      setAuditErr(publicErr(err, "刷新配乐质检失败"));
    } finally {
      setAuditing(false);
    }
  };

  useEffect(() => {
    let alive = true;
    invoke<LocalLibraryStatus>("editor_library_status")
      .then((res) => { if (alive) setLibStatus(res); })
      .catch(() => {});
    return () => { alive = false; };
  }, [plan?.tracks, plan?.revision, refreshKey]);

  const mountFolder = async () => {
    setLibBusy(true);
    try {
      const next = await invoke<LocalLibraryStatus | null>("editor_library_pick_and_add_root", {
        policy: "auto_and_manual",
      });
      if (next) {
        setLibStatus(next);
        state.retry();
        onLibraryMutated?.();
      }
    } catch (err) {
      window.alert(publicErr(err, "挂载本地曲库失败"));
    } finally {
      setLibBusy(false);
    }
  };

  const toggleRootPolicy = async (root: LibraryRootSummary) => {
    setLibBusy(true);
    try {
      const nextPolicy =
        root.policy === "auto_and_manual" ? "highlight_and_manual_only" : "auto_and_manual";
      const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
        params: { action: "set_root_state", path: root.path, policy: nextPolicy },
      });
      setLibStatus(next);
      state.retry();
    } catch (err) {
      window.alert(publicErr(err, "切换曲库策略失败"));
    } finally {
      setLibBusy(false);
    }
  };

  const rescanLib = async () => {
    setLibBusy(true);
    try {
      const next = await invoke<LocalLibraryStatus>("editor_library_configure", {
        params: { action: "rescan" },
      });
      setLibStatus(next);
      state.retry();
      onLibraryMutated?.();
    } finally {
      setLibBusy(false);
    }
  };

  const backfillAi = async () => {
    setLibBusy(true);
    setBackfillMsg("");
    try {
      const next = await invoke<
        LocalLibraryStatus & {
          backfill?: {
            scanned_done_receipts: number;
            newly_archived_count: number;
            already_archived_count: number;
            skipped_short_count: number;
            skipped_removed_count?: number;
            failed_count?: number;
          };
        }
      >("editor_library_configure", {
        params: { action: "backfill_ai" },
      });
      setLibStatus(next);
      state.retry();
      onLibraryMutated?.();
      const b = next.backfill;
      if (b) {
        const extraShort = b.skipped_short_count ? `，跳过短曲 ${b.skipped_short_count} 首` : "";
        const extraRemoved = b.skipped_removed_count ? `，跳过已删 ${b.skipped_removed_count} 首` : "";
        const extraFail = b.failed_count ? `，失败 ${b.failed_count} 首` : "";
        setBackfillMsg(
          `已扫描 ${b.scanned_done_receipts} 条记录：新入库 ${b.newly_archived_count} 首，已在库 ${b.already_archived_count} 首${extraShort}${extraRemoved}${extraFail}`,
        );
      }
    } catch (err) {
      setBackfillMsg(publicErr(err, "补齐历史 AI 配乐失败"));
    } finally {
      setLibBusy(false);
    }
  };

  const totalDurMs = Math.max(1, plan?.scenes.reduce((m, s) => Math.max(m, s.end_ms), 0) ?? 1);

  return <>
    <section className="hm-tool-card hm-story-panel">
      <div className="hm-inspector-head"><h3>剧情配乐（纯配乐 + 高光歌曲）</h3><small>{loading ? "本机分析中…" : (plan?.tracks ?? 0) + " 首候选"}</small></div>
      <div className="hm-time-pair">
        <label className="hm-field">配乐密度
          <select aria-label="配乐密度" value={density} disabled={busy || loading}
            onChange={(e) => change({ music_density: e.target.value as MusicDensity })}>
            {(Object.entries(musicDensityNames) as [MusicDensity, string][]).map(([k, label]) => (
              <option key={k} value={k}>{label}</option>
            ))}
          </select>
        </label>
        <label className="hm-field">人声歌曲策略
          <select aria-label="人声歌曲策略" value={vocalPolicy} disabled={busy || loading}
            onChange={(e) => change({ vocal_policy: e.target.value })}>
            <option value="auto">智能混排（高光/集尾可用歌）</option>
            <option value="instrumental_only">仅纯器乐配乐</option>
            <option value="prefer_songs_on_highlights">高光优先歌曲</option>
          </select>
        </label>
      </div>
      {audit && (
        <div style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
          <small>
            覆盖率 {Math.round((audit.audible_bgm_coverage_ratio ?? audit.bgm_coverage_ratio ?? 0) * 100)}%
            {" · "}{audit.unique_track_count ?? 0} 首曲目
            {(plan?.rectified_silence_count ?? 0) > 0 ? ` · 已自动纠偏 ${plan!.rectified_silence_count} 处过度静音` : ""}
          </small>
          <button type="button" className="hm-btn hm-btn-sm" disabled={auditing || busy || !plan} onClick={() => void refreshAudit()}>
            {auditing ? "质检中…" : "刷新成片质检"}
          </button>
        </div>
      )}
      {!audit && plan && (
        <div style={{ display: "flex", justifyContent: "flex-end" }}>
          <button type="button" className="hm-btn hm-btn-sm" disabled={auditing || busy} onClick={() => void refreshAudit()}>
            {auditing ? "质检中…" : "刷新成片质检"}
          </button>
        </div>
      )}
      {auditErr && <div className="hs-warning" role="alert">{auditErr}</div>}
      {audit?.anomalies?.filter((a) => a.severity === "error").map((a) => (
        <div key={a.code} className="hs-warning" role="alert">{a.message}</div>
      ))}
      {missingMoods.length > 0 && (
        <small>待补情绪曲目：{missingMoods.map((m) => m.dramatic_function).join("、")}</small>
      )}
      {active && <>
        <div className="hm-story-now">
          <strong>
            {active.emotion} · {active.name}
            {active.sound_role === "diegetic_music" ? "（剧情内音乐）" : active.sound_role === "dramatic_bgm" ? "（剧情 BGM）" : ""}
            {active.dramatic_function && active.dramatic_function !== "留白" ? ` · ${active.dramatic_function}` : ""}
          </strong>
          <span>
            {active.evidence}
            {(active.local_silence_tail_ms ?? 0) > 0 ? ` · 尾段留白 ${(active.local_silence_tail_ms! / 1000).toFixed(1)}s` : ""}
          </span>
        </div>
        <div className="hm-action-pair" style={{ gap: 4 }}>
          <button type="button" className={`hm-btn hm-btn-sm ${mapMode === "mood" ? "hm-btn-primary" : ""}`}
            onClick={() => setMapMode("mood")}>情绪分段</button>
          <button type="button" className={`hm-btn hm-btn-sm ${mapMode === "duck" ? "hm-btn-primary" : ""}`}
            onClick={() => setMapMode("duck")}>对白闪避梯形图</button>
        </div>
        {mapMode === "mood" ? (
          <div className="hm-story-map" role="group" aria-label="剧情情绪分段">
            {plan?.scenes.map((row) => (
              <button type="button" key={row.start_ms} title={formatDurationShort(row.start_ms) + " · " + row.emotion + " · " + row.name + " · " + row.evidence}
                aria-label={formatDurationShort(row.start_ms) + " " + row.name} aria-pressed={row === active}
                style={{flexGrow: row.end_ms - row.start_ms, "--strength": row.intensity} as CSSProperties}
                onClick={() => seek(row.start_ms)} />
            ))}
          </div>
        ) : (
          <svg viewBox="0 0 240 42" style={{ width: "100%", height: 42, background: "#0f131a", borderRadius: 6 }} aria-label="对白闪避梯形图">
            <rect x="0" y="0" width="240" height="42" fill="transparent" />
            {ducking.spans.map(([a, b], i) => {
              const x0 = Math.max(0, ((a - ducking.attack_ms) / totalDurMs) * 240);
              const x1 = Math.max(x0, (a / totalDurMs) * 240);
              const x2 = Math.min(240, (b / totalDurMs) * 240);
              const x3 = Math.min(240, ((b + ducking.release_ms) / totalDurMs) * 240);
              const dropY = 8 + (1 - ducking.gain) * 26;
              return (
                <path
                  key={`${i}-${a}`}
                  d={`M${x0.toFixed(1)},8 L${x1.toFixed(1)},${dropY.toFixed(1)} L${x2.toFixed(1)},${dropY.toFixed(1)} L${x3.toFixed(1)},8 Z`}
                  fill="rgba(117,228,192,0.22)"
                  stroke="#75e4c0"
                  strokeWidth="1"
                />
              );
            })}
            <line
              x1={Math.min(240, (time / totalDurMs) * 240)}
              x2={Math.min(240, (time / totalDurMs) * 240)}
              y1="0"
              y2="42"
              stroke="#fff"
              strokeWidth="1"
            />
          </svg>
        )}
        <div className="hm-story-range">
          <span>{formatDurationShort(active.start_ms)} – {formatDurationShort(active.end_ms)}</span>
          <span>{plan?.scenes.length} 个情绪段</span>
        </div>
        <div className="hm-story-pick">
          {active.profile === "silence" ? <small>此段不铺背景音乐，保留原声与情绪停顿。</small> : active.picks[0] ? <>
            <span className="hm-ellipsis" title={active.picks[0].name}>{active.picks[0].name}</span>
            <small title={active.picks[0].bpm ? `${active.picks[0].bpm} BPM` : undefined}>
              从 {formatDurationShort(active.picks[0].offset_ms)} 起
            </small>
          </> : <small>选择本地曲目，或挂载本地音乐/歌曲库目录。</small>}
        </div>
      </>}
      {microFlags.length > 0 && (
        <details className="hm-media-fold">
          <summary>20ms 微观声学体检（{microFlags.length} 处待复听）</summary>
          <ul style={{ listStyle: "none", margin: "6px 0 0", padding: 0, display: "flex", flexDirection: "column", gap: 4 }}>
            {microFlags.slice(0, 12).map((fl, i) => (
              <li key={`${fl.code}-${fl.start_ms}-${i}`} style={{ fontSize: 11, color: fl.level === "high" ? "#fda4af" : "#fcd34d" }}>
                <button type="button" className="hm-link-btn" onClick={() => seek(fl.start_ms)}>
                  {formatDurationShort(fl.start_ms)}
                </button>{" "}
                {fl.message}
              </li>
            ))}
          </ul>
        </details>
      )}
      {error && <div className="hs-warning" role="alert">{error} <button type="button" className="hm-link-btn" onClick={state.retry}>重试</button></div>}
      <div className="hm-action-pair">
        <button type="button" className="hm-btn hm-flex-1" onClick={pick} disabled={busy || loading}><Icon name="folder" size={14} />临时选曲</button>
        <button type="button" className="hm-btn hm-btn-primary hm-flex-1" onClick={apply}
          title="按情绪重排 A3 配乐与高光歌曲（不加音效），可撤销"
          disabled={!plan?.tracks || !plan.scenes.some(s => s.picks.length > 0) || busy || loading || locked || !!error}>应用匹配</button>
      </div>
      <small>{locked ? "请先解锁配乐片段" : plan?.tracks === 1 ? "按强弱选段，应用后可撤销" : "仅自动排布 A3 配乐与歌曲，不加音效"}
        {state.paths.length > 0 && <button type="button" className="hm-link-btn" onClick={state.reset}>用曲库</button>}
      </small>
    </section>
    <details className="hm-media-fold">
      <summary>本地持久化曲库{libStatus ? `（纯配乐 ${libStatus.instrumental_count} · 歌曲 ${libStatus.vocal_cn_count + libStatus.vocal_foreign_count}）` : ""}</summary>
      <div style={{ display: "flex", flexDirection: "column", gap: 6, marginTop: 6, fontSize: 11 }}>
        {libStatus && (
          <small>
            已过滤音效 {libStatus.excluded_sfx_count} 条 · 成对伴奏 {libStatus.paired_song_count} 组
            {(libStatus.managed_ai_count ?? 0) > 0 ? ` · AI沉淀 ${libStatus.managed_ai_count} 首` : ""}
            {libStatus.offline_count > 0 ? ` · 离线 ${libStatus.offline_count} 条` : ""}
          </small>
        )}
        {libStatus?.roots?.map((r) => (
          <div key={r.path} style={{ display: "flex", alignItems: "center", justifyContent: "space-between", gap: 6 }}>
            <span className="hm-ellipsis" title={r.path}>{r.label || r.path}</span>
            <button type="button" className="hm-btn hm-btn-sm" disabled={libBusy} onClick={() => void toggleRootPolicy(r)}>
              {r.policy === "auto_and_manual" ? "主力" : "仅高光"}
            </button>
          </div>
        ))}
        <div className="hm-action-pair">
          <button type="button" className="hm-btn hm-btn-sm hm-flex-1" disabled={libBusy} onClick={() => void mountFolder()}>
            ＋ 挂载目录
          </button>
          <button type="button" className="hm-btn hm-btn-sm" disabled={libBusy} onClick={() => void backfillAi()}>
            补齐历史AI
          </button>
          <button type="button" className="hm-btn hm-btn-sm" disabled={libBusy} onClick={() => void rescanLib()}>
            重扫
          </button>
        </div>
        {backfillMsg && <small>{backfillMsg}</small>}
      </div>
    </details>
    <details className="hm-media-fold">
      <summary>高级 · 对白避让</summary>
      <DuckControls curve={ducking} mix={mix} time={time} busy={busy} change={change} />
    </details>
  </>;
}
