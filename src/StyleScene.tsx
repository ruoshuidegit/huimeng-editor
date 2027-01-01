import { memo, useId } from "react";
import type catalog from "./timelineStyles.json";

type ScenePackCode = keyof typeof catalog.packs;

const colors: Record<ScenePackCode, string[]> = {
  gufeng_ink: ["#12263a", "#547982", "#c6c9b5", "#122b35", "#091923", "#fff0c5"],
  modern_urban: ["#222f66", "#7a89be", "#ffc0a3", "#283b67", "#101934", "#ffdda5"],
  suspense_noir: ["#060c14", "#18364a", "#668088", "#12202e", "#08111c", "#fc594b"],
  anime_cyber: ["#251854", "#903880", "#ff8351", "#511f6b", "#1a1145", "#ffe190"],
  period_warm: ["#482c30", "#c67a51", "#f4ce86", "#663d37", "#2e2526", "#ffe6af"],
  cinematic_vertical_plaque: ["#0e1116", "#2a2f36", "#9a825b", "#161a20", "#080a0d", "#f0cf82"],
  sweet_romance: ["#3a1b34", "#a94e7a", "#f8b4c8", "#4d2342", "#261022", "#ffe6f0"],
  luxury_gold: ["#0b0a09", "#2c2419", "#8c6d36", "#16120e", "#090705", "#f0cf7b"],
  xianxia_jade: ["#0d272c", "#2d6d6e", "#a9dfd5", "#12383c", "#081f22", "#e8fff8"],
  folk_occult: ["#07110d", "#1b2e26", "#58685c", "#0d1b15", "#050b08", "#dc3b2f"],
  scifi_hud: ["#030b18", "#0b2e4d", "#1e6e8c", "#071f36", "#030d1c", "#5be6ff"],
  wasteland_grit: ["#23160f", "#7d3d1e", "#d98b43", "#382115", "#170e09", "#ffb35c"],
  variety_pop: ["#31174f", "#c9465b", "#ffcb57", "#482068", "#1e0d33", "#fff49c"],
  cinema_minimal: ["#12161c", "#3a4552", "#9aa6b5", "#1f2630", "#0d1015", "#e8eef5"],
};

const sceneCenters: Record<ScenePackCode, number> = {
  gufeng_ink: 616,
  modern_urban: 552,
  suspense_noir: 540,
  anime_cyber: 581,
  period_warm: 198,
  cinematic_vertical_plaque: 520,
  sweet_romance: 410,
  luxury_gold: 500,
  xianxia_jade: 480,
  folk_occult: 530,
  scifi_hud: 540,
  wasteland_grit: 420,
  variety_pop: 560,
  cinema_minimal: 575,
};

// 仅用于样式库的矢量布景，不写入工程。预览中的标题、文字和装饰由本地导出引擎绘制。
export const Scene = memo(function Scene({ code, small = false, ratio = 16 / 9 }: { code: ScenePackCode; small?: boolean; ratio?: number }) {
  const uid = "sky" + useId().replace(/[^a-z0-9]/gi, "");
  const [top, mid, low, far, near, sun] = colors[code];
  const ink = code === "gufeng_ink";
  const warm = code === "period_warm";
  const cyber = code === "anime_cyber";
  const noir = code === "suspense_noir";
  const plaque = code === "cinematic_vertical_plaque";
  const romance = code === "sweet_romance";
  const luxury = code === "luxury_gold";
  const jade = code === "xianxia_jade";
  const occult = code === "folk_occult";
  const scifi = code === "scifi_hud";
  const waste = code === "wasteland_grit";
  const pop = code === "variety_pop";
  const minimal = code === "cinema_minimal";
  const ref = (suffix: string) => "url(#" + uid + suffix + ")";
  const sx = warm ? 216 : ink ? 586 : plaque ? 400 : romance ? 610 : jade ? 245 : waste ? 265 : scifi ? 570 : minimal ? 270 : 614;
  const sy = warm ? 207 : cyber ? 220 : plaque ? 128 : romance ? 165 : jade ? 130 : waste ? 235 : scifi ? 175 : minimal ? 165 : 117;
  const viewWidth = 450 * ratio;
  const center = sceneCenters[code] ?? 400;
  const left = Math.max(0, Math.min(800 - viewWidth, center - viewWidth / 2));
  const showDefaultOrb = !noir && !luxury && !occult && !pop;
  return <svg className="hs-scene" viewBox={[left, 0, viewWidth, 450].join(" ")} preserveAspectRatio="xMidYMid slice" aria-hidden="true">
    <defs>
      <linearGradient id={uid + "sky"} x2="0" y2="1">
        <stop stopColor={top} /><stop offset=".39" stopColor={mid} /><stop offset=".65" stopColor={low} /><stop offset="1" stopColor={far} />
      </linearGradient>
      <radialGradient id={uid + "haze"}>
        <stop stopColor={sun} stopOpacity={occult ? ".34" : ".43"} /><stop offset="1" stopColor={sun} stopOpacity="0" />
      </radialGradient>
      <linearGradient id={uid + "ridge"} x2="0" y2="1">
        <stop stopColor={far}/><stop offset="1" stopColor={mid} stopOpacity=".4"/>
      </linearGradient>
      <linearGradient id={uid + "beam"} x2="0" y2="1">
        <stop stopColor={sun} stopOpacity=".28"/><stop offset="1" stopColor={sun} stopOpacity="0"/>
      </linearGradient>
      <pattern id={uid + "windows"} width="11" height="17" patternUnits="userSpaceOnUse">
        <path d="M1 1h3v3H1zM6 7h4v2H6z" fill={sun} opacity=".5" />
      </pattern>
      <linearGradient id={uid + "veil"} x2="0" y2="1">
        <stop stopColor="#050812" stopOpacity=".12"/><stop offset=".46" stopColor="#050812" stopOpacity=".19"/>
        <stop offset="1" stopColor="#050812" stopOpacity=".66"/>
      </linearGradient>
      {!small && <filter id={uid + "grain"}><feTurbulence type="fractalNoise" baseFrequency=".74" numOctaves="2" stitchTiles="stitch" /></filter>}
    </defs>
    <rect width="800" height="450" fill={ref("sky")} />
    {showDefaultOrb && <>
      <circle cx={sx} cy={sy} r={waste ? 260 : 243} fill={ref("haze")} />
      <circle cx={sx} cy={sy} r={cyber ? 138 : waste ? 88 : scifi ? 68 : ink ? 43 : plaque ? 54 : warm ? 62 : romance ? 48 : jade ? 42 : minimal ? 34 : 29} fill={sun} opacity={scifi ? ".28" : ".93"}/>
    </>}
    {cyber && Array.from({ length: 10 }, (_, i) =>
      <rect key={i} x="462" y={191 + i * 16} width="315" height={1 + i * 1.3} fill={mid} />)}
    {plaque ? <>
      <path d="M0 320 Q210 245 410 292 T800 280 V450 H0Z" fill={far} opacity=".62" />
      <path d="M0 345 Q240 285 450 318 T800 302 V450 H0Z" fill={near} opacity=".82" />
      <path d="M0 330 Q260 296 520 322 T800 314 Q520 332 280 346 T0 364Z" fill={low} opacity=".18" />
      <g fill={near}>
        <path d="M180 265 Q300 242 400 185 Q500 242 620 265 L592 278 H208Z" />
        <path d="M214 278 H586 V318 H214Z" />
        <path d="M135 322 Q290 298 400 272 Q510 298 665 322 L642 338 H158Z" />
        <path d="M170 338 H630 V450 H170Z" />
        <rect x="330" y="366" width="140" height="84" fill={far} opacity=".7" />
        {[218, 272, 326, 474, 528, 582].map((x) => <rect key={x} x={x} y="338" width="9" height="112" fill={low} opacity=".35" />)}
        <rect x="200" y="256" width="400" height="2" fill={low} opacity=".55" />
        <rect x="150" y="316" width="500" height="2.5" fill={low} opacity=".6" />
        {[220, 580].map((lx) => <g key={lx}>
          <circle cx={lx} cy="304" r="32" fill={ref("haze")} opacity=".85" />
          <line x1={lx} y1="274" x2={lx} y2="290" stroke={low} strokeWidth="2" />
          <rect x={lx - 9} y="290" width="18" height="24" rx="7" fill={sun} opacity=".92" />
          <line x1={lx} y1="314" x2={lx} y2="332" stroke="#c43d2b" strokeWidth="2.5" />
        </g>)}
      </g>
    </> : romance ? <>
      <path d="M0 302 Q200 264 400 292 T800 274 V450 H0Z" fill={far} opacity=".5" />
      <rect x="0" y="346" width="800" height="104" fill={far} opacity=".8" />
      <g fill={near}>
        <path d="M0 364 Q220 356 410 278 Q600 356 800 364 V392 Q600 384 410 318 Q220 384 0 392Z" />
        <path d="M350 380 A60 44 0 0 1 470 380 V450 H350Z" fill={far} opacity=".9" />
        <path d="M0 342 H800" stroke={low} strokeWidth="1.5" opacity=".35" />
      </g>
      <path d="M510 368 Q610 374 710 368 Q630 392 530 396Z" fill={sun} opacity=".22" />
      <g fill={near}>
        <path d="M0 0 H68 L90 78 L185 112 L138 148 L72 135 L32 240 L0 260Z" />
        <path d="M800 0 H720 L692 86 L612 128 L668 158 L734 124 L768 225 L800 245Z" />
        {Array.from({ length: 28 }, (_, i) => (
          <circle key={i} cx={i < 14 ? 22 + (i * 23) % 210 : 570 + ((i - 14) * 23) % 215}
            cy={18 + (i * 37) % 135} r={11 + (i % 4) * 5} fill={i % 3 === 0 ? low : mid} opacity=".62" />
        ))}
      </g>
      {Array.from({ length: 22 }, (_, i) => (
        <ellipse key={i} cx={(i * 61 + 48) % 760} cy={(i * 43 + 70) % 360}
          rx={4 + (i % 3) * 1.5} ry={2.2} fill={sun} opacity={0.35 + (i % 4) * 0.14}
          transform={"rotate(" + ((i * 37) % 180) + " " + ((i * 61 + 48) % 760) + " " + ((i * 43 + 70) % 360) + ")"} />
      ))}
    </> : luxury ? <>
      <circle cx="400" cy="240" r="320" fill={ref("haze")} opacity=".45" />
      <g stroke={low} opacity=".34" strokeWidth="1.4">
        {Array.from({ length: 17 }, (_, i) => {
          const ang = (-160 + i * 20) * Math.PI / 180;
          return <line key={i} x1="400" y1="360" x2={400 + Math.cos(ang) * 440} y2={360 + Math.sin(ang) * 340} />;
        })}
      </g>
      <g fill={near} stroke={low} strokeWidth="1">
        <rect x="64" y="210" width="90" height="240" />
        <rect x="172" y="156" width="110" height="294" />
        <rect x="308" y="102" width="184" height="348" />
        <rect x="348" y="64" width="104" height="38" />
        <line x1="400" y1="18" x2="400" y2="64" stroke={sun} strokeWidth="2.5" />
        <rect x="518" y="168" width="110" height="282" />
        <rect x="646" y="220" width="92" height="230" />
      </g>
      {Array.from({ length: 12 }, (_, i) => (
        <g key={i} fill={sun} opacity={0.18 + (i % 3) * 0.14}>
          <rect x="328" y={128 + i * 22} width="144" height="3" />
          <rect x="190" y={182 + i * 22} width="74" height="2.5" />
          <rect x="536" y={194 + i * 22} width="74" height="2.5" />
        </g>
      ))}
      <polygon points="400,118 412,130 400,142 388,130" fill={sun} opacity=".82" />
      <rect x="0" y="392" width="800" height="58" fill={near} />
      <line x1="0" y1="392" x2="800" y2="392" stroke={sun} strokeWidth="1.2" opacity=".48" />
    </> : jade ? <>
      <path d="M0 326 Q120 140 205 268 Q310 112 390 250 Q500 95 612 248 Q708 162 800 310 V450 H0Z" fill={far} opacity=".58" />
      <path d="M0 364 Q90 220 180 316 Q290 198 372 326 Q490 145 595 294 Q685 208 800 338 V450 H0Z" fill={mid} opacity=".45" />
      <path d="M460 450 L515 210 L560 150 L608 202 L652 290 L710 450Z" fill={near} />
      <path d="M556 172 L566 172 L578 395 L546 395Z" fill={sun} opacity=".34" />
      <path d="M560 172 L564 172 L570 390 L554 390Z" fill={low} opacity=".58" />
      <path d="M120 450 L185 256 L224 220 L256 268 L302 450Z" fill={near} opacity=".88" />
      {[296, 336, 378].map((cy, i) => (
        <path key={cy} d={"M-20 " + cy + " Q160 " + (cy - 26 + i * 5) + " 340 " + (cy + 4) + " T820 " + (cy - 12) + " V450 H-20Z"}
          fill={i === 2 ? sun : low} opacity={i === 2 ? ".16" : ".24"} />
      ))}
      {Array.from({ length: 4 }, (_, i) => (
        <path key={i} d="M-9 -3 Q-3 -4 0 2 Q3 -4 9 -3 Q3 -2 0 4 Q-3 -2 -9 -3"
          transform={"translate(" + (335 + i * 32) + " " + (115 + (i % 2) * 18) + ") scale(" + (0.72 + i * 0.08) + ")"} fill={sun} opacity=".68" />
      ))}
    </> : occult ? <>
      <circle cx="576" cy="212" r="196" fill={ref("haze")} />
      <path d="M0 326 Q210 286 430 318 T800 296 V450 H0Z" fill={far} opacity=".68" />
      {[56, 86, 122, 688, 728, 758].map((bx, i) => (
        <g key={bx} stroke={near} strokeWidth={4 + (i % 3) * 1.5} opacity=".85">
          <line x1={bx} y1="0" x2={bx + (i % 2 === 0 ? 12 : -14)} y2="450" />
        </g>
      ))}
      <g fill={near}>
        <path d="M220 296 Q340 274 422 222 Q504 274 636 296 L610 314 H246Z" />
        <path d="M276 314 H580 V450 H276Z" />
        <path d="M388 346 H468 V450 H388Z" fill={far} opacity=".55" />
      </g>
      <g>
        <line x1="576" y1="150" x2="576" y2="184" stroke={near} strokeWidth="2.5" />
        <ellipse cx="576" cy="212" rx="22" ry="28" fill={sun} opacity=".92" />
        <line x1="556" y1="204" x2="596" y2="204" stroke="#470d0a" strokeWidth="1.5" opacity=".55" />
        <line x1="556" y1="220" x2="596" y2="220" stroke="#470d0a" strokeWidth="1.5" opacity=".55" />
        <rect x="565" y="182" width="22" height="6" fill={near} />
        <rect x="565" y="238" width="22" height="6" fill={near} />
        <line x1="576" y1="244" x2="576" y2="278" stroke={sun} strokeWidth="3" />
      </g>
      <path d="M0 368 Q260 330 520 360 T800 340 V450 H0Z" fill={near} opacity=".62" />
      {Array.from({ length: 16 }, (_, i) => (
        <circle key={i} cx={(i * 53 + 90) % 720} cy={(i * 71 + 40) % 340} r={1.8 + (i % 2)} fill={sun} opacity=".4" />
      ))}
    </> : scifi ? <>
      {Array.from({ length: 28 }, (_, i) => (
        <circle key={i} cx={(i * 97 + 41) % 780} cy={(i * 61 + 29) % 270} r={i % 4 === 0 ? 1.8 : 1.0} fill={sun} opacity={0.28 + (i % 4) * 0.14} />
      ))}
      <g stroke={sun} opacity=".18" strokeWidth="1">
        {Array.from({ length: 9 }, (_, i) => <line key={i} x1={80 + i * 80} y1="312" x2={80 + i * 80} y2="450" />)}
        {[332, 362, 396, 434].map((gy) => <line key={gy} x1="0" y1={gy} x2="800" y2={gy} />)}
      </g>
      <ellipse cx="570" cy="175" rx="188" ry="44" fill="none" stroke={sun} strokeWidth="2.2" opacity=".56" transform="rotate(-16 570 175)" />
      <ellipse cx="570" cy="175" rx="236" ry="58" fill="none" stroke={low} strokeWidth="1" opacity=".35" transform="rotate(-16 570 175)" />
      <polygon points="410,330 480,0 660,0 730,330" fill={ref("beam")} opacity=".45" />
      <g stroke={sun} strokeWidth="1.5" opacity=".55" fill="none">
        <path d="M120 110 H96 V134 M120 290 H96 V266 M680 110 H704 V134 M680 290 H704 V266" />
        <line x1="0" y1="312" x2="800" y2="312" strokeWidth="1.2" opacity=".4" />
      </g>
      <path d="M0 326 L180 302 L340 318 L520 286 L680 310 L800 296 V450 H0Z" fill={near} />
    </> : waste ? <>
      <path d="M0 318 Q190 250 380 292 T800 264 V450 H0Z" fill={far} opacity=".78" />
      <path d="M590 298 Q560 220 512 152 Q478 96 420 50 L495 40 Q550 110 598 188 Q620 245 628 298Z" fill={near} opacity=".42" />
      <g fill={near}>
        <path d="M500 450 V236 L532 222 L548 252 L572 246 L592 276 L626 266 L640 450Z" />
        <path d="M110 450 V290 L146 276 L160 306 L192 314 L210 450Z" />
        <rect x="526" y="204" width="3" height="36" />
        <rect x="546" y="216" width="2.5" height="34" />
      </g>
      <path d="M0 356 Q220 300 440 348 T800 324 V450 H0Z" fill={near} opacity=".94" />
      {Array.from({ length: 24 }, (_, i) => (
        <rect key={i} x={(i * 47 + 60) % 760} y={(i * 39 + 110) % 340}
          width={3 + (i % 3)} height={1.8} fill={sun} opacity={0.4 + (i % 3) * 0.2}
          transform={"rotate(-22 " + ((i * 47 + 60) % 760) + " " + ((i * 39 + 110) % 340) + ")"} />
      ))}
    </> : pop ? <>
      <circle cx="560" cy="240" r="220" fill={ref("haze")} opacity=".52" />
      <g fill={sun} opacity=".22">
        <path d="M60 280 Q110 218 190 242 Q250 185 330 236 Q385 222 420 280Z" />
        <path d="M460 300 Q520 240 600 264 Q670 220 755 280 V320 H460Z" />
      </g>
      <g stroke={near} fill="none" opacity=".9">
        <circle cx="590" cy="248" r="108" strokeWidth="6" />
        <circle cx="590" cy="248" r="88" strokeWidth="2" stroke={sun} opacity=".6" />
        {Array.from({ length: 12 }, (_, i) => {
          const ang = i * Math.PI / 6;
          const cx = 590 + Math.cos(ang) * 108;
          const cy = 248 + Math.sin(ang) * 108;
          return <g key={i}>
            <line x1="590" y1="248" x2={cx} y2={cy} strokeWidth="2" />
            <circle cx={cx} cy={cy} r="7" fill={i % 2 ? sun : "#ff5c39"} stroke="none" />
          </g>;
        })}
        <path d="M532 418 L590 248 L648 418" strokeWidth="9" />
      </g>
      {[[165, 118, 18], [268, 86, 11], [430, 112, 14], [696, 98, 16]].map(([sx0, sy0, r0], i) => (
        <path key={i} d={"M" + (sx0 - r0) + " " + sy0 + " L" + (sx0 - 3) + " " + (sy0 - 3) + " L" + sx0 + " " + (sy0 - r0) + " L" + (sx0 + 3) + " " + (sy0 - 3) + " L" + (sx0 + r0) + " " + sy0 + " L" + (sx0 + 3) + " " + (sy0 + 3) + " L" + sx0 + " " + (sy0 + r0) + " L" + (sx0 - 3) + " " + (sy0 + 3) + "Z"}
          fill={i % 2 ? "#ffd43b" : "#fffdf2"} opacity=".88" />
      ))}
      <path d="M0 374 Q220 330 480 368 T800 342 V450 H0Z" fill={near} />
    </> : minimal ? <>
      <rect x="0" y="316" width="800" height="134" fill={far} opacity=".88" />
      <line x1="0" y1="316" x2="800" y2="316" stroke={low} strokeWidth="1" opacity=".42" />
      {Array.from({ length: 7 }, (_, i) => (
        <line key={i} x1={90 + i * 24} y1={336 + i * 14} x2={340 - i * 18} y2={336 + i * 14} stroke={sun} strokeWidth="1" opacity={0.18 - i * 0.02} />
      ))}
      <polygon points="622,190 220,136 220,248" fill={ref("beam")} opacity=".36" />
      <polygon points="626,190 800,162 800,218" fill={ref("beam")} opacity=".18" />
      <path d="M490 360 Q575 300 660 308 L800 322 V450 H490Z" fill={near} />
      <g fill={near}>
        <polygon points="610,312 618,196 632,196 640,312" />
        <rect x="615" y="182" width="20" height="14" fill={sun} opacity=".72" />
        <polygon points="612,182 625,168 638,182" />
      </g>
    </> : (ink || warm) ? <>
      {Array.from({ length: 4 }, (_, i) => {
        const path = Array.from({ length: 201 }, (_, j) => {
          const x = j * 4;
          const y = 224 + i * 48 - Math.abs(x - 420) * .15 + Math.sin(j / 11 + i * 7) * 24 +
            Math.sin(j / 21 + i * 5) * 29 + Math.sin(j / 4.2 + 3 * i) * 9 + Math.sin(j / 1.8) * 4 + Math.cos(j * 11) * 2.1;
          return "L" + x + " " + y.toFixed(1);
        }).join("");
        return <path key={i} d={"M0 450" + path + "L800 450Z"} fill={i < 3 ? ref("ridge") : near} opacity={.47 + .17 * i} />;
      })}
      <path d="M0 308 Q260 246 408 296 T800 289 Q533 294 417 315 T0 349Z" fill={low} opacity=".13"/>
      {ink ? <>
        <g fill={near} transform="translate(686 212)">
          {[0, 1, 2, 3].map((i) => <g key={i} transform={"translate(0 " + i * 21 + ") scale(" + (.78 + i * .12) + ")"}>
            <path d="M-40 6 Q-18 5 0 -10 Q18 5 40 6 L31 10 L-31 10Z M-19 10H19V34H-19Z"/>
            <path d="M-12 13h3v6h-3zM-5 13h3v6h-3zM6 13h3v6H6z" fill={sun} opacity=".65"/>
          </g>)}
          <path d="M-2 -5L0 -28L2 -5ZM-39 77H39V158H-39Z"/>
        </g>
        {Array.from({ length: 58 }, (_, i) => {
          const x = i * 15;
          const size = 4 + Math.abs(Math.cos(i * 15)) * 21;
          const y = 387 - Math.abs(400 - x) * .23 + 42 * Math.sin(i * .17);
          return <path key={i} d={"M" + x + " " + y + "l-" + size + " " + size * 3 + "h" + size * 2 + "Z"} fill={near}/>;
        })}
        <g fill={near}><path d="M0 0H31L42 110L31 183L60 367L46 450H0Z"/>
          <path d="M18 31L144 78L220 65L326 86L223 71L149 89L209 151L129 89L17 62Z"/>
          {Array.from({ length: 68 }, (_, i) => <ellipse key={i} cx={i * 4} cy={35 + Math.sin(i * .46) * 12 + Math.sin(i * 3.71) * 20 + i * .54}
            rx={10 + (i % 5) * 3} ry={6 + (i % 4) * 2} opacity=".86"/>)}
        </g>
      </> : <g stroke={near} fill="none">
        <path d="M0 40Q321 197 657 107T900 72M0 51Q340 242 657 123L810 91" strokeWidth="2"/>
        <path d="M657 87L647 420M619 109L689 105M627 125L680 121" strokeWidth="7"/>
        <path d="M-10 376L104 299L212 371V460H0Z M550 403L730 278L815 334V455H550Z" fill={near}/>
        <path d="M85 376h25v36H85ZM732 352h34v40h-34Z" fill={sun}/>
      </g>}
      {Array.from({ length: 6 }, (_, i) => <path key={i} d="M-10 -4 Q-3 -5 0 2 Q4 -6 10 -4 Q4 -4 0 5Q-5 -3 -10 -4"
        transform={"translate(" + (316 + i * 25) + " " + (97 + Math.sin(i * 4) * 16 - i * 5) + ") scale(" + (.5 + i * .08) + ")"} fill={near}/>)}
    </> : <>
      {[0, 1, 2].map((row) => <g key={row} fill={row === 2 ? near : far} opacity={.44 + .28 * row}>
        {Array.from({ length: 24 }, (_, i) => {
          const w = 18 + (i * 13 + row * 8) % 33;
          const y = 310 - Math.pow(Math.cos(i * 1.69 + row * 2), 2) * (Math.abs(i - 12) * 14 + 41) + 32 * row;
          return <g key={i} transform={"translate(" + (i * 36 - 12 * row) + " " + y + ")"}>
            <path d={"M0 450V0H" + w + "V450Z"} />
            <rect width={w - 4} x="2" y="4" height="184" fill={ref("windows")} opacity={i % 2 ? .5 : .9} />
            {i % 4 === 1 && <path d="M3 0V-12H12V-27H14V-12H20V0Z"/>}
          </g>;
        })}
      </g>)}
      {noir ? <>
        <path d="M0 450V353L350 300H448L800 353V450Z" fill="#0b151a"/>
        <path d="M190 450L380 304L250 450ZM650 450L471 309L620 450Z" fill={sun} opacity=".45"/>
        <path d="M661 326V85H584" fill="none" stroke={near} strokeWidth="7" />
        <path d="M572 89H608L684 332H458Z" fill={sun} opacity=".14"/>
        <path d="M569 88H602" stroke={sun} strokeWidth="7"/>
        {Array.from({ length: 145 }, (_, i) => <path key={i} d={"M" + (i * 37 % 835) + " " + (i * 173 % 450) + "l-7 21"} stroke="#ecf8ff" opacity=".13"/>)}
      </> : <path d="M0 395Q325 311 800 361L800 450H0Z" fill={near}/>}
      {cyber && <g transform="skewX(-33)">
        {Array.from({ length: 10 }, (_, i) => <rect key={i} x={i * 31 + 32} y={-120 + i * 29} width={i % 3 ? 6 : 18} height="570" opacity=".75" fill={i % 2 ? "#ff4867" : "#ffdb70"}/>)}
      </g>}
    </>}
    <rect width="800" height="450" fill={ref("veil")} />
    {!small && <rect width="800" height="450" filter={ref("grain")} opacity=".09" />}
  </svg>;
});
