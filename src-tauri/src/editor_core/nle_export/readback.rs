//! 从实际写出的文件重建引用和时间关系，不用标签数量或字符串命中代替核对。
use super::*;
use quick_xml::events::Event;
use std::collections::BTreeSet;
fn ensure(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(bad("交换工程回读与封存时间线不一致"))
    }
}
#[derive(Default)]
struct Element {
    name: String,
    attrs: BTreeMap<String, String>,
    text: String,
    children: Vec<Element>,
}
impl Element {
    fn attr(&self, k: &str) -> Result<&str> {
        self.attrs
            .get(k)
            .map(String::as_str)
            .ok_or_else(ws::conflict)
    }
    fn all<'a>(&'a self, k: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |v| v.name == k)
    }
    fn one(&self, k: &str) -> Result<&Element> {
        let mut entries = self.children.iter().filter(|v| v.name == k);
        let v = entries.next().ok_or_else(ws::conflict)?;
        ensure(entries.next().is_none())?;
        Ok(v)
    }
    fn n(&self, k: &str) -> Result<u64> {
        self.one(k)?.text.parse().map_err(|_| ws::conflict())
    }
    fn rate(&self, r: Rate) -> Result<()> {
        let v = self.one("rate")?;
        ensure(
            v.n("timebase")? == r.fps().round() as u64
                && v.one("ntsc")?.text == if r.1 == 1001 { "TRUE" } else { "FALSE" },
        )
    }
    fn sec(&self, key: &str, frames: u64, rate: Rate) -> Result<()> {
        let s = self.attr(key)?.strip_suffix('s').ok_or_else(ws::conflict)?;
        let (a, b) = s.split_once('/').unwrap_or((s, "1"));
        let a = a.parse::<u64>().map_err(|_| ws::conflict())?;
        let b = b.parse::<u64>().map_err(|_| ws::conflict())?;
        ensure(b > 0 && a as u128 * rate.0 as u128 == frames as u128 * rate.1 as u128 * b as u128)
    }
}
fn unescape(s: &str) -> Result<String> {
    quick_xml::escape::unescape(s)
        .map(|s| s.into_owned())
        .map_err(|_| ws::conflict())
}
fn xml(text: &str) -> Result<Element> {
    let mut r = quick_xml::Reader::from_str(text);
    r.config_mut().expand_empty_elements = true;
    let mut stack = vec![Element::default()];
    loop {
        match r.read_event().map_err(|_| ws::conflict())? {
            Event::Start(e) => {
                ensure(stack.len() < 32)?;
                let mut node = Element {
                    name: e.name().0.to_owned(),
                    ..Default::default()
                };
                for attr in e.attributes() {
                    let a = attr.map_err(|_| ws::conflict())?;
                    ensure(
                        node.attrs
                            .insert(a.key.0.into(), unescape(&a.value)?)
                            .is_none(),
                    )?;
                }
                stack.push(node);
            }
            Event::End(_) => {
                let v = stack.pop().ok_or_else(ws::conflict)?;
                stack.last_mut().ok_or_else(ws::conflict)?.children.push(v)
            }
            Event::Text(x) => stack
                .last_mut()
                .ok_or_else(ws::conflict)?
                .text
                .push_str(&x.into_inner()),
            Event::GeneralRef(x) => stack
                .last_mut()
                .ok_or_else(ws::conflict)?
                .text
                .push_str(&unescape(&format!("&{};", x.into_inner()))?),
            Event::Eof => break,
            Event::Decl(_) | Event::DocType(_) => {}
            _ => return Err(ws::conflict()),
        }
    }
    ensure(stack.len() == 1 && stack[0].children.len() == 1 && stack[0].text.trim().is_empty())?;
    stack[0].children.pop().ok_or_else(ws::conflict)
}
fn media_path(a: &Asset) -> Result<String> {
    url::Url::from_file_path(&a.path)
        .map(|v| v.to_string())
        .map_err(|_| ws::conflict())
}
fn fcpxml(root: &Element, version: &str, t: &Timeline) -> Result<()> {
    ensure(root.name == "fcpxml" && root.attr("version")? == version)?;
    let res = root.one("resources")?;
    let seq = root
        .one("library")?
        .one("event")?
        .one("project")?
        .one("sequence")?;
    seq.sec("tcStart", t.start, t.rate)?;
    seq.sec("duration", t.end, t.rate)?;
    let story = res.one("media")?;
    let reference = seq.one("spine")?.one("ref-clip")?;
    ensure(story.attr("id")? == reference.attr("ref")? && seq.attr("format")? == "r0")?;
    reference.sec("offset", t.start, t.rate)?;
    let primary = story.one("sequence")?;
    primary.sec("duration", t.end, t.rate)?;
    let main = primary.one("spine")?;
    let format = res
        .all("format")
        .find(|v| v.attr("id").ok() == Some("r0"))
        .ok_or_else(ws::conflict)?;
    format.sec("frameDuration", 1, t.rate)?;
    ensure(res.all("asset").count() == t.assets.len())?;
    for (i, (asset, actual)) in t.assets.iter().zip(res.all("asset")).enumerate() {
        ensure(
            actual.attr("id")? == format!("a{i}")
                && actual.one("media-rep")?.attr("src")? == media_path(asset)?,
        )?;
        if asset.channels > 0 {
            ensure(actual.attr("audioChannels")? == asset.channels.to_string())?
        }
    }
    let mut connected = reference.all("asset-clip");
    let mut spine = main.children.iter();
    let mut cursor = 0;
    let mut lane = 0i32;
    let mut audio = 0i32;
    for (name, parts) in formats::tracks(t) {
        let pos = if name == "V1" {
            0
        } else if name.starts_with('A') {
            audio -= 1;
            audio
        } else {
            lane += 1;
            lane
        };
        for (_, c) in parts {
            let v = if pos == 0 {
                if cursor < c.start {
                    let gap = spine.next().ok_or_else(ws::conflict)?;
                    ensure(gap.name == "gap")?;
                    gap.sec("offset", cursor, t.rate)?;
                    gap.sec("duration", c.start - cursor, t.rate)?
                }
                cursor = c.end;
                spine.next().ok_or_else(ws::conflict)?
            } else {
                let v = connected.next().ok_or_else(ws::conflict)?;
                ensure(v.attr("lane")? == pos.to_string())?;
                v
            };
            ensure(
                v.name == "asset-clip"
                    && v.attr("ref")? == format!("a{}", c.asset)
                    && v.attr("srcEnable")? == if pos < 0 { "audio" } else { "video" },
            )?;
            v.sec("offset", c.start, t.rate)?;
            v.sec("duration", c.len(), t.rate)?;
            if c.speed == 1. {
                v.sec("start", c.source_ms, Rate(1000, 1))?;
                ensure(v.all("timeMap").next().is_none())?
            } else {
                let pts = v.one("timeMap")?.all("timept").collect::<Vec<_>>();
                ensure(pts.len() == 2)?;
                pts[0].sec("time", 0, t.rate)?;
                pts[0].sec("value", c.source_ms, Rate(1000, 1))?;
                pts[1].sec("time", c.len(), t.rate)?;
                pts[1].sec(
                    "value",
                    c.source_end_ms.min(t.assets[c.asset].ms),
                    Rate(1000, 1),
                )?;
            }
            if pos < 0 {
                ensure(
                    v.one("adjust-volume")?.attr("amount")?
                        == format!("{:.4}dB", 20. * c.volume.log10()),
                )?
            }
        }
    }
    ensure(connected.next().is_none() && spine.next().is_none() && cursor == t.end)?;
    ensure(reference.all("marker").count() == t.markers.len())?;
    for (node, (at, label)) in reference.all("marker").zip(&t.markers) {
        node.sec("start", *at, t.rate)?;
        ensure(node.attr("value")? == label)?
    }
    Ok(())
}
fn premiere(root: &Element, t: &Timeline) -> Result<()> {
    ensure(root.name == "xmeml" && root.attr("version")? == "5")?;
    let seq = root.one("sequence")?;
    seq.rate(t.rate)?;
    ensure(seq.n("duration")? == t.end && seq.one("timecode")?.n("frame")? == t.start)?;
    let media = seq.one("media")?;
    let audio = media.one("audio")?;
    ensure(
        audio.n("channelcount")? == 2
            && audio.one("layout")?.text == "stereo"
            && audio.all("numOutputChannels").next().is_none(),
    )?;
    let mut files = BTreeSet::new();
    let mut expected = BTreeMap::new();
    let mut groups: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (i, c) in t.parts.iter().enumerate() {
        let channels = formats::channel_count(t, c);
        for ch in 1..=channels {
            let id = if ch == 1 {
                format!("clip-{i}")
            } else {
                format!("clip-{i}-ch{ch}")
            };
            let group = c
                .pair
                .as_ref()
                .map(|v| format!("av:{v}"))
                .or_else(|| (channels > 1).then(|| format!("audio:{i}")));
            if let Some(group) = &group {
                groups.entry(group.clone()).or_default().insert(id.clone());
            }
            expected.insert(id, (c, ch, group));
        }
    }
    for typ in ["video", "audio"] {
        let mut seen_tracks = BTreeSet::new();
        for track in media.one(typ)?.all("track") {
            let mut last = 0;
            let mut lane = None;
            for v in track.all("clipitem") {
                let (c, ch, group) = expected.remove(v.attr("id")?).ok_or_else(ws::conflict)?;
                let source = v.one("sourcetrack")?;
                ensure(
                    c.track.starts_with(if typ == "video" { 'V' } else { 'A' })
                        && source.one("mediatype")?.text == typ
                        && source.n("trackindex")? == ch,
                )?;
                let a = &t.assets[c.asset];
                let channels = formats::channel_count(t, c);
                let current = (&c.track, channels, ch);
                if let Some(prev) = lane {
                    ensure(prev == current)?
                } else {
                    ensure(seen_tracks.insert(current))?;
                    lane = Some(current)
                }
                if channels == 2 {
                    ensure(track.n("outputchannelindex")? == ch)?
                }
                v.rate(a.rate)?;
                ensure(last <= c.start && v.n("start")? == c.start && v.n("end")? == c.end)?;
                last = c.end;
                let first = a.frame_at(c.source_ms);
                let end = a
                    .frame_at(c.source_end_ms)
                    .max(first + 1)
                    .min(a.frame_at(a.ms));
                ensure(v.n("in")? == first && v.n("out")? == end && first < end)?;
                if c.speed != 1. {
                    let speed = v
                        .one("filter")?
                        .one("effect")?
                        .one("parameter")?
                        .one("value")?
                        .text
                        .parse::<f64>()
                        .map_err(|_| ws::conflict())?;
                    ensure((speed - c.speed * 100.).abs() < 0.00001)?;
                }
                let file = v.one("file")?;
                ensure(file.attr("id")? == format!("file-{}", c.asset))?;
                if files.insert(c.asset) {
                    ensure(file.one("pathurl")?.text == media_path(a)?)?;
                    file.rate(a.rate)?;
                    ensure(file.n("duration")? == a.frame_at(a.ms))?;
                    let streams = file.one("media")?;
                    if a.channels > 0 {
                        let audio = streams.one("audio")?;
                        ensure(
                            audio.n("channelcount")? == a.channels
                                && audio.all("numOutputChannels").next().is_none(),
                        )?;
                    } else {
                        ensure(streams.all("audio").next().is_none())?;
                    }
                    if a.w > 0 {
                        let info = streams.one("video")?.one("samplecharacteristics")?;
                        info.rate(a.rate)?;
                        ensure(info.n("width")? == a.w as u64 && info.n("height")? == a.h as u64)?;
                    }
                } else {
                    ensure(file.children.is_empty())?
                }
                let links = v
                    .all("link")
                    .map(|l| l.one("linkclipref").map(|x| x.text.clone()))
                    .collect::<Result<BTreeSet<_>>>()?;
                ensure(
                    links.len() == v.all("link").count()
                        && match group {
                            Some(k) => groups.get(&k) == Some(&links),
                            None => links.is_empty(),
                        },
                )?;
            }
        }
    }
    ensure(
        expected.is_empty()
            && files.len() == t.assets.len()
            && seq.all("marker").count() == t.markers.len(),
    )?;
    for (node, (at, label)) in seq.all("marker").zip(&t.markers) {
        ensure(node.n("in")? == *at && node.one("name")?.text == *label)?
    }
    Ok(())
}
fn time(v: &Value, n: f64, r: Rate) -> Result<()> {
    ensure(
        v["OTIO_SCHEMA"] == "RationalTime.1"
            && v["rate"] == r.fps()
            && (v["value"].as_f64().ok_or_else(ws::conflict)? - n).abs() < 0.00001,
    )
}
fn otio(doc: &Value, t: &Timeline) -> Result<()> {
    ensure(doc["OTIO_SCHEMA"] == "Timeline.1" && doc["tracks"]["OTIO_SCHEMA"] == "Stack.1")?;
    time(&doc["global_start_time"], t.start as f64, t.rate)?;
    let rows = doc["tracks"]["children"]
        .as_array()
        .ok_or_else(ws::conflict)?;
    let tracks = formats::tracks(t);
    ensure(rows.len() == tracks.len())?;
    for (row, (name, parts)) in rows.iter().zip(tracks) {
        ensure(
            row["name"] == name
                && row["kind"]
                    == if name.starts_with('A') {
                        "Audio"
                    } else {
                        "Video"
                    },
        )?;
        let mut entries = row["children"].as_array().ok_or_else(ws::conflict)?.iter();
        let mut cursor = 0;
        let gap = |v: &Value, n: u64| {
            ensure(v["OTIO_SCHEMA"] == "Gap.1")?;
            time(&v["source_range"]["duration"], n as f64, t.rate)
        };
        for (_, c) in parts {
            if c.start > cursor {
                gap(entries.next().ok_or_else(ws::conflict)?, c.start - cursor)?
            }
            let clip = entries.next().ok_or_else(ws::conflict)?;
            let asset = &t.assets[c.asset];
            let m = &clip["media_references"]["DEFAULT_MEDIA"];
            ensure(
                clip["OTIO_SCHEMA"] == "Clip.2"
                    && clip["metadata"]["clip_id"] == c.id
                    && clip["active_media_reference_key"] == "DEFAULT_MEDIA"
                    && m["target_url"] == asset.path
                    && m["metadata"]["sha256"] == asset.sha256,
            )?;
            let range = &clip["source_range"];
            time(
                &range["start_time"],
                c.source_ms as f64 * asset.rate.fps() / 1000.,
                asset.rate,
            )?;
            time(
                &range["duration"],
                c.len() as f64 * asset.rate.fps() / t.rate.fps(),
                asset.rate,
            )?;
            let fx = clip["effects"].as_array().ok_or_else(ws::conflict)?;
            ensure(if c.speed == 1. {
                fx.is_empty()
            } else {
                fx.len() == 1
                    && fx[0]["OTIO_SCHEMA"] == "LinearTimeWarp.1"
                    && fx[0]["time_scalar"] == c.speed
            })?;
            cursor = c.end;
        }
        if cursor < t.end {
            gap(entries.next().ok_or_else(ws::conflict)?, t.end - cursor)?
        }
        ensure(entries.next().is_none())?;
    }
    let markers = doc["tracks"]["markers"]
        .as_array()
        .ok_or_else(ws::conflict)?;
    ensure(markers.len() == t.markers.len())?;
    for (v, (at, label)) in markers.iter().zip(&t.markers) {
        ensure(v["name"] == *label)?;
        time(&v["marked_range"]["start_time"], *at as f64, t.rate)?
    }
    Ok(())
}
pub(super) fn verify(text: &str, k: &str, version: &str, t: &Timeline) -> Result<()> {
    ensure(!t.parts.is_empty())?;
    match k {
        "otio" => otio(&serde_json::from_str(text).map_err(|_| ws::conflict())?, t),
        "fcpxml" => fcpxml(&xml(text)?, version, t),
        "premiere_xml" => premiere(&xml(text)?, t),
        _ => Err(ws::conflict()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn phase_five_rejects_wrong_reference_timing_pair_or_incomplete_xml() {
        let asset = |id| Asset {
            frame_pts_us: vec![],
            source_name: format!("{id}.mov"),
            path: if cfg!(windows) {
                format!("D:/media/{id}.mov")
            } else {
                format!("/media/{id}.mov")
            },
            sha256: format!("{id}"),
            relative: None,
            rate: Rate(25, 1),
            ms: 2000,
            w: 320,
            h: 180,
            channels: 2,
            color: Value::Null,
            alpha: false,
        };
        let a = Part {
            id: "one".into(),
            name: "<&>".into(),
            asset: 0,
            track: "V1".into(),
            start: 0,
            end: 25,
            source_ms: 0,
            source_end_ms: 1000,
            speed: 1.,
            volume: 0.,
            pair: Some("one".into()),
        };
        let audio = Part {
            track: "A1".into(),
            volume: 0.8,
            ..a.clone()
        };
        let second = Part {
            id: "next".into(),
            track: "V1".into(),
            asset: 1,
            start: 25,
            end: 50,
            pair: None,
            ..a.clone()
        };
        let t = Timeline {
            name: "test".into(),
            rate: Rate(25, 1),
            w: 320,
            h: 180,
            start: 0,
            end: 50,
            assets: vec![asset(1), asset(2)],
            parts: vec![a, audio, second],
            markers: vec![],
            prerendered: vec![],
            dropped: vec![],
            warnings: vec![],
            handles: vec![],
        };
        for (k, changes) in [
            ("otio", vec![("1.mov", "2.mov"), ("DEFAULT_MEDIA", "WRONG")]),
            (
                "fcpxml",
                vec![
                    ("ref=\"a0\"", "ref=\"a1\""),
                    ("offset=\"25/25s\"", "offset=\"26/25s\""),
                    ("</fcpxml>", ""),
                ],
            ),
            (
                "premiere_xml",
                vec![
                    ("<start>25", "<start>24"),
                    ("<trackindex>2", "<trackindex>1"),
                    ("<layout>stereo", "<layout>mono"),
                    (
                        "<channelcount>2</channelcount><layout>",
                        "<channelcount>1</channelcount><layout>",
                    ),
                    (
                        "<channelcount>2</channelcount></audio>",
                        "<channelcount>1</channelcount></audio>",
                    ),
                    (
                        "<channelcount>2</channelcount>",
                        "<numOutputChannels>2</numOutputChannels>",
                    ),
                    ("clip-1-ch2", "clip-2"),
                    ("</xmeml>", ""),
                ],
            ),
        ] {
            let doc = formats::encode(&t, k, "1.10").unwrap();
            verify(&doc, k, "1.10", &t).unwrap();
            for (from, to) in changes {
                let broken = doc.replacen(from, to, 1);
                assert_ne!(doc, broken);
                assert!(verify(&broken, k, "1.10", &t).is_err(), "{k}/{from}");
            }
        }
    }
}
