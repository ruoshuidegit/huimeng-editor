import { useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type { ProjectFile, EditorActionResult } from "./LocalEditor";
import { workspaceAction } from "./ReviewWorkspace";

export const targets = { otio: "DaVinci Resolve", fcpxml: "Final Cut Pro", premiere_xml: "Premiere Pro" };
export type Operation = keyof typeof targets | "reverse" | "freeze_frame";
type Props = { project: ProjectFile; action: Operation; clipId?: string; at: number;
  close: () => void; apply: (result: EditorActionResult, message: string) => void };
export function Interchange({project,action,clipId,at,close,apply}: Props) {
  const ref = useRef<HTMLDialogElement>(null);
  const [busy,setBusy] = useState(false);
  const [error,setError] = useState("");
  const [plan,setPlan] = useState("");
  const [summary,setSummary] = useState("");
  const [audioChanges,setAudioChanges] = useState<{clip_id:string;track_id:string;before_ms:number;after_ms:number;separated:boolean}[]>([]);
  const [receipt,setReceipt] = useState("");
  const [media,setMedia] = useState("copy");
  const [layers,setLayers] = useState("baked_alpha");
  const [version,setVersion] = useState("1.10");
  const [duration,setDuration] = useState(2000);
  const [start,setStart] = useState(0);
  const [burn,setBurn] = useState(false);
  const [proof,setProof] = useState("");
  const [appVersion,setAppVersion] = useState("");
  const [folder,setFolder] = useState("");
  const picture = action === "freeze_frame" || action === "reverse";
  const title = action === "freeze_frame" ? "插入定格" : action === "reverse" ? "倒放片段" : targets[action];
  useEffect(() => { ref.current?.showModal(); }, []);
  async function process() {
    setBusy(true); setError("");
    try {
      const result = picture
        ? await workspaceAction(project, "clip."+action, {clip_id:clipId,at_ms:at,duration_ms:duration,confirm:!!plan,plan})
        : await workspaceAction(project, "export."+action, {format:action,media_mode:media,overlay_mode:layers,
          application_version:appVersion.trim()||undefined,start_frame:start,burn_subtitles:burn,fcpxml_version:action==="fcpxml"?version:undefined,
          out_dir:folder.trim()||undefined, production_fingerprint:project.cloud_binding?proof.trim():undefined});
      const data = result.data;
      if (picture && !plan) {
        setPlan(String(data.plan));
        const changes = data.audio_changes as typeof audioChanges;
        setAudioChanges(changes);
        const details = action==="freeze_frame"
          ? `在 ${data.cut_at_ms} ms 插入静音定格，原片前后段保留原声设置。`
          : "倒放后该片段原声静音，独立声轨及分离对白继续正向播放。";
        setSummary(`源位置 ${data.source_ms} ms。${details}涉及 ${changes.length} 条独立音频。`);
      } else if (picture) {
        apply(result,title+"完成"); close();
      } else {
        apply(result,"已生成交换工程，待目标软件复核");
        const dropped = data.dropped as {clip_id:string;reason:string}[];
        setReceipt(`${data.output_path} · 未映射 ${dropped.length} 项。请在目标软件核对媒体、音轨、色彩与回片。明细见 ${data.report_path}`);
      }
    } catch(e) { setError(typeof e === "string" ? e : "处理失败，请重新核对活动工程。"); }
    finally { setBusy(false); }
  }
  return <dialog className="hm-agent-dialog" ref={ref} onCancel={e=>{e.preventDefault();if (!busy) close();}}>
    <div className="hm-dialog-inner">
      <div className="hm-dialog-head"><h1>{title}</h1><button className="hm-btn" disabled={busy} onClick={close}>关闭</button></div>
      <p className="hm-dialog-desc">{project.name} · 版本 {project.revision}</p>
      {receipt ? <p className="hm-dialog-desc" style={{overflowWrap:"anywhere"}}>{receipt}</p> :
        <fieldset disabled={busy || !!plan} style={{display:"grid",gap:12,border:0}}>
          {picture ? <>
            {action==="freeze_frame" && <label>播放头 {at} ms · 定格时长（毫秒） <input type="number" min={100} max={60000} value={duration} onChange={e=>setDuration(+e.target.value)} /></label>}
            <p>{summary || "先查看源位置与声音影响，再确认生成派生片段。原片保留，可撤销。"}</p>
            {audioChanges.length>0 && <ul style={{margin:0,maxHeight:150,overflow:"auto"}}>
              {audioChanges.map(a=><li key={a.track_id+":"+a.clip_id}>
                {a.track_id.toUpperCase()} · {a.separated?"已分离音轨":"独立音轨"} · {a.before_ms} ms
                {a.before_ms===a.after_ms?"（位置不变）":` → ${a.after_ms} ms`}
              </li>)}
            </ul>}
          </> : <>
            <label>交接目录 <input style={{width:"70%"}} placeholder="默认为工程所在目录，可填写已有目录的绝对路径" value={folder} onChange={e=>setFolder(e.target.value)}/></label>
            <label>媒体 <select className="hm-select" value={media} onChange={e=>setMedia(e.target.value)}><option value="copy">复制素材</option><option value="link">链接原片（移动后需重连）</option></select></label>
            <label>包装 <select className="hm-select" value={layers} onChange={e=>{setLayers(e.target.value);setBurn(false);}}><option value="baked_alpha">透明图层</option><option value="skip">跳过包装，保留字幕文件</option></select></label>
            <label><input type="checkbox" disabled={layers==="skip" || !project.packaging.subtitle_enabled} checked={burn} onChange={e=>setBurn(e.target.checked)}/> 将字幕烘焙为透明画面</label>
            {action==="fcpxml" && <label>FCPXML <select className="hm-select" value={version} onChange={e=>setVersion(e.target.value)}><option>1.10</option><option>1.11</option></select></label>}
            <label>目标软件版本 <input placeholder="选填，如 19.1" value={appVersion} onChange={e=>setAppVersion(e.target.value)}/></label>
            <label>时间码起始帧 <input type="number" min={0} value={start} onChange={e=>setStart(+e.target.value)}/></label>
            {project.cloud_binding && <label>制作确认指纹 <input value={proof} autoComplete="off" onChange={e=>setProof(e.target.value)} /></label>}
            <small>导出后请核对交接清单。复杂特效、音频包络和 HDR 可能需要在目标软件中重建。</small>
          </>}
        </fieldset>}
      {error && <p role="alert">{error}</p>}
      {!receipt && <button className="hm-btn hm-btn-primary" disabled={busy || (!picture && !!project.cloud_binding && !proof.trim())} onClick={()=>void process()}>
        {busy ? "处理中…" : picture ? (plan ? "确认应用" : "预览影响") : "导出工程"}</button>}
      {picture && busy && plan && <button className="hm-btn" onClick={()=>void workspaceAction(project,"clip.cancel",{plan}).catch(()=>setError("操作已结束或尚未开始"))}>取消处理</button>}
    </div>
  </dialog>;
}

interface Status {hosts:{host:string;detected:boolean;installation:boolean;version:string|null;skill_configured:boolean;conflict:boolean}[];
  bridge:boolean;operable:boolean;recent:[string,boolean][]}
export function AgentStatus({dialog,enabled}:{dialog:{current:HTMLDialogElement|null};enabled?:boolean}) {
  const [data,setData]=useState<Status>();
  useEffect(()=>{
    let current=true;
    let requestId=0;
    const refresh=()=>{
      const id=++requestId;
      if (!dialog.current?.open) {setData(undefined);return;}
      void invoke<Status>("editor_agent_status")
        .then(s=>{if(current && id===requestId)setData(s);})
        .catch(()=>{if(current && id===requestId)setData(undefined);});
    };
    setData(undefined);
    const observer=new MutationObserver(refresh);
    if(dialog.current) observer.observe(dialog.current,{attributes:true,attributeFilter:["open"]});
    refresh(); const timer=setInterval(refresh,3000);
    return ()=>{current=false;observer.disconnect();clearInterval(timer);};
  },[dialog,enabled]);
  return <section className="hm-snippet-block"><strong>宿主诊断</strong>
    {!data && <p>暂未取得联动状态，正在核对。</p>}
    {data && <><p>回环{data.bridge?"已开启":"已关闭"} · 当前工程{data.operable?"可联动":"不可联动"}</p>
    <table style={{width:"100%",textAlign:"left"}}><thead><tr><th>宿主</th><th>位置</th><th>版本</th><th>统一 Skill</th></tr></thead>
    <tbody>{data.hosts?.map(h=><tr key={h.host}><td>{h.host}</td><td>{h.installation?"已安装":h.detected?"发现配置":"未发现"}</td>
      <td>{h.version??"待核实"}</td><td>{h.conflict?"冲突":h.skill_configured?"已配置":"未配置"}</td></tr>)}</tbody></table>
    <p>最近操作　{data.recent.map(([label,ok])=>label+(ok?"成功":"失败")).join(" · ")||"暂无"}</p></>}
    <small>在统一 CLI 安装包中运行 <code>node install.mjs --detect</code>，核对目标与冲突后按提示确认。检测不会启动宿主。</small>
  </section>;
}
