import { Icon } from "./EditorIcon";
import { memo, useEffect, useMemo, useState, type CSSProperties } from "react";
import catalog from "./timelineStyles.json";
import { Scene } from "./StyleScene";
import { ANCHOR_GRID, Artwork, CardFields, defaultPackaging, packs, roles, sampleCard, sampleCue, SlotPicker, slots,
  type Frame, type OverlayItem, type PackCode, type Packaging, type StyleChoice, type Slot } from "./TimelineStyle";

export { Scene };

const ratios = { "16:9": [1280, 720], "9:16": [720, 1280], "1:1": [720, 720] };
const ThemeTile = memo(function ThemeTile({ code, active, onSelect }: {
  code: PackCode; active: boolean; onSelect: (id: PackCode) => void;
}) {
  const p = catalog.packs[code];
  const cover = { ...sampleCard(code, "chapter_card"), design: { fields: {}, theme_overrides: {} } };
  return (
    <div className="hs-tile" data-active={active}>
      <button type="button" className="hs-cover-action" aria-label={p.name} title={p.description}
        aria-pressed={active} onClick={() => onSelect(code)} />
      <span className="hs-cover">
        <Scene code={code} small />
        <Artwork fit frame={{ width: 1280, height: 720, packaging: defaultPackaging(code), platform_safe_zone: "standard" }}
          item={cover} />
        {active && <i><Icon name="check" /></i>}
      </span>
      <span className="hs-caption"><strong>{p.name}</strong><small>{p.category}</small></span>
    </div>
  );
});

function StylePlayer({ item, frame, role }: { item: OverlayItem; frame: Frame; role: string }) {
  const { width, height, packaging } = frame;
  const code = packaging.pack_code;
  const [guides, setGuides] = useState(false);
  const [time, setTime] = useState<number | null>(null);
  const [startedAt, setStartedAt] = useState<number | null>(null);
  const duration = item.end_ms;
  const current = time ?? Math.min(900, duration / 2);
  const playing = startedAt !== null;

  useEffect(() => {
    if (startedAt === null) return;
    let id: number;
    const tick = (now: number) => {
      const ms = Math.max(0, now - startedAt);
      if (ms >= duration) {
        setStartedAt(null);
        setTime(null);
        return;
      }
      setTime(ms);
      id = requestAnimationFrame(tick);
    };
    id = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(id);
  }, [startedAt, duration]);

  function start(from: number) {
    setTime(from);
    setStartedAt(performance.now() - from);
  }

  return <>
    <div className="hs-screen">
      <div className="hs-ambient" aria-hidden="true"><Scene code={code} small /></div>
      <div className="hs-film" style={{ "--ratio": width / height } as CSSProperties}>
        <Scene code={code} ratio={width / height}/>
        {item.text.trim() && <Artwork frame={frame} item={item} time={current} overlaps={!!role} />}
        {role && <Artwork frame={frame} cue={sampleCue(role)} />}
        {guides && <div className={"hs-guide" + (width < height ? " is-portrait" : "")} aria-hidden="true" />}
      </div>
    </div>
    <div className="hs-transport">
      <button type="button" className="hs-play" aria-label={playing ? "暂停" : "播放动效"}
        title={playing ? "暂停" : "播放动效"}
        onClick={() => playing ? setStartedAt(null) : start(time ?? 0)}>
        <Icon name={playing ? "pause" : "play"} />
      </button>
      <button type="button" className="hs-icon" aria-label="从头播放" title="从头播放" onClick={() => start(0)}>
        <Icon name="replay" />
      </button>
      <input className="hs-scrub" aria-label="动效时间" type="range" min={0} max={duration - 1}
        value={Math.floor(current)} style={{ "--progress": current / duration * 100 + "%" } as CSSProperties}
        onChange={(e) => { setStartedAt(null); setTime(+e.target.value); }} />
      <small><b>{(current / 1000).toFixed(2)}</b> / {(duration / 1000).toFixed(2)} s</small>
      <button type="button" className="hs-icon hs-guides" aria-pressed={guides} aria-label="安全区"
        title="显示或隐藏安全区" onClick={() => setGuides(!guides)}>
        <Icon name="guide" /><span>安全区</span>
      </button>
    </div>
  </>;
}

export default function StyleGallery({
  onUse,
  onApplyTheme,
  onClose,
  initialCode,
  initialRatio,
  mode = "hub",
  busy,
}: {
  onUse: (choice: StyleChoice) => void;
  onApplyTheme?: (packaging: Packaging) => void;
  onClose?: () => void;
  initialCode?: PackCode;
  initialRatio?: keyof typeof ratios;
  mode?: "hub" | "editor";
  busy: boolean;
}) {
  const [code, setCode] = useState<PackCode>(initialCode ?? "gufeng_ink");
  const [slot, setSlot] = useState<Slot>("chapter_card");
  const [ratio, setRatio] = useState<keyof typeof ratios>(initialRatio ?? "16:9");
  const [role, setRole] = useState("dialogue");
  const [expanded, setExpanded] = useState(false);
  const [drafts, setDrafts] = useState<Record<string, OverlayItem>>({});
  const [query, setQuery] = useState("");
  const [category, setCategory] = useState("all");
  const [width, height] = ratios[ratio];
  const pack = catalog.packs[code];
  const packaging = defaultPackaging(code);
  const frame: Frame = { width, height, platform_safe_zone: "short_drama_vertical", packaging };
  const key = code + ":" + slot;
  const item = drafts[key] ?? sampleCard(code, slot);
  const design = item.design!;
  const zoom = Math.round((design.theme_overrides.scale ?? 1) * 100);
  const change = (next: OverlayItem) => setDrafts((all) => ({ ...all, [key]: next }));

  const categories = useMemo(() => {
    const seen = new Set<string>();
    for (const p of packs) {
      if (p.category) seen.add(p.category);
    }
    return ["all", ...Array.from(seen)];
  }, []);

  const visiblePacks = useMemo(() => {
    const q = query.trim().toLowerCase();
    return packs.filter((p) => {
      if (category !== "all" && p.category !== category) return false;
      if (!q) return true;
      return (
        p.name.toLowerCase().includes(q) ||
        p.category.toLowerCase().includes(q) ||
        p.pack_code.toLowerCase().includes(q) ||
        (p.description || "").toLowerCase().includes(q) ||
        (p.match_keywords || []).some((kw) => kw.toLowerCase().includes(q))
      );
    });
  }, [category, query]);

  useEffect(() => {
    const exit = (e: KeyboardEvent) => {
      if (e.key !== "Escape") return;
      if (expanded) setExpanded(false);
      else if (mode === "editor" && onClose) onClose();
    };
    if (!expanded && !(mode === "editor" && onClose)) return;
    window.addEventListener("keydown", exit);
    return () => window.removeEventListener("keydown", exit);
  }, [expanded, mode, onClose]);

  const isEditor = mode === "editor";
  return <section className={"hs-gallery" + (expanded ? " is-expanded" : "") + (isEditor ? " is-editor-modal" : "")}>
    <header className="hs-heading">
      <div><h1>剪辑样式库</h1><p>{packs.length} 套主题 · {packs.length * slots.length} 款包装</p></div>
      <div className="hs-heading-actions">
        {isEditor && onApplyTheme && (
          <button type="button" className="hm-btn" disabled={busy}
            title="将所选主题应用到当前工程，不插入卡片" onClick={() => onApplyTheme(packaging)}>
            <Icon name="check" />仅设为工程主题
          </button>
        )}
        <button type="button" className="hs-primary" disabled={busy || !item.text.trim()}
          title={isEditor ? "套用当前主题并将此包装卡插入播放头" : "选择本地视频并新建工程，不会覆盖已有工程"}
          onClick={() => onUse({ packaging, item })}>
          <Icon name="add" />{isEditor ? "套用主题并插入此卡" : "用此样式新建工程"}
        </button>
        {isEditor && onClose && (
          <button type="button" className="hs-icon" aria-label="关闭样式库" title="关闭样式库 (Esc)" onClick={onClose}>
            <Icon name="close" />
          </button>
        )}
      </div>
    </header>
    <div className="hs-work">
      <div className="hs-tiles-col">
        {packs.length > 6 && (
          <div className="hs-filter-bar">
            <input className="hs-filter-input" value={query} placeholder="搜索主题或题材" aria-label="搜索主题或题材"
              onChange={(e) => setQuery(e.target.value)} />
            <div className="hs-cat-chips" role="group" aria-label="按题材筛选">
              {categories.map((cat) => (
                <button key={cat} type="button" aria-pressed={category === cat}
                  onClick={() => setCategory(cat)}>
                  {cat === "all" ? "全部" : cat}
                </button>
              ))}
            </div>
          </div>
        )}
        <div className="hs-tiles" role="group" aria-label="题材主题">
          {visiblePacks.map((p) => <ThemeTile key={p.pack_code} code={p.pack_code as PackCode}
            active={code === p.pack_code} onSelect={setCode} />)}
          {visiblePacks.length === 0 && (
            <div className="hs-tiles-empty">
              <span>没有匹配的主题</span>
              <button type="button" className="hm-link-btn" onClick={() => { setQuery(""); setCategory("all"); }}>清空筛选</button>
            </div>
          )}
        </div>
      </div>
      <div className="hs-theater">
        <div className="hs-theater-head">
          <strong>{pack.name}<span> / {pack.config.slots[slot].label}</span></strong>
          <div className="hs-segments" role="group" aria-label="预览比例">
            {(Object.keys(ratios) as (keyof typeof ratios)[]).map((r) =>
              <button key={r} type="button" aria-pressed={ratio === r} onClick={() => setRatio(r)}>{r}</button>)}
          </div>
          <button type="button" className="hs-icon" aria-label={expanded ? "退出放大" : "放大预览"}
            title={expanded ? "退出放大 (Esc)" : "放大预览"} onClick={() => setExpanded(!expanded)}>
            <Icon name={expanded ? "restore" : "expand"} />
          </button>
        </div>
        <StylePlayer key={key} item={item} frame={frame} role={role} />
      </div>
      <aside className="hs-inspector hs-stack">
        <div className="hs-row"><strong>包装模板</strong>
          <button type="button" className="hs-reset" title="仅重置当前模板" disabled={!drafts[key]}
            onClick={() => setDrafts((all) => {
              const next = { ...all };
              delete next[key];
              return next;
            })}><Icon name="replay" />重置</button>
        </div>
        <SlotPicker value={slot} onPick={setSlot} />
        <div className="hs-stack hs-group">
          <CardFields item={item} change={change} pack={code} />
          {!item.text.trim() && <span className="hs-warning" role="alert">请填写主文案后再{isEditor ? "插入卡片" : "新建工程"}。</span>}
        </div>
        <div className="hs-stack hs-group">
          <strong>画面布局</strong>
          <div className="hs-placement">
            <div className="hs-anchor" role="group" aria-label="包装位置">
              {ANCHOR_GRID.map((cell) => <button key={cell.anchor} type="button" aria-label={cell.label}
                aria-pressed={item.anchor === cell.anchor} title={cell.label}
                onClick={() => change({ ...item, anchor: cell.anchor })}><span /></button>)}
            </div>
            <div className="hs-placement-info">
              <div className="hs-row"><span>位置</span><b>{ANCHOR_GRID.find((a) => a.anchor === item.anchor)?.label}</b></div>
              <label className="hs-scale"><span>缩放</span><b>{zoom}%</b>
                <input className="hs-scrub" aria-label="缩放" type="range" min={50} max={180} step={5} value={zoom}
                  style={{ "--progress": (zoom - 50) / 130 * 100 + "%" } as CSSProperties}
                  onChange={(e) => change({ ...item, design: {
                    ...design, theme_overrides: { ...design.theme_overrides, scale: +e.target.value / 100 },
                  } })} />
              </label>
            </div>
          </div>
        </div>
        <div className="hs-stack hs-group">
          <strong>字幕预览</strong>
          <div className="hs-segments" role="group" aria-label="字幕预览">
            {Object.entries({ ...roles, "": "关闭" }).map(([id, text]) =>
              <button type="button" key={id} aria-pressed={role === id} onClick={() => setRole(id)}>{text}</button>)}
          </div>
        </div>
      </aside>
    </div>
  </section>;
}
