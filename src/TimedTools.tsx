import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import type { EditorActionResult, ProjectFile } from "./LocalEditor";
import { workspaceAction } from "./ReviewWorkspace";
import "./TimedTools.css";

type Ref = { media_id: string; source_version: string; transcript_revision: string; word_id: string };
export type WordAnchor = { clip_instance_id: string; selection?: string; start_word: Ref; end_word?: Ref; offset_ms: number; end_offset_ms?: number };
export type Word = { source?: Ref; clip_instance_id: string; start_ms: number; end_ms: number; timing_source: string; trusted: boolean; text: string; confidence_bp?: number };
type Warning = {target_type: string; target_id: string; reason: string};
type Transcript = {revision: string; media_id: string; timing_source: string; confirmed: boolean; backend: string; words: Word[]; diagnostics?: {heard?: string; script?: string; differences?: {kind:string; heard?:string; script?:string}[]}};
export type Guidance = { parents?: Record<string,string>; warnings: Warning[]; layout_warnings: string[]; active: Record<string,string>; transcripts: Transcript[] };
type Progress = { id: string; status?: string; completed_bytes?: number; total_bytes?: number; message?: string };
type Entry = {
  reason?:string;
  id: string; display_name: string; group: string; supported: boolean; installed: boolean;
  downloaded: boolean; size_bytes: number; installed_bytes: number; min_ram_mb: number;
  source: string; directory: string; version: string; input: string; output: string;
  pending_removal: boolean; active?: Progress; partial_bytes: number; license: string;
};
type Params = Record<string, unknown>;
const groups = [["speech","语音"],["vision","画面"],["denoise","降噪"],["music","音乐"]];
const reasons: Record<string,string> = {
  stale_transcript:"转写版本已变化", missing_word:"原词或片段不存在", word_cut:"原词已被裁切",
  ambiguous_instance:"存在多个可能的片段", out_of_bounds:"超出可用时长", untrusted_timing:"时间尚未核实",
};
const mb = (v:number) => (v/1e6).toFixed(2) + " MB";
const label = (source:string) => ({ manual:"人工标注",estimated:"估算",model_native:"实听转写",forced_aligned:"指定文本对齐" }[source] || source);
const model = <T,>(method:string,params:Params={}) => invoke<T>("editor_model_action",{method:"model."+method,params});

export function ModelCenter() {
  const [items,setItems]=useState<Entry[]>([]);
  const [status,setStatus]=useState("");
  const [progress,setProgress]=useState<Progress>();
  const [working,setWorking]=useState("");
  const [group,setGroup]=useState("speech");
  const refresh=()=>model<{items:Entry[];pending?:Entry[]}>("list").then(r=>setItems([...r.items,...(r.pending??[])])).catch(e=>setStatus(String(e)));
  useEffect(()=>{
    void refresh();
    const stop=listen<Progress>("local-model-progress",({payload:v})=>{
      setProgress(v);
      if(v.status){setStatus(v.message || "状态已更新");void refresh();}
    });
    return ()=>{void stop.then(fn=>fn());};
  },[]);
  async function act(item:Entry,op:string) {
    if(op!=="cancel")setWorking(item.id);
    setStatus("等待桌面确认…");
    try {
      const result=await model<{status:string}>(op,{id:item.id});
      setStatus(({downloaded:"下载校验完成，请另行确认安装",installed:"已安装。未启用推理",removed:"已卸载",pending_removal:"使用结束后自动卸载",revoked:"已撤销后续操作"} as Record<string,string>)[result.status] || "操作已结束");
    }catch(e){setStatus(String(e));}
    finally{if(op!=="cancel")setWorking("");void refresh();}
  }
  return <div className="hm-tool-card hm-evidence">
    <div className="hm-evidence-head"><h3>本地模型中心</h3><button type="button" onClick={()=>void refresh()}>刷新</button></div>
    <p>每次下载、安装和前台分析分别确认。后台分析关闭，不会自动下载或启动模型。</p>
    <div className="hm-evidence-row">{groups.map(([id,name])=><button type="button" key={id} aria-pressed={group===id} onClick={()=>setGroup(id)}>{name}</button>)}</div>
    {items.filter(x=>x.group===group).map(x=>x.reason?<article key={x.id}><strong>{x.display_name}</strong><p>{x.reason}</p></article>:<article key={x.id}>
      <div className="hm-evidence-head">
        <strong>{x.display_name}</strong>
        <span className="hm-meta-chip">{x.pending_removal?"待卸载":x.installed?"已安装":x.downloaded?"已下载":x.partial_bytes?"部分下载":"未下载"}</span>
      </div>
      <p>{x.output}。运行时与精度待实测，结果仅供复核。</p>
      <p>下载 {mb(x.size_bytes)} · 安装 {mb(x.installed_bytes)} · 建议内存 {x.min_ram_mb} MB</p>
      <details><summary>来源、目录与许可</summary><p>{x.source}<br/>{x.version}<br/>{x.directory}<br/>{x.license}<br/>{x.input}</p></details>
      {progress?.id===x.id && progress.total_bytes && <progress value={progress.completed_bytes} max={progress.total_bytes}/>}
      <div className="hm-evidence-row">
        <button type="button" disabled={!x.supported || x.downloaded || !!working} onClick={()=>void act(x,"download")}>{x.partial_bytes?"继续下载":"下载"}</button>
        <button type="button" disabled={!x.downloaded || x.installed || !!working} onClick={()=>void act(x,"install")}>安装</button>
        <button type="button" disabled={!x.active && working!==x.id} onClick={()=>void act(x,"cancel")}>撤销授权</button>
        <button type="button" disabled={!x.installed&&!x.downloaded&&!x.partial_bytes} onClick={()=>void act(x,"remove")}>卸载</button>
      </div>
    </article>)}
    {!items.some(x=>x.group===group)&&<p>该组暂无可用资源。</p>}
    <output>{status}</output>
  </div>;
}

export default function TimedTools({p,apply,close,askVision,setAskVision}:{askVision:boolean;setAskVision:(v:boolean)=>void;p:ProjectFile;apply:(r:EditorActionResult,label:string)=>void;close:()=>void}) {
  const dialog=useRef<HTMLDialogElement>(null);
  const clips=p.tracks.find(t=>t.track_id==="v1"||t.kind==="video")?.clips||[];
  const sources=[...clips.map(c=>({id:c.clip_id,media:c.media_id,name:c.label,start:c.source_in_ms,
    end:c.source_in_ms+Math.round(c.duration_ms*c.speed),audio:false})),
    ...(p.audio_clips||[]).filter(c=>c.track_id==="a2").map(c=>({id:c.clip_id,media:"a2_"+(p.workspace?.guidance?.parents?.[c.clip_id] || c.clip_id),name:c.label,start:c.source_in_ms,
      end:c.source_in_ms+Math.round(c.duration_ms*c.speed),audio:true}))];
  const targets=[...p.overlays.map(o=>({kind:"overlay",id:o.overlay_id,name:o.text,anchor:o.word_anchor})),
    ...(p.audio_clips||[]).filter(c=>["a5","a6"].includes(c.track_id)&&c.duration_ms<=10000&&c.stem_origin!=="separated")
      .map(c=>({kind:"audio",id:c.clip_id,name:c.label,anchor:c.word_anchor}))];
  const [clipId,setClip]=useState(sources[0]?.id||"");
  const clip=sources.find(c=>c.id===clipId);
  const [start,setStart]=useState(clip?.start||0);
  const [end,setEnd]=useState(Math.min(clip?.end||0,start+30000));
  const [words,setWords]=useState<Word[]>([]);
  const [first,setFirst]=useState("");
  const [last,setLast]=useState("");
  const [offset,setOffset]=useState(-120);
  const [endOffset,setEndOffset]=useState(0);
  const [targetKey,setTargetKey]=useState("");
  const [freshWarnings,setFreshWarnings]=useState<Warning[]>();
  const targetId=(t:typeof targets[number])=>JSON.stringify([t.kind,t.id]);
  const wordId=(w:Word)=>JSON.stringify([w.source?.media_id,w.source?.transcript_revision,w.source?.word_id]);
  const [text,setText]=useState("");
  const [lines,setLines]=useState("");
  const [boxes,setBoxes]=useState("");
  const [layout,setLayout]=useState<{plan:string;warnings:string[];margins_bp:(number|null)[]}>();
  const [busy,setBusy]=useState(false);
  const [status,show]=useState("");
  const [remove,setRemove]=useState(false);
  const [enabled,setEnabled]=useState("");
  const guidance=p.workspace?.guidance;
  const target=targets.find(t=>targetId(t)===targetKey) || targets[0];
  useEffect(()=>{dialog.current?.showModal();},[]);
  useEffect(()=>{
    let current=true;
    setFirst("");setLast("");setLayout(undefined);setRemove(false);setWords([]);setFreshWarnings(undefined);
    workspaceAction(p,"words.list").then(r=>{if(current){setWords(r.data.projected as Word[]);setFreshWarnings(r.data.warnings as Warning[]);}}).catch(e=>{if(current)show(String(e));});
    return ()=>{current=false;};
  },[p.project_id,p.write_seq]);
  async function run(task:()=>Promise<unknown>){
    setBusy(true);show("");
    try{await task();}catch(e){show(String(e));}finally{setBusy(false);}
  }
  async function edit(method:string,params:Params){
    const r=await workspaceAction(p,method,params);
    apply(r,"已更新词时间与避让设置");show("已保存，可撤销。");
  }
  async function source(){
    if(!clip)throw new Error("请重新选择来源片段");
    if(!Number.isSafeInteger(start)||!Number.isSafeInteger(end)||start<clip.start||end>clip.end||end<=start)
      throw new Error("请输入所选片段内的有效源起止时间");
    const r=await workspaceAction(p,"words.source",{media_id:clip.media});
    return {clip_id:clip.id,media_id:clip.media,source_version:r.data.source_version,start_ms:start,end_ms:end};
  }
  async function infer(operation:string){
    const id=operation==="layout.detect"?"ppocr-v4-det":"sensevoice-small-int8";
    const input=await source();
    setEnabled(id);
    try {
      await model("enable",{id,...input,operation,text:operation==="speech.align"?text:undefined,expected_project_id:p.project_id,
        expected_revision:p.revision,expected_write_seq:p.write_seq});
      show("本次前台任务已结束，结果待复核。");
    }finally{setEnabled("");}
  }
  const visible=words.filter(w=>w.clip_instance_id===clipId);
  const chosen=(id:string)=>visible.find(w=>wordId(w)===id && w.trusted)?.source;
  const targetArgs={target_id:target?.id,target_type:target?.kind};
  const localOptions=visible.map(w=><option disabled={!w.trusted||!w.source} value={wordId(w)} key={wordId(w)}>
    {w.text} · {w.start_ms}–{w.end_ms} ms{w.trusted?"":" · 待确认"}</option>);
  return <dialog ref={dialog} className="hm-review hm-evidence" onCancel={close} onKeyDown={e=>e.stopPropagation()} aria-label="词时间与画面避让">
    <header><strong>词时间与画面避让</strong><span>{p.name} · r{p.revision}</span><button disabled={busy} onClick={close}>关闭</button></header>
    {enabled&&<button onClick={()=>model("cancel",{id:enabled}).catch(e=>show(String(e)))}>撤销本次分析</button>}
    <output role="status">{busy?"正在核对来源或等待确认…":status}</output>
    <fieldset disabled={busy}>
      <section>
        <h3>来源片段</h3>
        <select aria-label="来源实例" value={clipId} onChange={e=>{
          const c=sources.find(v=>v.id===e.target.value);if(!c)return;
          setClip(c.id);setStart(c.start);setEnd(Math.min(c.end,c.start+30000));
          setLines("");setBoxes("");setText("");setFirst("");setLast("");setLayout(undefined);
        }}>
          {sources.map(c=><option key={c.id} value={c.id}>{c.audio?"A2":"A1"} · {c.name} · {c.id.slice(0,12)}</option>)}
        </select>
        <div className="hm-evidence-row">
          <label>源起点 ms<input type="number" min={0} value={start} onChange={e=>setStart(+e.target.value)}/></label>
          <label>源终点 ms<input type="number" min={start+1} value={end} onChange={e=>setEnd(+e.target.value)}/></label>
        </div>
        <h3>词时间</h3>
        <p>手工填写已核实的原片时间，每行用空格分隔起点毫秒、终点毫秒和词。可重复同一个词。</p>
        <textarea aria-label="已核实的原词" value={lines} onChange={e=>setLines(e.target.value)} placeholder={"800 1100 小明\n2000 2300 小明"}/>
        <button disabled={!lines.trim()} onClick={()=>run(async()=>{
          const rows=lines.trim().split(/\r?\n/).map((line,i)=>{
            const m=/^(\d+)\s+(\d+)\s+(.+)$/.exec(line.trim());
            if(!m)throw new Error("第 "+(i+1)+" 行格式错误");
            return {start_ms:+m[1],end_ms:+m[2],text:m[3],word_id:"manual_"+i};
          });
          await edit("transcript.record",{...await source(),timing_source:"manual",confirm:true,words:rows});
        })}>确认人工边界并启用新版本</button>
        <details><summary>可选离线分析 · 单次确认</summary>
          <p>单次最多 30 秒。未经精度校准的结果只供查看，不能驱动剪点。</p>
          <button onClick={()=>run(()=>infer("speech.transcribe"))}>实听转写</button>
          <textarea value={text} placeholder="指定剧本文本，仅用于强制对齐" onChange={e=>setText(e.target.value)}/>
          <button disabled={!text.trim()} onClick={()=>run(()=>infer("speech.align"))}>对齐指定文本</button>
          <button disabled={!clip||clip.audio} onClick={()=>run(()=>infer("layout.detect"))}>检测文字框</button>
        </details>
        {guidance?.transcripts.filter(t=>t.media_id===clip?.media).map(t=><details key={t.revision}>
          <summary>{label(t.timing_source)} · {t.revision.slice(0,8)} {guidance.active[t.media_id]===t.revision?"使用中":""}</summary>
          <p>{t.backend} · {t.confirmed?"人工已确认":"仅供复核"}</p>
          {t.diagnostics?.heard && <p>实听文本　{t.diagnostics.heard}</p>}
          {t.diagnostics?.script && <p>指定文本　{t.diagnostics.script}</p>}
          {t.diagnostics?.differences?.map((diff,i)=><p key={i} className="hm-evidence-warn">
            {({missing:"疑似漏词",extra:"疑似多词",normalized:"数字或格式差异",substitution_review:"替换待核对"} as Record<string,string>)[diff.kind]}
           　{diff.heard || "—"} → {diff.script || "—"}
          </p>)}
          {t.words.map((w,i)=><div key={i}>{w.start_ms}–{w.end_ms} ms · {w.text}{typeof w.confidence_bp==="number"?" · "+(w.confidence_bp/100).toFixed(1)+"%":""}</div>)}
          <button disabled={guidance.active[t.media_id]===t.revision} onClick={()=>run(()=>edit("transcript.activate",{transcript_revision:t.revision}))}>切换至此转写</button>
        </details>)}
      </section>
      <section>
        <h3>绑定花字或独立音效</h3>
        {(freshWarnings??guidance?.warnings??[]).map(w=><p className="hm-evidence-warn" key={w.target_id}>{w.target_id} · {reasons[w.reason]||w.reason}</p>)}
        {target?<><select aria-label="绑定目标" value={targetId(target)} onChange={e=>{setTargetKey(e.target.value);setRemove(false);}}>
          {targets.map(t=><option key={targetId(t)} value={targetId(t)}>{t.name} · {t.kind==="audio"?"音效":"包装"}{t.anchor?" · 已绑定":""}</option>)}
        </select>
        <label>首词<select value={first} onChange={e=>setFirst(e.target.value)}><option value="">选择可信词</option>{localOptions}</select></label>
        <label>尾词<select value={last} onChange={e=>setLast(e.target.value)}><option value="">保留当前时长</option>{localOptions}</select></label>
        <div className="hm-evidence-row"><label>首偏移 ms<input type="number" value={offset} onChange={e=>setOffset(+e.target.value)}/></label>
        <label>尾偏移 ms<input type="number" value={endOffset} disabled={!last} onChange={e=>setEndOffset(+e.target.value)}/></label></div>
        <button disabled={!chosen(first)||!!last&&!chosen(last)} onClick={()=>run(()=>edit("anchor.set",{...targetArgs,anchor:{clip_instance_id:clipId,start_word:chosen(first),end_word:chosen(last),offset_ms:offset,end_offset_ms:endOffset}}))}>{target.anchor?"重新绑定":"绑定"}</button>
        {target.anchor&&<>
          <button onClick={()=>run(()=>edit("anchor.detach",targetArgs))}>解除绑定并保留原位</button>
          <button onClick={()=>remove?run(()=>edit("anchor.remove",{...targetArgs,confirm:true})):setRemove(true)}>{remove?"确认移除此物件":"移除物件"}</button>
        </>}</>:<p>请先在时间线上添加包装或独立短音效。</p>}
        <h3>字幕避让</h3>
        {/Mac/.test(navigator.platform) && <label><input type="checkbox" style={{width:"auto"}} checked={askVision} onChange={e=>setAskVision(e.target.checked)}/>下一次精剪前询问系统视觉授权</label>}
        <p>人工标注按成片有效画布万分比填写，每行依次为源毫秒、左、上、宽、高。人脸可在末尾加“人脸”。</p>
        <textarea aria-label="人工遮挡框" value={boxes} onChange={e=>setBoxes(e.target.value)} placeholder="800 1500 7500 7000 1500"/>
        <button disabled={!clip||clip.audio||!boxes.trim()} onClick={()=>run(async()=>{
          const samples=boxes.trim().split(/\r?\n/).map(line=>{
            if(!/^\d+(?:\s+\d+){4}(?:\s+人脸)?$/.test(line.trim()))throw new Error("标注框须为五个非负整数，末尾可加人脸");
            const [ms,x,y,w,h,type]=line.trim().split(/\s+/);
            return {at_ms:+ms,rect:{x:+x,y:+y,w:+w,h:+h},face:type==="人脸"};
          });
          await edit("layout.record",{...await source(),samples,confirm:true});
        })}>替换所选区间的人工框</button>
        <button onClick={()=>run(async()=>{
          const r=await workspaceAction(p,"layout.preview");setLayout(r.data as typeof layout);show("仅预览，尚未改变位置。");
        })}>预览字幕位置</button>
        {layout&&<>
          <p>共 {layout.margins_bp.filter(x=>x!==null).length} 条字幕使用额外底边距</p>
          {layout.warnings.map(w=><p className="hm-evidence-warn" key={w}>{w}</p>)}
          <button onClick={()=>run(()=>edit("layout.apply",{plan:layout.plan,confirm:true}))}>采纳安全位置</button>
        </>}
        {guidance?.layout_warnings.map(w=><p key={w}>{w}</p>)}
      </section>
    </fieldset>
  </dialog>;
}
