import { ReviewPlayback } from "./reviewPlayback";
import { incompatibleVersions } from "./projectUpdates";
import type { Guidance } from "./TimedTools";
import { useState, useRef, useEffect, type PointerEvent } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { ProjectFile, EditorActionResult } from "./LocalEditor";
import type { ReviewNote } from "./ReviewNotesPanel";
import { framePoint, frameProjectTime, projectFrameTime, overlayMove, diffSummary, reviewNoteTime, parseExecutableReviewNote, REVIEW_RAMP_MS } from "./reviewNoteParser";
import "./ReviewWorkspace.css";

type Params = Record<string, unknown>;
export type Box = { x: number; y: number; w: number; h: number };
type Version = { id: string; parent?:string|null; artifact_id?:string; revision: number; width: number; height: number; duration_ms: number; fps?: number; has_audio?: boolean; time_jumps?: [number,number][] };
export type Workspace = {
  sound_style?: {beats:Record<string,unknown>;series?:{series_key:string;scope:string;version:string;local_series_id:string;number:number;limited:boolean};manual:Record<string,string[]>};
  guidance?: Guidance;
  edits?: {gaps:unknown[];pending:string[];reviewed?:string};
  acceptance?:Record<string,{report:{status:string}}>;
  versions: Version[];
  decisions: { draft_id: string; turn: string; revision: number; author: string; reverted: boolean }[];
};

export function workspaceAction(p: ProjectFile, method: string, params: Params = {}) {
  return invoke<EditorActionResult>("editor_workspace_action", { method, params: {
    ...params, expected_project_id: p.project_id, expected_write_seq: p.write_seq, expected_revision: p.revision,
  } });
}

export async function proposeFix(p: ProjectFile, ops: Params[], notes: ReviewNote[], summary: string) {
  return workspaceAction(p, "draft.propose", { ops, resolves_note_ids: notes.map(n => n.note_id),
    source: "review", author: "human", summary, idempotency_key: crypto.randomUUID() });
}

export function acceptFix(res: EditorActionResult) {
  const draft = res.data.draft as { draft_id: string };
  return workspaceAction(res.project, "draft.apply", { draft_id: draft.draft_id,
    plan_digest: res.data.plan_digest, idempotency_key: crypto.randomUUID() });
}

type ThumbnailProps = { project: ProjectFile; note: ReviewNote; onJump: () => void; onRetry?: () => void };

export function ReviewThumbnail(props: ThumbnailProps) {
  const {project, note} = props;
  // 同一批注可以换帧、改框或随工程切换。旧图不能留在新位置，失败重试也要用新快照。
  const key = JSON.stringify([project.project_id, project.write_seq, note.note_id, note.update_seq, note.region]);
  return <CropThumbnail key={key} {...props} />;
}

function CropThumbnail({ project, note, onJump, onRetry }: ThumbnailProps) {
  const [src, setSrc] = useState("");
  const [attempt, setAttempt] = useState(0);
  const marker = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    let current = true;
    const observer = new IntersectionObserver(entries => {
      if (!current || !entries.some(entry => entry.isIntersecting)) return;
      observer.disconnect();
      workspaceAction(project, "review.image", { note_id: note.note_id })
        .then(({data}) => {
          if (!current) return;
          const matches = data.note_id === note.note_id && data.version_id === note.region?.version_id;
          setSrc(matches && typeof data.image === "string" && data.image.startsWith("data:image/png;base64,")
            ? data.image : "unavailable");
        })
        .catch(() => { if (current) setSrc("unavailable"); });
    });
    if (marker.current) observer.observe(marker.current);
    return () => { current = false; observer.disconnect(); };
  }, [attempt, project.project_id, project.write_seq, note.note_id, note.update_seq]);
  if (!src) return <span ref={marker}>读取画面…</span>;
  if (src === "unavailable") return <button type="button" className="hm-link-btn"
    title="请检查封存文件是否完整，再重新读取裁图"
    onClick={() => { setSrc(""); setAttempt(n => n+1); onRetry?.(); }}>裁图不可用 · 重试</button>;
  return <button type="button" className="hm-link-btn" onClick={onJump} aria-label="查看批注所在合成帧">
    <img alt="批注所在合成帧" src={src} onError={() => setSrc("unavailable")}
      style={{maxWidth:104,maxHeight:56,objectFit:"contain"}} />
  </button>;
}

export function ReviewWorkspace({ project: p, at, initialNote, close, apply }: {
  project: ProjectFile; at: number; initialNote?: ReviewNote; close: () => void;
  apply: (res: EditorActionResult, label: string) => void;
}) {
  const versions = p.workspace?.versions || [];
  const modal = useRef<HTMLDialogElement>(null);
  const video = useRef<HTMLVideoElement>(null);
  const origin = useRef<{ x: number; y: number } | null>(null);
  const [version, select] = useState(initialNote?.region?.version_id || versions[versions.length - 1]?.id || "");
  const [before, setBefore] = useState(initialNote?.region?.version_id || versions[versions.length - 2]?.id || "");
  const noteTime = (note: ReviewNote) => reviewNoteTime(note, p.tracks.find(t => t.track_id === "v1")?.clips
    .reduce((max,c) => Math.max(max,c.start_ms+c.duration_ms),0) ?? 0);
  const [ms, setMs] = useState(() => initialNote?.region?.frame_ms ??
    projectFrameTime(initialNote ? noteTime(initialNote) : at, versions.find(x => x.id === version)?.time_jumps));
  const [box, setBox] = useState<Box | undefined>(initialNote?.region?.rect);
  const [end, setEnd] = useState("");
  const [target, setTarget] = useState("");
  const [comment, setComment] = useState("");
  const [recipient, setRecipient] = useState("");
  const [expect, setExpect] = useState<string>();
  const [verdict, setVerdict] = useState("");
  const [diffError, setDiffError] = useState("");
  const [comparison, setComparison] = useState<{before:string; after:string; id:string}>();
  const [priorComparison,setPriorComparison] = useState("");
  const [path, setPath] = useState("");
  const [mediaId, setMediaId] = useState(p.source_media[0]?.media_id || "");
  const [startMs, setStart] = useState(0);
  const [endMs, setStop] = useState("");
  const [capability, setCapability] = useState("picture");
  const [paths, setPaths] = useState("");
  const request = {media_id:mediaId, capability, start_ms:startMs, end_ms:endMs ? +endMs : undefined};
  const [queue, setQueue] = useState("");
  const [url, setUrl] = useState("");
  const [viewFailed, setViewFailed] = useState(false);
  const [viewAttempt, setViewAttempt] = useState(0);
  const retryView = () => setViewAttempt(n => n+1);
  const [playbackId, setPlaybackId] = useState("");
  const playback = useRef(new ReviewPlayback());
  const [heard, setHeard] = useState(0);
  const [listening, setListening] = useState(false);
  const [receiptMs, setReceiptMs] = useState(0);
  const clock = useRef({id:"",running:false,chain:Promise.resolve(),failed:false});
  function playbackState(playing:boolean) {
    const state=clock.current;
    if(!state.id || state.running===playing) return;
    state.running=playing;
    state.chain=state.chain.then(()=>invoke<void>("editor_review_playback",{playbackId:state.id,playing}))
      .catch(()=>{
        state.failed=true;
        if(clock.current===state) show("封存播放会话已变化，请重新打开审片页后再试听。");
      });
  }
  function interrupt() {
    playback.current.stop();
    playbackState(false);
  }
  function sample(el: HTMLVideoElement, ending=false) {
    const audible = (!el.paused || ending) && !el.seeking && !el.muted && el.volume > 0 &&
      el.playbackRate === 1 && !document.hidden;
    if (!ending) playbackState(audible);
    playback.current.sample(Math.floor(el.currentTime*1000),performance.now(),audible);
    if (ending) interrupt();
    setHeard(playback.current.spans(el.played, Math.floor(el.duration*1000))
      .reduce((total,[a,b])=>total+b-a,0));
  }
  const [busy, setBusy] = useState(false);
  const [result, show] = useState("");
  const [pending, confirm] = useState<{ label: string; act: () => Promise<EditorActionResult> }>();
  const v = versions.find(x => x.id === version);
  const sameRevision = p.last_delivery?.project_id === p.project_id && p.last_delivery?.revision === p.revision;
  const [verifiedArtifact, setVerifiedArtifact] = useState<string>();
  const [unavailable, setUnavailable] = useState(false);
  const canSeal = sameRevision && verifiedArtifact === p.last_delivery?.artifact_id;
  useEffect(() => {
    setUnavailable(false);
    setReceiptMs(0);
    setVerifiedArtifact(undefined);
    if (!sameRevision) return;
    let active = true;
    void workspaceAction(p, "qc.saved").then(({data}) => {
      if (!active) return;
      const id = p.last_delivery?.artifact_id;
      const fresh = !!id && data.artifact_id === id && data.status !== "stale";
      setVerifiedArtifact(fresh ? id : undefined);
      const music = data.music_evidence as {mix_heard_ms?:number}|undefined;
      setReceiptMs(fresh ? music?.mix_heard_ms ?? 0 : 0);
      setUnavailable(!fresh);
    }).catch(() => { if (active) { setVerifiedArtifact(undefined); setUnavailable(true); } });
    return () => { active = false; };
  }, [sameRevision, p.project_id,p.last_delivery?.artifact_id,p.write_seq]);
  const latestArtifact = canSeal && v?.artifact_id === p.last_delivery?.artifact_id;
  const [requiredMs,setRequiredMs] = useState(0);
  const parentIndex = versions.findIndex(x => x.id === v?.parent);
  const baseVersion = versions.find(x => x.id === before);
  const silent = v?.has_audio === false && baseVersion?.has_audio === false;
  const defaults = silent ? '{"visual":[]}' : '{"visual":[],"audio":[]}';
  const projectTime = frameProjectTime(ms,v?.time_jumps);
  const notes = p.review_notes?.filter(n => n.region || n.status === "addressed") || [];
  useEffect(() => { modal.current?.showModal(); }, []);
  useEffect(()=>{
    setPriorComparison("");
    if(!latestArtifact || !before || before!==v?.parent || expect!==undefined) return;
    let current=true;
    workspaceAction(p,"qc.comparisons",{version_id:version}).then(({data})=>{
      if (current && Array.isArray(data.ids) && data.ids.length===1) setPriorComparison(String(data.ids[0]));
    }).catch(()=>{if(current)setDiffError("无法载入历史对照，请重新核验。");});
    return ()=>{current=false;};
  },[version,before,expect,latestArtifact,v?.parent,p.project_id,p.write_seq]);
  useEffect(() => { setComparison(undefined); setVerdict(""); setDiffError(""); }, [version,before,expect,p.project_id,p.revision,p.last_delivery?.artifact_id]);
  useEffect(() => { confirm(undefined); }, [version,p.project_id]);
  useEffect(() => {
    setViewFailed(false);
    setUrl("");
    setPlaybackId("");
    clock.current={id:"",running:false,chain:Promise.resolve(),failed:false};
    playback.current=new ReviewPlayback();
    setHeard(0);
    setListening(false);
    if (!version) return;
    let active = true;
    const visibility = () => {
      if(document.hidden) interrupt();
      else if(video.current && !video.current.paused) sample(video.current);
    };
    document.addEventListener("visibilitychange",visibility);
    workspaceAction(p, "version.view", { id: version }).then(r => {
      if(!active) return;
      clock.current.id=String(r.data.playback_id ?? "");
      setRequiredMs(Number(r.data.required_ms ?? Math.min(15000,Math.ceil((v?.duration_ms ?? 0)/4))));
      setUrl(String(r.data.url));
      setPlaybackId(clock.current.id);
    }).catch(() => { if (active) setViewFailed(true); });
    return () => {
      active = false;
      document.removeEventListener("visibilitychange",visibility);
      interrupt();
    };
  }, [version, p.project_id, viewAttempt]);
  const run = async (act: () => Promise<EditorActionResult>, label = "", preview?: (r: EditorActionResult) => void) => {
    setBusy(true);
    confirm(undefined);
    show("");
    setDiffError("");
    setVerdict("");
    try {
      const r = await act();
      if (label) apply(r, label);
      show(JSON.stringify(r.data, null, 2));
      confirm(undefined);
      preview?.(r);
    } catch (e) {
      if (e instanceof SyntaxError) setDiffError("预期变化范围格式有误，请填写一个有效的 JSON 对象，检查括号和逗号。");
      else show(String(e));
    }
    finally { setBusy(false); }
  };
  const offerCopy = (r: EditorActionResult) => {
    confirm({ label: "打开已生成的工程副本", act: () => invoke<EditorActionResult>("editor_open_project", { projectPath: r.data.project_path }) });
  };
  function point(e: PointerEvent<HTMLDivElement>) {
    const rect = e.currentTarget.getBoundingClientRect();
    return framePoint(e.clientX - rect.left, e.clientY - rect.top, rect.width, rect.height, v?.width || 0, v?.height || 0);
  }
  function jump(n: ReviewNote) {
    if (!n.region) {
      if (!v) return;
      const t = Math.min(v.duration_ms-1, projectFrameTime(noteTime(n),v.time_jumps));
      setBox(undefined); setTarget(""); setEnd(""); setMs(t);
      if (video.current) { video.current.pause(); video.current.currentTime=t/1000; }
      return;
    }
    if (viewFailed && version === n.region.version_id) retryView();
    select(n.region.version_id); setTarget(""); setEnd(""); setExpect(undefined);
    setMs(n.region.frame_ms);
    setBox(n.region.rect);
    setBefore(n.region.version_id);
    if (video.current && version === n.region.version_id) { video.current.pause(); video.current.currentTime = n.region.frame_ms / 1000; }
  }
  function preview(method: string, params: Params) {
    void run(() => workspaceAction(p, method, params), "", r => {
      confirm({ label: "确认应用预览", act: () => workspaceAction(p, method, { ...params, confirm: true, plan: r.data.plan }) });
    });
  }
  const choices = versions.map((item, i) => <option key={item.id} value={item.id}>封存 {i + 1} · r{item.revision} · {item.id.slice(0, 6)}</option>);
  return <dialog ref={modal} className="hm-review" aria-label="封存与局部返修" onCancel={close} onKeyDown={e => e.stopPropagation()}>
    <header><strong>封存与局部返修</strong><span>{p.name} · r{p.revision}</span><button onClick={close}>关闭</button></header>
    <fieldset disabled={busy}>
      <section>
        {p.schema_version !== "1.1" ? <button onClick={() => run(() => workspaceAction(p, "project.upgrade"), "", offerCopy)}>只读旧工程 · 创建升级副本</button>
        : <button disabled={!canSeal} onClick={() => run(() => workspaceAction(p, "version.seal"), "已封存当前成片", r => {
          const next = String(r.data.id);
          if (next !== version) { setBefore(String(r.data.parent ?? version)); select(next); setMs(0); setEnd(""); setTarget(""); setExpect(undefined); setBox(undefined); }
        })}>封存当前导出</button>}
        {sameRevision && !canSeal && <p role="status">{unavailable ? "成片、素材或回执无法核实，请恢复文件后重新打开，或重新导出。" : "正在核对本次导出…"}</p>}
        {p.last_delivery && !sameRevision && <p role="status">时间轴已修改，请重新导出后封存。仍可查看历史版本。</p>}
        {v && canSeal && !latestArtifact && <p>正在查看历史封存版，复核当前成片请切换至最新封存。</p>}
        {v && <select value={version} onChange={e => { select(e.target.value); setBox(undefined); setTarget(""); setEnd(""); setExpect(undefined); }}>{choices}</select>}
        <button onClick={() => run(() => workspaceAction(p, "project.recover"), "已核对发布状态并重新载入")}>恢复未完成提交</button>
        {v && viewFailed ? <div role="alert">
          封存文件不可用，请检查文件与摘要。
          <button type="button" onClick={retryView}>重试加载封存版</button>
        </div> : v && url ? <>
          <div className="hm-review-frame" style={{ aspectRatio: v.width / v.height, width: `min(100%, ${48 * v.width / v.height}vh)` }}
            onPointerDown={e => {
              const el=video.current;
              if (!el || el.seeking || !el.readyState) return;
              el.pause();
              setMs(Math.min(v.duration_ms-1,Math.floor(el.currentTime*1000)));
              origin.current = point(e);
              e.currentTarget.setPointerCapture(e.pointerId); setBox(undefined);
            }}
            onPointerMove={e => {
              const a = origin.current, b = point(e);
              if (a && b) setBox({x: Math.min(a.x,b.x), y: Math.min(a.y,b.y), w: Math.abs(a.x-b.x), h: Math.abs(a.y-b.y)});
            }}
            onPointerUp={() => { origin.current = null; }} onPointerCancel={() => { origin.current = null; }}>
            <video key={version} src={url} ref={video} onLoadedMetadata={e => { e.currentTarget.currentTime = Math.min(ms,v.duration_ms-1)/1000; }}
              onPlaying={e=>{setListening(true);sample(e.currentTarget)}}
              onPause={e=>{sample(e.currentTarget,true);setListening(false)}}
              onEnded={()=>{interrupt();setListening(false)}}
              onSeeking={interrupt} onWaiting={interrupt}
              onError={e => {
                if (video.current !== e.currentTarget) return;
                interrupt();
                setListening(false);
                setViewFailed(true);
              }}
              onVolumeChange={interrupt} onRateChange={interrupt}
              onTimeUpdate={e => { const el=e.currentTarget;setMs(Math.min(v.duration_ms-1,Math.floor(el.currentTime*1000)));
                if(!el.paused) sample(el);
              }} />
            {box && <i style={{ left: box.x/100+"%", top: box.y/100+"%", width: box.w/100+"%", height: box.h/100+"%" }} />}
          </div>
          <button onClick={() => { const el = video.current; if (el?.paused) {
            setBox(undefined);
            if(el.ended || ms >= v.duration_ms-1) el.currentTime=0;
            if(!document.hidden && !el.muted && el.volume>0 && el.playbackRate===1) playbackState(true);
            void el.play().catch(()=>{interrupt();show("播放失败，请检查封存文件和音频设备后重试。")});
          } else el?.pause(); }}>{listening ? "暂停" : "播放封存版"}</button>
          {latestArtifact && v.has_audio && <>
            <span>本次已播 {heard} ms · 本版已登记 {receiptMs} ms · 至少 {requiredMs} ms</span>
            <button disabled={listening || !playbackId || heard===0} onClick={()=>{
              const el=video.current;
              if(!el || !el.paused) return;
              const spans=playback.current.spans(el.played,v.duration_ms);
              void run(async()=>{
                const state=clock.current;
                await state.chain;
                if(state!==clock.current || state.failed || state.running || state.id!==playbackId) {
                  throw new Error("试听会话已变化，请暂停或重新打开审片页。");
                }
                return workspaceAction(p,"version.audition",{id:version,playback_id:playbackId,spans,confirm:true});
              },
                "已登记播放区间并复查配乐", r=>{
                  const a=r.data.audition_receipt as {mix_heard_ms?:number;ready_for_signoff?:boolean};
                  setReceiptMs(a?.mix_heard_ms ?? 0);
                  show(a?.ready_for_signoff ? "本版试听覆盖已达标，仍需核对联合质检与实际听感。" : "试听覆盖不足，请继续播放未听过的区间。");
                });
            }}>登记已播区间并复查配乐</button>
            <p>只计本版有声正常播放的区间，重复播放不累加。登记不等于确认听感。</p>
          </>}
          <input type="range" aria-label="代表帧" min={0} max={v.duration_ms-1} value={ms} onChange={e => {
            setMs(+e.target.value); setBox(undefined); setTarget(""); setEnd(""); if (video.current) video.current.currentTime = +e.target.value/1000;
          }} />{ms} ms
          <input placeholder="结束毫秒，默认单帧" type="number" min={ms} max={v.duration_ms} value={end} onChange={e => setEnd(e.target.value)} />
          <select value={target} onChange={e => setTarget(e.target.value)}>
            <option value="">仅定位画面</option>
            {v.revision === p.revision && p.overlays.filter(x => projectTime !== null && x.start_ms <= projectTime && x.end_ms > projectTime && !v.time_jumps?.some(([cut]) => x.start_ms < cut && cut <= projectTime)).map(o =>
              <option value={o.overlay_id} key={o.overlay_id}>{o.text} · {o.anchor}</option>)}
          </select>
          <textarea value={comment} onChange={e => setComment(e.target.value)} placeholder="拖框定位，选择包装后可填写「移至右上角」" />
          <button disabled={!comment.trim() || !box?.w || !box.h} onClick={() => run(() => workspaceAction(p, "review.add", {
            start_ms: ms, end_ms: end ? +end : ms, comment, category: "visual", target_type: target ? "overlay" : "region",
            target_id: target || undefined, region: {version_id: version, frame_ms: ms, rect: box}, idempotency_key: crypto.randomUUID(),
          }), "已保存封存帧批注", () => { setComment(""); setEnd(""); })}>保存框选批注</button>
        </> : v ? <p role="status">正在核对封存文件…</p> : <p>请先导出 MP4，再封存成片。审片画面包含本次导出的字幕与包装。</p>}
        <details><summary>画面与声音对照</summary>
          <select value={before} onChange={e => {setBefore(e.target.value);setExpect(undefined);}}><option value="">选择基准</option>{choices}</select> 对照当前封存
          {parentIndex >= 0 && before !== v?.parent && <p>本次对照仅供审片。联合质检须以封存 {parentIndex + 1} 为基准。
            <button onClick={() => {setBefore(v?.parent ?? "");setExpect(undefined);}}>切换到上一封存版</button></p>}
          {incompatibleVersions(v,baseVersion) && <p role="alert">两版帧率或画布不一致，无法证明逐帧对照通过。请对照同规格导出。</p>}
          <p>空数组要求零变化。时间单位为毫秒，画框坐标为万分比。含声音的成片需同时对照总混，才能用于联合质检。</p>
          <button disabled={!box || !v} onClick={() => {
            if (!box || !v) return;
            const range = [ms,Math.min(v.duration_ms, end ? +end : ms + Math.ceil(1000 / (v.fps || p.fps)))];
            setExpect(JSON.stringify({visual:[{before_range:range,after_range:range,rects:[box],must_change:true}],...(silent ? {} : {audio:[]})}));
          }}>用当前框和时间生成预期</button>
          {v && baseVersion && baseVersion.id !== v.id && !v.time_jumps?.length && !baseVersion.time_jumps?.length &&
            baseVersion.duration_ms === v.duration_ms && notes.map(n => {
              if (n.status !== "addressed" || n.region) return null;
              const parsed = parseExecutableReviewNote(n.comment, {startMs:n.start_ms,endMs:n.end_ms,durationMs:v.duration_ms});
              if (!parsed.ok || parsed.action.kind === "bgm_shift_ms") return null;
              const {startMs, endMs} = parsed.action;
              const range = [Math.max(0, startMs-REVIEW_RAMP_MS),Math.min(v.duration_ms,endMs+REVIEW_RAMP_MS)];
              return <button key={n.note_id} onClick={() => setExpect(JSON.stringify({visual:[],audio:[
                {before_range:range,after_range:range,must_change:true}
              ]}))}>采用配乐批注区间（含过渡）{range[0]}–{range[1]} ms</button>;
            })}
          <textarea value={expect ?? defaults} aria-label="预期变化范围" onChange={e => setExpect(e.target.value)} />
          <button disabled={!before || !v || before === version || incompatibleVersions(v,baseVersion)} onClick={() => {
            setComparison(undefined);
            setVerdict("");
            void run(() => workspaceAction(p,"qc.diff_regression",{before,after:version,expect:JSON.parse(expect ?? defaults)}),"",r => {
              const visualOnly = !silent && !Number(r.data.samples_compared);
              setVerdict(diffSummary(r.data) + (visualOnly && r.data.status === "passed" ? "。仅画面通过，尚未核对声音。" : ""));
              if (r.data.status === "passed" && !visualOnly && Number(r.data.frames_compared)>0 && r.data.comparison_id)
                setComparison({before,after:version,id:String(r.data.comparison_id)});
            });
          }}>对照封存版本</button>
          {priorComparison && !comparison && <button onClick={()=>{
            setComparison({before,after:version,id:priorComparison});
            setVerdict("已选择历史对照，复核时将重新验证。上方预期仅用于发起新对照。");
          }}>使用已通过的同版对照 · {priorComparison.slice(0,12)}</button>}
          {diffError && <p role="alert">{diffError}</p>}
          {verdict && <p role="status">{verdict}</p>}
        </details>
        <details><summary>按原片区间检查</summary>
          <select value={mediaId} onChange={e => setMediaId(e.target.value)} aria-label="素材">
            {p.source_media.map(m => <option key={m.media_id} value={m.media_id}>{m.path.split(/[/\\]/).pop()}</option>)}
          </select>
          <select aria-label="检查内容" value={capability} onChange={e => setCapability(e.target.value)}>
            <option value="picture">黑帧与静止画面</option><option value="audio">静音与电平</option><option value="text">人工文字记录</option>
          </select>
          <input type="number" min={0} aria-label="开始毫秒" value={startMs} onChange={e => setStart(+e.target.value)} />
          <input type="number" min={startMs+1} placeholder="结束毫秒，默认片尾" value={endMs} onChange={e => setStop(e.target.value)} />
          <button onClick={() => run(() => workspaceAction(p,"media.query",request))}>查看覆盖与缺口</button>
          <button disabled={capability === "text"} onClick={() => run(() => workspaceAction(p,"analysis.request",request))}>仅检查未覆盖区间</button>
        </details>
        <details><summary>素材、迁移和任务</summary>
          <input placeholder="素材目录或副本目标目录" value={path} onChange={e => setPath(e.target.value)} />
          <button onClick={() => run(() => workspaceAction(p,"media.inventory"))}>核查素材</button>
          <button disabled={!path} onClick={() => preview("media.relink",{directory:path})}>预览重连</button>
          <button disabled={!path} onClick={() => run(() => workspaceAction(p,"project.portable",{directory:path}), "", offerCopy)}>创建随片副本</button>
          <button onClick={() => run(() => workspaceAction(p,"trace.output",{at_ms:ms}))}>定位原片</button>
          <textarea placeholder="分集工程文件路径，每行一个，最多 80 集" value={paths} onChange={e => setPaths(e.target.value)} />
          <button disabled={!paths.trim()} onClick={() => run(() => workspaceAction(p,"queue.submit",{
            paths:paths.split(/\r?\n/).map(x => x.trim()).filter(Boolean),steps:["sources","analysis"]
          }), "", r => setQueue(String(r.data.id)))}>排队检查各集素材</button>
          <input placeholder="队列编号（空白列出队列）" value={queue} onChange={e => setQueue(e.target.value)} />
          <button onClick={() => run(() => workspaceAction(p,"queue.status",{id:queue || undefined}))}>查询</button>
          <button disabled={!queue} onClick={() => run(() => workspaceAction(p,"queue.resume",{id:queue}))}>继续</button>
          <button disabled={!queue} onClick={() => run(() => workspaceAction(p,"queue.cancel",{id:queue}))}>取消后续步骤</button>
        </details>
      </section>
      <section>
        {pending && <button onClick={() => run(pending.act, "已应用预览")}>{pending.label}</button>}
        {busy && <p role="status">正在核实工程与媒体…</p>}
        {result && (verdict ? <details><summary>查看本次结果明细</summary><pre>{result}</pre></details> : <pre aria-live="polite">{result}</pre>)}
        <h3>修改记录</h3>
        {p.workspace?.decisions.filter(d => !d.reverted).slice().reverse().map(d => <div key={d.draft_id}>
          r{d.revision} · {d.author} <button onClick={() => preview("history.revert",{id:d.draft_id})}>预览撤回这步</button>
          <button onClick={() => preview("history.revert",{id:d.turn})}>预览撤回整轮</button></div>)}
        <h3>画面批注与返修复核 · {notes.length}</h3>
        <input placeholder="接收方（仅一次，有效期 5 分钟）" value={recipient} onChange={e => setRecipient(e.target.value)} />
        {notes.map(n => {
          const move = ["overlay","region"].includes(n.target_type) && overlayMove(n.comment, n.target_id);
          const overlay = p.overlays.find(o => o.overlay_id === n.target_id);
          return <article key={n.note_id}>
            {n.region && <ReviewThumbnail project={p} note={n} onJump={() => jump(n)}
              onRetry={viewFailed && version===n.region.version_id ? retryView : undefined} />}
            <button onClick={() => jump(n)}>{noteTime(n)} ms · {n.status === "addressed" ? "已处理" : n.status === "open" ? "待处理" : "已忽略"}</button>
            {n.status==="addressed" && n.verification!==version+":passed" && latestArtifact && v?.parent && !comparison && <p>请先完成画面与声音对照，再复核本条意见。</p>}
            <p>{n.comment} · {n.verification === version + ":passed" ? "本版已记录复核通过，证据有效性以联合质检为准" : n.verification?.endsWith(":failed") ? "需返修" : "待复核"}</p>
            {n.region && recipient.trim() && ["grant","revoke","grant_status"].map(op => <button key={op} onClick={() => run(() => workspaceAction(p,"review."+op,{recipient,note_id:n.note_id}))}>
              {op === "grant" ? "授权读取本帧裁图" : op === "revoke" ? "撤销授权" : "查看领取状态"}</button>)}
            {n.status === "open" && move && overlay && n.created_revision === p.revision &&
              <button onClick={() => run(() => proposeFix(p,[move],[n],"框选返修"),"已生成待采纳草案", r =>
                confirm({label:"采纳包装移位",act:() => acceptFix(r)}))}>{overlay.text} · {overlay.anchor} → {move.anchor} · 预览</button>}
            {n.status === "addressed" && latestArtifact && v?.revision === p.revision && ["passed","failed","incomplete"].map((s,i) => <button key={s}
              title={s==="passed" && (n.region || v.parent) ? "请先完成指定封存版本的对照" : undefined}
              disabled={s==="passed" && !!(n.region || v.parent) && (!comparison || comparison.before!==(n.region?.version_id ?? v.parent) || comparison.after!==version)}
              onClick={() => run(() => workspaceAction(p,"review.verify",{
                note_id:n.note_id,expected_note_seq:n.update_seq,version_id:version,result:s,
                comparison_id:s==="passed" && (n.region || v.parent) ? comparison?.id : undefined,
              }),"已记录复核结果")}>
                {["复核通过","返修失败，重开","证据不足"][i]}</button>)}
          </article>;
        })}
      </section>
    </fieldset>
  </dialog>;
}
