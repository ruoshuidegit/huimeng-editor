import { invoke } from "@tauri-apps/api/core";
import { useEffect, useState } from "react";
import type { EditorActionResult, ProjectFile } from "./LocalEditor";
import { targets as interchangeTargets } from "./Interchange";
import { findingDetail, incompatibleVersions } from "./projectUpdates";
import { workspaceAction } from "./ReviewWorkspace";
import { smartPlan } from "./SmartPolish";
import "./TimedTools.css";

type Data = Record<string,unknown>;
type Props = {p:ProjectFile; at:number; close:()=>void; url:(path:string)=>string; apply:(result:EditorActionResult,message:string)=>void};
const labels = { technical:"技术与音画", edit:"剪点、呼吸与转场", dialogue:"原词与对白", story:"必保事件与顺序",
  continuity:"动作与连续性", packaging:"包装、遮挡与可读性", music:"配乐与实际听感", cross_episode:"跨集衔接" };
const toggle=(ids:string[],id:string)=>ids.includes(id)?ids.filter(i=>i!==id):[...ids,id];
type Take = { take:string;media_id?:string;reasons:string[];selected:boolean;current:boolean;score:number;status:string };
type Change={id:string;status:string;before?:number;after?:number};
type Finding={layer:string;code:string;range:number[];evidence:unknown};
const states:Record<string,string>={passed:"通过",failed:"未通过",warning:"请人工确认",insufficient:"覆盖不足",not_applicable:"不适用",pending:"待确认",kept:"保留",changed:"调整",added:"新增",removed:"移除"};
const risks:Record<string,string>={
  missing_av_report:"逐镜明细缺失、损坏或与成片不符，请重新检测", missing_loudness:"缺少精修成片响度实测，请重新精修",
  quiet_hf_hiss:"安静段高频底噪偏高，请复听", mono_phase_cancellation:"存在单声道相消风险，请复听",
  score_source_changed:"画面或规则变化后配乐决定需复核",series_stale:"整剧镜头状态已变化",series_music_stale:"配乐已变化，需重核跨集冷却",denoise_source:"对白源已变化",template_missing:"模板布局未核实",template_layout:"模板越界或遮挡",repeat_intro:"人物重复介绍",repeat_location:"地点卡间隔过短",music_cooldown:"跨集曲目重复",required_event_order:"必保剧情顺序发生变化",missing_finish_report:"精修报告缺失",finish_mismatch:"精修参数与成片不符",finish_degraded:"补帧发生降级",missing_adjacent:"缺相邻封存版",missing_regression:"缺通过的返修对照",human_coverage:"未完成全段人工核验",
  word_boundary_cut:"实际对白截断",word_boundary_unknown:"词边界不明",word_boundary_tight:"词边界余量不足",picture_review:"画面决定待复查",issue_not_verified:"原问题待复查",
  audition_receipt:"当前导出缺少配乐试听凭据",technical_passed:"技术核验",av_passed:"音画核验",music_passed:"配乐核验",
  required_event_missing:"必保事件缺失",unverified_selection:"云端选片待核",human_defect:"人工标记缺陷",shot_order:"剧情顺序待核",shot_missing:"缺镜",subtitle_range:"字幕范围异常",
  script_mismatch:"实听与剧本不同",changed_neighbor:"换片后需核对邻接镜头",layout:"包装遮挡",anchor:"锚点失效",intro:"介绍卡待审",source_finding:"原片疑点",reading_speed:"字幕阅读时间过短",heard_text:"原词与字幕不同"};
function ReviewResult({data}:{data:Data}){
  const layers=data.layers as Record<string,{status:string}>|undefined;
  const changes=data.changes as Record<string,Change[]>|undefined;
  const preview=data.preview as {decisions:{reason:string;start_ms:number;end_ms:number;duration_ms:number}[]}|undefined;
  const title=(layer:string)=>labels[layer as keyof typeof labels]??layer;
  return <>
    {typeof data.提示==="string"&&<p role="alert" className="hm-evidence-warn">{data.提示}</p>}
    {typeof data.reshoot==="string"&&<p>{data.reshoot}</p>}
    {typeof data.recommended==="string"&&<p>建议保留或选择 · {data.recommended}</p>}
    {typeof data.planned_duration_ms==="number"&&<p>预计主轨时长 {data.planned_duration_ms} ms</p>}
    {Array.isArray(data.warnings)&&data.warnings.map((w,i)=><p key={i} className="hm-evidence-warn">{String(w)}</p>)}
    {changes&&Object.entries({video:"主轨",audio:"音频",subtitles:"字幕",overlays:"包装"}).map(([key,name])=>
      changes[key]?.length?<details open={changes[key].some(v=>v.status!=="kept")} key={key}>
        <summary>{name} · {changes[key].length} 项</summary>
        {changes[key].map(row=><p key={row.id}>{states[row.status]} · {row.id}　{row.before??"—"} → {row.after??"—"} ms</p>)}</details>:null)}
    {preview?.decisions.map((d,i)=><p key={i}>{d.start_ms}–{d.end_ms} ms → {d.duration_ms} ms · {d.reason}</p>)}
    {layers&&Object.entries(layers).map(([layer,r])=><p key={layer}>{title(layer)}　{states[r.status]}</p>)}
    {Object.entries({defects:"确定性缺陷",suspicions:data.status==="passed"?"已复核疑点":"待判断疑点",gaps:"未覆盖"}).map(([key,name])=>{
      const rows=data[key] as Finding[]|undefined;
      return rows?.length?<details key={key} open><summary>{name} · {rows.length}</summary>
        {rows.map((r,i)=><p key={i}>{title(r.layer)} · {r.code==="picture_review" && layers?.edit?.status==="passed" ? "画面决定已复核" : risks[r.code]??r.code}　{r.range.join("–")} ms
          {findingDetail(r.code,r.evidence) && <small> · {findingDetail(r.code,r.evidence)}</small>}</p>)}</details>:null;
    })}
    <details open={!changes&&!layers&&!preview&&!data.提示}><summary>核对原始证据</summary>
      <pre style={{whiteSpace:"pre-wrap"}}>{JSON.stringify(data,null,2)}</pre></details>
  </>;
}
const tabs=["主轨联动","按镜采纳","候选对照","联合质检"];
export default function EditorialTools({p,at,close,apply,url}:Props) {
  const clips=p.tracks.find(t=>t.kind==="video")?.clips??[];
  const [tab,choose]=useState(0);
  const [ids,select]=useState<string[]>([]);
  const [chosen,setChosen]=useState<string[]>([]);
  const [target,setTarget]=useState(Math.round(at));
  const [length,setLength]=useState(1000);
  const [audio,setAudio]=useState("");
  const [media,setMedia]=useState("");
  const [busy,setBusy]=useState(false);
  const [result,show]=useState<Data>();
  const [commit,setCommit]=useState<{method:string;args:Data}>();
  const [evidence,score]=useState<Record<string,Data>>({});
  const [takeRows,rank]=useState<Take[]>([]);
  const [fingerprint,setProof]=useState("");
  const [reason,setReason]=useState("");
  const [reviewer,setReviewer]=useState("");
  const [verified,check]=useState<string[]>([]);
  const [standalone,setSingle]=useState(false);
  const versions=p.workspace?.versions??[];
  const [version,setVersion]=useState(versions[versions.length-1]?.id??"");
  const [comparison,setComparison]=useState("");
  const [available,setAvailable]=useState<string[]>([]);
  const [saved,setSaved]=useState<string>("");
  const [statusCheck,refreshStatus]=useState(0);
  useEffect(()=>{
    let active=true;
    setSaved("");
    if(tab!==3 || !version || !p.last_delivery) return;
    const latest=p.last_delivery;
    if(!versions.some(v=>v.id===version && v.artifact_id===latest.artifact_id && v.revision===p.revision)) return;
    const stored=p.workspace?.acceptance?.[latest.artifact_id];
    void workspaceAction(p,"qc.status").then(({data})=>{
      if(!active) return;
      setSaved(data.status==="stale" || data.joint_status==="stale" ? "上次记录已失效，请以本次核对结果为准" :
        data.status==="passed" && data.joint_status==="passed" ? "当前成片已签收" :
        stored ? "已保存本版质检记录 · "+(states[String(data.joint_status)]??"待核对") : "当前成片尚未签收");
    }).catch(()=>{if(active)setSaved("无法核实签收记录，请重新打开工程。")});
    return ()=>{active=false};
  },[tab,version,p.write_seq,p.project_id,p.last_delivery?.artifact_id,statusCheck]);
  const [loading,setLoading]=useState(false);
  const [lookupError,setLookupError]=useState(false);
  const selectedVersion=versions.find(v=>v.id===version);
  const parentIndex=versions.findIndex(v=>v.id===selectedVersion?.parent);
  const incompatible = incompatibleVersions(versions[parentIndex],selectedVersion);
  const currentVersion=!!selectedVersion && selectedVersion.artifact_id===p.last_delivery?.artifact_id &&
    selectedVersion.revision===p.revision;
  useEffect(()=>{
    setAvailable([]);setComparison("");setLookupError(false);setLoading(false);
    setCommit(undefined);show(undefined);
    if(tab!==3 || !version || !currentVersion || parentIndex<0 || incompatible) return;
    let active=true;
    setLoading(true);
    void workspaceAction(p,"qc.comparisons",{version_id:version}).then(res=>{
      if(!active) return;
      const ids=res.data.ids as string[];
      setAvailable(ids);
      if(ids.length===1) {check([]);setComparison(ids[0]);}
    }).catch(()=>{if(active) setLookupError(true)}).finally(()=>{if(active) setLoading(false)});
    return ()=>{active=false};
  },[tab,version,currentVersion,parentIndex,p.project_id,p.write_seq,incompatible]);
  useEffect(() => {
    check([]);
    setIntent("");
  }, [p.project_id,p.revision,p.write_seq,p.last_delivery?.artifact_id,version]);
  const [adjacent,setAdjacent]=useState("");
  const [other,setOther]=useState("");
  const [following,setFollowing]=useState("");
  const [followingVersion,setFollowingVersion]=useState("");
  useEffect(()=>{check([])},[adjacent,other,following,followingVersion]);
  const [line,setLine]=useState("");
  const [handoff,setHandoff]=useState("clips_zip");
  const [intent,setIntent]=useState("");
  const draft=[...p.pending_drafts].reverse().find(d=>d.status==="pending"&&d.source==="smart_polish"&&d.base_revision===p.revision);
  const plan=smartPlan(draft);
  const rows=plan?.evidence??[];
  const reset=()=>{setCommit(undefined);show(undefined)};
  const changeComparison=(id:string)=>{reset();check([]);setComparison(id)};
  const run=async(method:string,args:Data,save=false)=>{
    setBusy(true);reset();
    if(method==="qc.joint" || method==="qc.accept" || method==="qc.record") setSaved("");
    try {
      const res=await workspaceAction(p,method,args);
      show(res.data);
      if(save){ apply(res,"已保存本次审查");select([]);setChosen([]);rank([]);check([]);return }
      if(method==="candidate.rank"){
        rank(res.data.candidates as Take[]);setProof(String(res.data.fingerprint??""));
      }
      if(res.data.plan){
        const submit=method==="qc.joint"?(res.data.status==="passed"?"qc.accept":"qc.record"):method;
        setCommit({method:submit,args:{...args,plan:res.data.plan,confirm:true}});
      }
    }catch(e){
      if(method==="qc.accept" || method==="qc.record") check([]);
      show({提示:String(e)});
    }finally{
      setBusy(false);
      if(method==="qc.joint" || method==="qc.accept" || method==="qc.record") refreshStatus(n=>n+1);
    }
  };
  const timeline=(action:string,extra:Data={})=>run("timeline.plan",{action,clip_ids:ids,clip_id:ids[0],at_ms:target,...extra});
  const player=(id?:string,span?:number[])=>{
    const item=p.source_media.find(m=>m.media_id===id);
    if(!item)return null;
    const src=url(item.path);
    return src?<video controls preload="metadata" style={{width:"100%",maxHeight:170}} src={src+(span?"#t="+span.map(v=>v/1000).join(","):"")} />:null;
  };
  function audit(){
    const v=versions.find(v=>v.id===version);
    const checks=Object.fromEntries(verified.map(id=>[id,{reviewer,reason:intent,coverage:"full",range:[0,v?.duration_ms],result:"passed",reviewed_suspicions:true}]));
    void run("qc.joint",{checks,standalone,version_id:version,comparison_id:comparison,adjacent:[...(other?[{project_path:adjacent,version_id:other}]:[]),...(followingVersion?[{project_path:following,version_id:followingVersion}]:[])]});
  }
  return <dialog className="hm-review hm-evidence" aria-label="剪辑与质检" ref={el=>{if(el&&!el.open)el.showModal()}} onCancel={close}>
    <header><strong>剪辑与质检 · r{p.revision}</strong><button onClick={close}>关闭</button></header>
    <nav>{tabs.map((label,i)=><button disabled={busy||i===tab} key={label} onClick={()=>{choose(i);reset()}}>{label}</button>)}</nav>
    <fieldset disabled={busy}><section onChange={reset}>
    {(tab===0||tab===2)&&<>
      <p>选择镜头。多选按主轨原顺序移动。</p>
      {clips.map((c,i)=><button key={c.clip_id} aria-pressed={ids.includes(c.clip_id)} onClick={()=>{
        reset();rank([]);score({});select(tab===2?[c.clip_id]:toggle(ids,c.clip_id));
      }}>{ids.includes(c.clip_id)?"✓ ":""}{i+1} · {c.label||c.clip_id} · {c.start_ms} ms</button>)}
    </>}
    {tab===0&&<>
      <h3>主轨磁吸{p.main_track_magnet==null?"未设置":p.main_track_magnet?"已开启":"已关闭"}</h3>
      <button onClick={()=>timeline("magnet",{enabled:!p.main_track_magnet})}>预览{p.main_track_magnet?"关闭磁吸":"开启并合拢空隙"}</button>
      <div className="hm-evidence-row"><label>目标时刻（毫秒）<input type="number" min={0} value={target} onChange={e=>setTarget(e.target.valueAsNumber)}/></label>
        <label>时长（毫秒）<input type="number" min={100} value={length} onChange={e=>setLength(e.target.valueAsNumber)}/></label></div>
      <label>目标区间的剧本原句<input value={line} onChange={e=>setLine(e.target.value)} /></label>
      <button disabled={!line.trim()} onClick={()=>run("dialogue.compare",{lines:[{id:"line",text:line,start_ms:target,end_ms:target+length}]})}>对照实听原词</button>
      {!!ids.length&&<>
        <button onClick={()=>timeline("move")}>移动到目标时刻</button><button onClick={()=>timeline("paste")}>复制到目标时刻</button>
        <button onClick={()=>timeline("remove")}>移除所选</button>
      </>}
      {ids.length===1&&<>
        <button onClick={()=>timeline("split")}>分割</button>
        <button onClick={()=>timeline("trim",{duration_ms:length,independent:true})}>独立修右边</button>
        <label>必保事件与理由<input value={reason} onChange={e=>setReason(e.target.value)} /></label>
        <button disabled={!reason.trim()} onClick={()=>timeline("protect",{event:{clip_id:ids[0],id:crypto.randomUUID(),kind:"story",start_ms:target,end_ms:target+length,reason}})}>保护目标区间</button>
        <h3>声音配对与反应画面</h3>
        <select value={audio} onChange={e=>setAudio(e.target.value)}><option value="">选择声音</option>
          {p.audio_clips?.map(c=><option key={c.clip_id} value={c.clip_id}>{c.track_id} · {c.label} · {c.start_ms} ms</option>)}</select>
        <button disabled={!audio} onClick={()=>timeline("pair",{target_type:"audio",target_id:audio})}>跟随此镜</button>
        <button disabled={!audio} onClick={()=>timeline("pair",{target_type:"audio",target_id:audio,clip_id:"independent"})}>独立声音</button>
        <select value={media} onChange={e=>setMedia(e.target.value)}><option value="">选择反应画面</option>
          {p.source_media.map(m=><option key={m.media_id} value={m.media_id}>{m.path.split(/[\\/]/).pop()}</option>)}</select>
        {!p.cloud_binding&&<button disabled={!media} onClick={()=>timeline("insert",{media_id:media,duration_ms:length})}>插入该画面</button>}
        <button disabled={!audio||!media} onClick={()=>run("dialogue.reaction",{clip_id:ids[0],audio_id:audio,media_id:media,at_ms:target})}>保留 A2，切入反应画面</button>
      </>}
    </>}
    {tab===1&&<>
      <p>未勾选的镜头保持原片。确认后生成独立剪辑操作，整片包装与字幕另行预览。</p>
      {plan?.gaps?.length?<p className="hm-evidence-warn">有 {plan.gaps.length} 项证据待核</p>:null}
      {!rows.length&&<p>没有带逐镜证据的待审草案。</p>}
      {rows.map(r=><details key={r.instance_id}><summary>{r.range.join(" – ")} ms · {r.purpose||"未核"} · {r.reason}</summary>
        <p>{r.confidence??0}% · {r.alternative||"保留原片"}</p>
        {plan?.decisions.filter(d=>d.clip_id===r.clip_id&&d.start_ms<r.range[1]&&r.range[0]<d.end_ms).map(d=>{
          const c=clips.find(v=>v.clip_id===d.clip_id);
          const span=c?[d.start_ms,d.end_ms].map(t=>c.source_in_ms+Math.round((t-c.start_ms)*c.speed)):undefined;
          return <div key={d.start_ms}><p>建议保留 {d.start_ms}–{d.end_ms} ms · {d.reason}</p>{player(c?.media_id,span)}</div>;
        })}
        <p>原片</p>
        {player(clips.find(c=>c.clip_id===r.clip_id)?.media_id,r.source_range)}
        <button disabled={!r.verified} onClick={()=>{reset();setChosen(toggle(chosen,r.instance_id))}}>{chosen.includes(r.instance_id)?"✓ 已选择，点击保留原片":"选择此镜"}</button>
      </details>)}
      <button disabled={!chosen.length} onClick={()=>run("polish.select",{draft_id:draft?.draft_id,ids:chosen})}>预览所选 {chosen.length} 镜</button>
    </>}
    {tab===2&&<>
      <p>只核对本地已有候选。按实际证据填写 0–100，留空代表未知。修改后重新比较。</p>
      <button disabled={ids.length!==1} onClick={()=>run("candidate.rank",{clip_id:ids[0],evidence})}>比较候选</button>
      <label>替换理由<input value={reason} onChange={e=>setReason(e.target.value)} /></label>
      <div style={{display:"grid",gridTemplateColumns:"1fr 1fr",gap:12}}>{takeRows.map(c=><div key={c.take}>
        <b>{c.current?"当前 · ":""}{c.selected?"已选 · ":""}{c.take} · {c.score}/400</b>
        {c.status==="offline"&&<button onClick={async()=>{
          try{
            const path=await invoke<string|null>("editor_pick_file",{kind:"video"});
            if(path)await run("candidate.attach",{clip_id:ids[0],fingerprint,take:c.take,path});
          }catch(e){show({提示:String(e)})}
        }}>核对本地候选文件</button>}
        {c.status!=="out_of_scope"&&player(c.media_id)}
        <p>{({missing_proof:"缺少来源证明",offline:"文件未关联",eligible:"可选",incomplete:"待核证据",out_of_scope:"范围外",excluded:"不满足镜头要求"} as Record<string,string>)[c.status]} · {c.reasons.join("，")}</p>
        {Object.entries({story:"剧情",picture:"画面",speech:"声音",continuity:"衔接"}).map(([key,name])=><label key={key}>{name}<input type="number" min={0} max={100}
          value={String(evidence[c.take]?.[key]??"")} onChange={e=>score({...evidence,[c.take]:{...evidence[c.take],[key]:e.target.value===""?undefined:e.target.valueAsNumber}})}/></label>)}
        <button onClick={()=>{reset();score({...evidence,[c.take]:{...evidence[c.take],required_event_missing:evidence[c.take]?.required_event_missing===false?undefined:false}})}}>
          {evidence[c.take]?.required_event_missing===false?"✓ 已核关键事件":"确认关键事件完整"}</button>
        <button disabled={c.current||!reason.trim()||c.status!=="eligible"} onClick={()=>run("candidate.replace",{clip_id:ids[0],take:c.take,fingerprint,reason,evidence})}>预览本地替换</button>
      </div>)}</div>
    </>}
    {tab===3&&<>
      {saved && <p role="status">已存状态 · {saved}</p>}
      <p>先封存当前成片，在「封存审片」播放并登记试听。逐项勾选代表已审完整范围、已核实列出的疑点并确认通过。返修还需对照原版、逐条复核原问题。</p>
      <select value={version} onChange={e=>{setVersion(e.target.value);check([])}}><option value="">选择封存版</option>
        {versions.map(v=><option key={v.id} value={v.id}>r{v.revision} · {v.id} · {v.duration_ms} ms</option>)}</select>
      {version && !currentVersion && <p>该封存与当前成片不一致，请先封存最新导出。</p>}
      {parentIndex>=0 && currentVersion && <>
        <p>{incompatible ? "与上一封存版的帧率或画布不同，须对照同规格成片。逐镜质检不能替代返修对照。" :
            loading?"正在查找已通过的对照…":lookupError?"读取对照记录失败，请检查工程目录。":available.length
            ? "基准为封存 "+(parentIndex+1)+"，联合质检将重新核实所选记录。"
            : "缺少与封存 "+(parentIndex+1)+" 的完整通过记录，请在「封存审片」中对照画面及存在的声音。"}</p>
        {available.length>0 && <label>已通过的返修对照<select value={available.includes(comparison)?comparison:""}
          onChange={e=>changeComparison(e.target.value)}><option value="">选择对照记录</option>
          {available.map(id=><option key={id} value={id}>{id.slice(0,12)}</option>)}</select></label>}
        <label>返修对照编号<input disabled={loading || incompatible} value={comparison} onChange={e=>changeComparison(e.target.value)}/></label>
      </>}
      {!p.cloud_binding&&!p.workspace?.sound_style?.series?<button onClick={()=>{reset();setSingle(!standalone);check([])}}>{standalone?"✓ ":""}独立单集，无相邻集</button>:<>
        <label>相邻工程路径<input value={adjacent} onChange={e=>setAdjacent(e.target.value)}/></label>
        <label>相邻封存版本<input value={other} onChange={e=>setOther(e.target.value)}/></label>
        <label>另一相邻工程（如有）<input value={following} onChange={e=>setFollowing(e.target.value)}/></label>
        <label>另一封存版本<input value={followingVersion} onChange={e=>setFollowingVersion(e.target.value)}/></label></>}
      <label>审片人<input value={reviewer} onChange={e=>{check([]);setReviewer(e.target.value)}} /></label>
      <label>确认依据与创作意图<textarea value={intent} onChange={e=>{check([]);setIntent(e.target.value)}} /></label>
      {Object.entries(labels).map(([key,name])=><button key={key} aria-pressed={verified.includes(key)} disabled={loading || !currentVersion || key==="cross_episode" && standalone} onClick={()=>{reset();check(toggle(verified,key))}}>{verified.includes(key)?"✓ ":""}{name}</button>)}
      <button disabled={!currentVersion || loading} onClick={audit}>核对联合质检</button>
      <h3>独立交接</h3><select value={handoff} onChange={e=>setHandoff(e.target.value)}>
        <option value="clips_zip">分镜 ZIP</option><option value="stems">分轨 ZIP</option><option value="jianying">剪映工程</option>
        {Object.entries(interchangeTargets).map(([kind,name])=><option key={kind} value={kind}>{name}</option>)}</select>
      {Object.prototype.hasOwnProperty.call(interchangeTargets,handoff)&&<p>本次签收核对工程文件与清单。目标软件的回片及重连仍需分别验证。</p>}
      <button disabled={!reviewer.trim()||!intent.trim()} onClick={()=>run("qc.handoff",{kind:handoff,reviewer,reason:intent})}>核对交接文件与清单</button>
    </>}
    </section><section>
      <h3 aria-live="polite">{busy?"正在核对…":commit?.method==="qc.accept" ? "本次核对通过 · 待确认签收" : commit?.method==="qc.record" ? "本次核对 · "+(states[String(result?.status)]??"待核对")+"（未保存）" : result?.status?states[String(result.status)]??String(result.status):"变更预览"}</h3>
      {commit&&<><button onClick={()=>run(commit.method,commit.args,true)}>{["qc.accept","qc.handoff"].includes(commit.method)?"确认签收":commit.method==="qc.record"?"保存未通过记录":"确认应用"}</button>
        <button onClick={reset}>拒绝并保留原状</button></>}
      {result?<ReviewResult data={result}/>:<p>操作前先检查影响范围，预览不会改写工程或云端选片。</p>}
    </section></fieldset>
  </dialog>
}
