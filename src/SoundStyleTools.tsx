import { useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { workspaceAction } from "./ReviewWorkspace";
import { Artwork, fonts, packs, ANCHOR_GRID, type OverlayItem } from "./TimelineStyle";
import type { ProjectFile, EditorActionResult } from "./LocalEditor";
import "./TimedTools.css";

type Props={p:ProjectFile;apply:(v:EditorActionResult,message:string)=>void;close:()=>void;seek:(ms:number)=>void};
type Data=Record<string,unknown>;
type Episode={episode_id:string;number:number;path?:string;name:string;facts?:Data;role_ids?:Data};
const names=["对白降噪","节拍与重拍","曲库标签","动态包装","整剧规则"];
const split=(v:string)=>v.split(/[，,\s]+/).map(t=>t.trim()).filter(Boolean);
const numbers=(v:string)=>split(v).map(t=>{
  const n=Number(t);if(!Number.isSafeInteger(n)||n<0)throw new Error("请填写毫秒整数");return n;
});
const toggle=(ids:string[],v:string)=>ids.includes(v)?ids.filter(i=>i!==v):[...ids,v];
const tags=(mood:string,instrument:string,intensity:string)=>({mood_tags:split(mood),instruments:split(instrument),intensity_bias:intensity||null});
export default function SoundStyleTools({p,apply,close,seek}:Props){
  const [tab,choose]=useState(0);
  const [result,show]=useState<Data>();
  const [offer,setOffer]=useState<{method:string;input:Data}>();
  const [busy,wait]=useState(false);
  const [reveal,open]=useState(false);
  const [reviewer,sign]=useState("");
  const [reason,explain]=useState("");
  const [append,setAppend]=useState(true);
  const [preset,strength]=useState<string>(p.audio_mix?.audio_finish_preset??"gentle_denoise");
  const [backend,useBackend]=useState("auto");
  const clips=p.tracks.find(t=>t.kind==="video")?.clips??[];
  const sources=[...clips.filter(c=>p.source_media.find(m=>m.media_id===c.media_id)?.has_audio&&!c.muted).map(c=>({...c,track_id:"a1"})),...(p.audio_clips??[]).filter(c=>c.track_id==="a2"&&!c.muted)];
  const music=(p.audio_clips??[]).filter(c=>c.track_id==="a3");
  const [id,setID]=useState(sources[0]?.clip_id??"");
  const [bgm,setBgm]=useState(music[0]?.clip_id??"");
  const src=sources.find(v=>v.clip_id===id);
  const [start,setStart]=useState(src?.source_in_ms??0);
  const [end,setEnd]=useState(start+Math.min(4000,Math.round((src?.duration_ms??0)*(src?.speed??1))));
  const [protectedText,protect]=useState("");
  const [beat,setBeat]=useState("");
  const [down,setDown]=useState("");
  const [bank,setBank]=useState(0);
  const [tagBase,setTagBase]=useState<{expected_version:number;expected_sha256:string}>();
  const [labels,edit]=useState(["","","","","",""]);
  const [selected,select]=useState<string[]>([]);
  const [pack,theme]=useState<string>(p.packaging.pack_code);
  const [anchor,place]=useState("upper_left");
  const [font,typeface]=useState("sans_bold");
  const [lock,hold]=useState(false);
  const [color,tint]=useState("#FFD55B");
  const [text,title]=useState("");
  const [key,setKey]=useState(p.workspace?.sound_style?.series?.series_key??"");
  const [local,setLocal]=useState(p.workspace?.sound_style?.series?.local_series_id??"");
  const current=String(p.cloud_binding?.episode_ids[0]??p.project_id);
  const [episodes,setEpisodes]=useState<Episode[]>([{episode_id:current,number:p.cloud_binding?.episode_numbers[0]??p.workspace?.sound_style?.series?.number??1,name:p.name}]);
  const [include,setInclude]=useState([current]);
  const [interval,setInterval]=useState(1);
  const [cool,setCool]=useState(2);
  const [more,setMore]=useState("[]");
  const [roleIDs,setRoleIDs]=useState("{}");
  const [roleByEpisode,setRoleByEpisode]=useState<Record<string,string>>({});
  const [unlockRules,setUnlockRules]=useState<string[]>([]);
  const reset=()=>{show(undefined);setOffer(undefined);open(false)};
  async function run(method:string,input:Data,write=false){
    reset();wait(true);
    try{
      const res=await workspaceAction(p,method,input);
      show(res.data);
      if(method==="library.tags"&&(input.action==="inspect"||write)&&res.data.manual){
        const manual=res.data.manual as {include:Data;exclude:Data};
        const values=(part:Data)=>[(part.mood_tags as string[]).join(", "),(part.instruments as string[]).join(", "),String(part.intensity_bias??"")];
        edit([...values(manual.include),...values(manual.exclude)]);
        setTagBase({expected_version:Number(res.data.version),expected_sha256:String(res.data.sha256)});
      }
      if(method==="series.plan"&&write)setUnlockRules([]);
      if(write){if(method!=="library.tags")apply(res,"已采纳声音与整剧设置");return}
      if(res.data.plan&&!res.data.blocked&&!res.data.reused&&input.action!=="inspect")setOffer({method,input:{...input,confirm:true,plan:res.data.plan}});
    }catch(e){show({提示:String(e)})}finally{wait(false)}
  }
  function safe(fn:()=>void){try{fn()}catch(e){reset();show({提示:String(e)})}}
  function rowChange(i:number,value:Partial<Episode>){setEpisodes(episodes.map((v,k)=>i===k?{...v,...value}:v))}
  async function pick(){
    reset();wait(true);
    try{
      const file=await invoke<string|null>("editor_pick_file",{kind:"project"});
      if(!file)return;
      const {data}=await workspaceAction(p,"series.inspect",{add_path:file});
      const row=data as Episode;
      if(episodes.some(v=>v.episode_id===row.episode_id))throw new Error("分集重复");
      setEpisodes([...episodes,{...row,number:row.number??episodes.length+1}]);
    }catch(e){show({提示:String(e)})}finally{wait(false)}
  }
  const rule=(field:string,value:unknown)=>({scope:"series",source:"manual",confirmed:true,version:1,field,value,reason});
  const signer=<div className="hm-evidence-row"><label>确认人<input value={reviewer} onChange={e=>sign(e.target.value)}/></label>
    <label>理由<input value={reason} onChange={e=>explain(e.target.value)}/></label></div>;
  const packMenu=<label>主题<select value={pack} onChange={e=>theme(e.target.value)}>
    {packs.map(v=><option key={v.pack_code} value={v.pack_code}>{v.name} · {v.category}</option>)}</select></label>;
  const changes=Array.isArray(result?.changes)?result.changes as {id?:string;after?:OverlayItem}[]:[];
  const wave=result?.audio as string[]|undefined;
  const rows=(result?.rows??(result?.layout as Data)?.rows) as {overlay_id:string;text:string;range:number[];warnings:string[]}[]|undefined;
  const groups=result?.episodes as {number:number;selected:boolean;introduced:string[];cooling:string[];shots:{first:string[];location?:string;show_location:boolean}[]}[]|undefined;
  return <dialog className="hm-review hm-evidence" aria-label="声音与整剧风格" ref={el=>{if(el&&!el.open)el.showModal()}} onCancel={close}>
    <header><strong>声音与整剧风格 · r{p.revision}</strong><button onClick={close}>关闭</button></header>
    <nav style={{padding:"8px 16px"}}>{names.map((name,i)=><button key={name} aria-pressed={tab===i} disabled={busy||tab===i} onClick={()=>{reset();choose(i)}}>{name}</button>)}</nav>
    <fieldset disabled={busy}><section onChange={reset}>
    {tab===0&&<>
      <h3>核实对白窗</h3>
      <p>填写素材时间。仅处理已核实的 A1 对白或 A2 独立对白，自动旁路切点、突发声与尾音。新增时保留其他窗口，处理强度适用于整条对白。</p>
      <select value={id} onChange={e=>{const c=sources.find(v=>v.clip_id===e.target.value);if(c){setID(c.clip_id);setStart(c.source_in_ms);setEnd(c.source_in_ms+Math.min(4000,Math.round(c.duration_ms*c.speed)))}}}>
        {sources.map(c=><option key={c.clip_id} value={c.clip_id}>{c.track_id} · {c.label} · {c.start_ms} ms</option>)}</select>
      <div className="hm-evidence-row"><label>源入点 ms<input type="number" min={0} value={start} onChange={e=>setStart(e.target.valueAsNumber)}/></label><label>源出点 ms<input type="number" value={end} onChange={e=>setEnd(e.target.valueAsNumber)}/></label></div>
      <label>额外保护区间（可选，每组两个毫秒值）<input placeholder="800 920, 1520 1750" value={protectedText} onChange={e=>protect(e.target.value)}/></label>
      <div className="hm-evidence-row"><label>强度<select value={preset} onChange={e=>strength(e.target.value)}><option value="off">关闭</option><option value="gentle_denoise">轻度降噪</option><option value="cinema_vocal">影院对白</option></select></label>
      <label>后端<select value={backend} onChange={e=>useBackend(e.target.value)}><option value="auto">自动 · 当前 FFmpeg</option><option value="ffmpeg">FFmpeg</option><option disabled>AI · 待验收</option></select></label></div>
      {signer}
      {!!p.audio_mix?.denoise_windows?.length&&<label>已有 {p.audio_mix.denoise_windows.length} 个窗口
        <select value={append?"append":"replace"} disabled={preset==="off"} onChange={e=>setAppend(e.target.value==="append")}>
          <option value="append">追加新窗口</option><option value="replace">替换全部窗口</option>
        </select>{preset==="off"&&"关闭将清除已有处理窗口，可撤销"}</label>}
      <button disabled={preset!=="off"&&(!src||!reviewer.trim()||!reason.trim())} onClick={()=>safe(()=>{
        const raw=numbers(protectedText);if(raw.length%2)throw new Error("请成对填写保护区间");
        void run("audio.denoise",{backend,preset,reviewer,append,windows:[{clip_id:id,track_id:src?.track_id,start_ms:start,end_ms:end,reason,protect:raw.filter((_,i)=>i%2===0).map((v,i)=>[v,raw[i*2+1]])}]})
      })}>预览处理范围</button>
      {p.audio_mix?.denoise_windows?.map((w,i)=><button key={i} onClick={()=>run("audio.compare",{window:i,listen:w.end_ms-w.start_ms<=12000})}>对照已采纳窗口 {i+1} · {w.start_ms}–{w.end_ms} ms</button>)}
    </>}
    {tab===1&&<>
      <h3>素材节拍</h3><p>原片毫秒数以逗号分隔。重拍须同时出现在节拍中。有对白、跨淡化或倍速歧义的位置只建议打点。</p>
      <select value={bgm} onChange={e=>setBgm(e.target.value)}>{music.map(c=><option key={c.clip_id} value={c.clip_id}>A3 · {c.label}</option>)}</select>
      <button disabled={!bgm} onClick={()=>run("beat.detect",{clip_id:bgm})}>分析能量起音</button>
      <button onClick={()=>run("beat.query",{})}>查看工程落点</button>
      <label>节拍<textarea value={beat} onChange={e=>setBeat(e.target.value)}/></label>
      <label>重拍<textarea value={down} onChange={e=>setDown(e.target.value)}/></label>
      <label>标注人<input value={reviewer} onChange={e=>sign(e.target.value)}/></label>
      <button disabled={!bgm||!reviewer.trim()} onClick={()=>safe(()=>void run("beat.record",{clip_id:bgm,beats_ms:numbers(beat),downbeats_ms:numbers(down),reviewer}))}>预览人工标注</button>
    </>}
    {tab===2&&<>
      <h3>人工标签与排除</h3><p>按曲库编号查看规则、人工与建议来源。提交会替换该曲的人工层，排除项优先。曲库决定独立撤回。</p>
      <label>曲库编号<input type="number" min={0} value={bank} onChange={e=>{setBank(e.target.valueAsNumber);setTagBase(undefined);edit(["","","","","",""])}}/></label>
      <button onClick={()=>run("library.tags",{bank_id:bank,action:"inspect"})}>查看来源</button>
      <button onClick={()=>run("library.tags",{bank_id:bank,action:"sample"})}>核对采样覆盖</button>
      <button onClick={()=>run("library.tags",{bank_id:bank,action:"detect_beats"})}>补测缺失节拍</button>
      {!tagBase&&<p>请先查看来源，读取当前人工决定。</p>}
      {["情绪","乐器","强度","排除情绪","排除乐器","排除强度"].map((label,i)=><label key={label}>{label}<input disabled={!tagBase} value={labels[i]} onChange={e=>edit(labels.map((v,j)=>i===j?e.target.value:v))}/></label>)}
      {signer}
      <button disabled={!tagBase||!reviewer.trim()||!reason.trim()} onClick={()=>run("library.tags",{...tagBase,bank_id:bank,action:"edit",reviewer,reason,include:tags(labels[0],labels[1],labels[2]),exclude:tags(labels[3],labels[4],labels[5])})}>比较标签</button>
      <button disabled={!tagBase} onClick={()=>run("library.tags",{...tagBase,bank_id:bank,action:"undo"})}>预览撤销人工决定</button>
    </>}
    {tab===3&&<>
      <h3>动态包装</h3><p>点击物件选择。字号、描边、阴影和入退场时间可在单卡属性中微调。</p>
      {p.overlays.map(o=><button key={o.overlay_id} onClick={()=>{reset();select(toggle(selected,o.overlay_id))}}>{selected.includes(o.overlay_id)?"✓ ":""}{o.text}</button>)}
      {packMenu}
      <div className="hm-evidence-row"><label>字体<select value={font} onChange={e=>typeface(e.target.value)}>{Object.entries(fonts).map(([id,label])=><option key={id} value={id}>{label}</option>)}</select></label>
      <label>锚点<select value={anchor} onChange={e=>place(e.target.value)}>{ANCHOR_GRID.map(a=><option key={a.anchor} value={a.anchor}>{a.label}</option>)}</select></label></div>
      <label>替换文字（留空保留）<input value={text} onChange={e=>title(e.target.value)}/></label>
      <button onClick={()=>{reset();hold(!lock)}}>{lock?"✓ ":""}锁定本次设置</button>
      <button disabled={!selected.length} onClick={()=>run("template.apply",{manual:true,ids:selected,fields:{pack_code:pack,anchor,title_font:font,...(text.trim()?{text}: {})},lock:lock?["pack_code","anchor","title_font",...(text.trim()?["text"]:[])]:[],avoid:!lock})}>预览所选卡片</button>
      <button disabled={!selected.length} onClick={()=>run("template.apply",{manual:true,ids:selected,fields:{},unlock:["pack_code","anchor","title_font","text"]})}>解除所选参数锁</button>
      <button onClick={()=>run("template.inspect",{})}>检查首中尾与遮挡</button>
      <label>可信词强调色<input type="color" value={color} onChange={e=>tint(e.target.value)}/></label>
      <button onClick={()=>run("template.apply",{subtitles:true,fields:{emphasis_color:color}})}>预览逐字强调</button>
      <button onClick={()=>run("template.apply",{subtitles:true,fields:{emphasis_color:null}})}>取消强调</button>
    </>}
    {tab===4&&<>
      <h3>按叙事集序冻结计划</h3>
      <p>按勾选范围生成差异。确认只提交当前工程，其他集保留为待审建议。未关联的同名角色不自动合并。</p>
      <label>整剧规则标识<input value={key} onChange={e=>setKey(e.target.value)}/></label>
      {!p.cloud_binding&&<label>本地剧集 ID<input value={local} onChange={e=>setLocal(e.target.value)}/></label>}
      {episodes.map((ep,i)=><div key={ep.episode_id} className="hm-evidence-row">
        <button onClick={()=>{reset();setInclude(toggle(include,ep.episode_id))}}>{include.includes(ep.episode_id)?"✓ ":""}{ep.name}</button>
        <label>第几集<input min={1} disabled={!!p.cloud_binding} type="number" value={ep.number} onChange={e=>rowChange(i,{number:e.target.valueAsNumber})}/></label>
        <label>本集身份映射<input placeholder='{"角色名":"本集编号"}' value={roleByEpisode[ep.episode_id]??""}
          onChange={e=>setRoleByEpisode({...roleByEpisode,[ep.episode_id]:e.target.value})}/></label>
        {!!i&&<button onClick={()=>{reset();setEpisodes(episodes.filter((_,n)=>n!==i));setInclude(include.filter(v=>v!==ep.episode_id))}}>移除</button>}
      </div>)}
      <button onClick={()=>void pick()}>加入分集工程</button>
      <button onClick={()=>run("series.inspect",{})}>查看当前计划</button>
      {packMenu}
      <div className="hm-evidence-row"><label>地点间隔（集）<input type="number" min={0} value={interval} onChange={e=>setInterval(e.target.valueAsNumber)}/></label>
      <label>音乐冷却（集）<input type="number" min={0} value={cool} onChange={e=>setCool(e.target.valueAsNumber)}/></label></div>
      <label>确认依据<input value={reason} onChange={e=>explain(e.target.value)}/></label>
      <details><summary>跨集角色身份</summary><p>对已确认的同一角色填写统一编号。同名异人请分别在各集指定身份。</p>
      <textarea placeholder='{"角色名":"统一编号"}' value={roleIDs} onChange={e=>setRoleIDs(e.target.value)}/></details>
      <details><summary>单集和镜头覆盖规则</summary><textarea value={more} onChange={e=>setMore(e.target.value)}/></details>
      <button disabled={!key.trim()||!reason.trim()||(!p.cloud_binding&&!local.trim())} onClick={()=>safe(()=>void run("series.plan",{series_key:key,local_series_id:local,selected:include,episodes:episodes.map(ep=>({...ep,role_ids:{...JSON.parse(roleIDs),...JSON.parse(roleByEpisode[ep.episode_id]||"{}")}})),manual:true,unlock_rules:unlockRules,
        rules:[rule("pack_code",pack),rule("location_interval",interval),rule("music_cooldown",cool),...JSON.parse(more)]}))}>生成分集差异</button>
    </>}
    </section><section aria-live="polite">
      <h3>{busy?"正在核对…":offer?"待确认的变更":result?.blocked?"请先处理冲突":"核对结果"}</h3>
      {tab===4&&Array.isArray(result?.conflicts)&&(result.conflicts as {rule_id?:string;field:string}[]).map((c,i)=>c.rule_id?
        <button key={i} onClick={()=>{setOffer(undefined);setUnlockRules(toggle(unlockRules,c.rule_id!))}}>{unlockRules.includes(c.rule_id)?"已选解除，重新生成差异":"解除人工规则锁"} · {c.field}</button>:null)}
      {offer&&<><button onClick={()=>run(offer.method,offer.input,true)}>确认应用</button><button onClick={reset}>保留原状</button></>}
      {tab===4&&result?.limited===true&&<p className="hm-evidence-warn">集序或相邻集资料不全，跨集结论待核。</p>}
      {tab===0&&result?.operation==="replace"&&Number(result.previous_windows)>0&&<p className="hm-evidence-warn">将替换已有的 {Number(result.previous_windows)} 个窗口。</p>}
      {!result&&<p>先预览再确认。当前操作不下载模型，不上传素材。</p>}
      {wave&&<>{wave.map((src,i)=><div key={i}>{i?"B":"A"}<audio style={{width:"100%"}} controls src={src}/></div>)}
        <button onClick={()=>open(true)}>揭示对照组</button>{reveal&&<p>本次设置为 {result?.current_index===0?"A":"B"}</p>}</>}
      {rows?.map(r=><div key={r.overlay_id}><button onClick={()=>{close();seek(r.range[0])}}>{r.text} · {r.range.join("–")} ms</button>
        {r.warnings.map(w=><p key={w} className="hm-evidence-warn">{w}</p>)}</div>)}
      {changes.map((c,i)=>c.after?.overlay_id?<div className="hs-proof hs-card-proof" key={i}><Artwork fit frame={p} item={c.after}/></div>:null)}
      {groups?.map(ep=><p key={ep.number}>第 {ep.number} 集 · {ep.selected?"选定":"参考"} · 首次登场 {ep.shots.flatMap(v=>v.first).join("、")||"无"} · 地点 {ep.shots.filter(v=>v.show_location).map(v=>v.location).join("、")||"无"} · 冷却 {ep.cooling.length} 首</p>)}
      {result&&(!wave||reveal)&&<details open={!rows&&!groups}><summary>查看数据和依据</summary><pre style={{whiteSpace:"pre-wrap"}}>{JSON.stringify({...result,audio:undefined},null,2)}</pre></details>}
    </section></fieldset>
  </dialog>;
}
