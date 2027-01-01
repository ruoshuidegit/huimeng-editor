use super::*;
use std::fmt::Write;
fn xml(s: &str) -> String {
    quick_xml::escape::escape(s).into_owned()
}
pub(super) fn url(a: &Asset) -> Result<String> {
    Ok(xml(url::Url::from_file_path(&a.path)
        .map_err(|_| ws::conflict())?
        .as_str()))
}
fn rt(n: f64, r: Rate) -> Value {
    json!({"OTIO_SCHEMA":"RationalTime.1","rate":r.fps(),"value":n})
}
fn range(s: f64, n: f64, r: Rate) -> Value {
    json!({"OTIO_SCHEMA":"TimeRange.1","start_time":rt(s,r),"duration":rt(n,r)})
}
pub(super) fn tracks(t: &Timeline) -> BTreeMap<&str, Vec<(usize, &Part)>> {
    let mut out = BTreeMap::<&str, Vec<_>>::new();
    for (i, c) in t.parts.iter().enumerate() {
        out.entry(&c.track).or_default().push((i, c));
    }
    out
}
fn otio(t: &Timeline) -> Result<String> {
    let mut rows = vec![];
    for (name, items) in tracks(t) {
        let mut cursor = 0;
        let mut children = vec![];
        let gap = |n: u64| json!({"OTIO_SCHEMA":"Gap.1","source_range":range(0.,n as f64,t.rate),"effects":[],"markers":[],"metadata":{}});
        for (_, c) in items {
            if cursor < c.start {
                children.push(gap(c.start - cursor))
            }
            let a = &t.assets[c.asset];
            let scale = a.rate.fps() / t.rate.fps();
            let effects = if c.speed == 1. {
                vec![]
            } else {
                vec![
                    json!({"OTIO_SCHEMA":"LinearTimeWarp.1","effect_name":"LinearTimeWarp","time_scalar":c.speed,"metadata":{}}),
                ]
            };
            let media = json!({"OTIO_SCHEMA":"ExternalReference.1","target_url":a.path,"available_range":range(0.,a.rate.frame(a.ms)as f64,a.rate),"metadata":{"sha256":a.sha256}});
            children.push(json!({"OTIO_SCHEMA":"Clip.2","name":c.name,"metadata":{"clip_id":c.id,"pair":c.pair,"volume":c.volume},
 "media_references":{"DEFAULT_MEDIA":media},"active_media_reference_key":"DEFAULT_MEDIA",
 "source_range":range(c.source_ms as f64*a.rate.fps()/1000.,c.len()as f64*scale,a.rate),"effects":effects,"markers":[]}));
            cursor = c.end;
        }
        if cursor < t.end {
            children.push(gap(t.end - cursor))
        }
        rows.push(json!({"OTIO_SCHEMA":"Track.1","name":name,"kind":if name.starts_with('V'){"Video"}else{"Audio"},"children":children,"metadata":{},"markers":[],"effects":[]}));
    }
    let markers=t.markers.iter().map(|(at,name)|json!({"OTIO_SCHEMA":"Marker.2","name":name,"marked_range":range(*at as f64,1.,t.rate),"color":"RED","metadata":{}})).collect::<Vec<_>>();
    serde_json::to_string_pretty(&json!({"OTIO_SCHEMA":"Timeline.1","name":t.name,"global_start_time":rt(t.start as f64,t.rate),"metadata":{},"tracks":{"OTIO_SCHEMA":"Stack.1","children":rows,"effects":[],"markers":markers,"metadata":{}}})).map_err(|_|ws::conflict())
}
fn sec(r: Rate, n: u64) -> String {
    format!("{}/{}s", r.1 * n, r.0)
}
fn fcpxml(t: &Timeline, version: &str) -> Result<String> {
    let time = |n| sec(t.rate, n);
    let name = xml(&t.name);
    let mut doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE fcpxml>
<fcpxml version="{version}"><resources><format id="r0" width="{}" height="{}" frameDuration="{}"/>"#,
        t.w,
        t.h,
        time(1)
    );
    for (i, a) in t.assets.iter().enumerate() {
        let video = if a.w > 0 {
            write!(
                doc,
                r#"<format id="f{i}" width="{}" height="{}" frameDuration="{}"/>"#,
                a.w,
                a.h,
                sec(a.rate, 1)
            )
            .unwrap();
            format!(r#" hasVideo="1" format="f{i}""#)
        } else {
            String::new()
        };
        let audio = if a.channels > 0 {
            format!(
                r#" hasAudio="1" audioSources="1" audioChannels="{}""#,
                a.channels
            )
        } else {
            String::new()
        };
        write!(doc,r#"<asset id="a{i}" start="0s" duration="{}"{video}{audio}><media-rep kind="original-media" src="{}"/></asset>"#,sec(a.rate,a.rate.frame(a.ms)),url(a)?).unwrap();
    }
    let dur = time(t.end);
    write!(doc,r#"<media id="story" name="{name}"><sequence format="r0" duration="{dur}" tcStart="0s"><spine>"#).unwrap();
    let mut cursor = 0;
    let mut lane = 0;
    let mut sound = 0;
    let compound = format!(
        r#"</spine></sequence></media></resources><library><event name="慧梦"><project name="{name}"><sequence format="r0" duration="{dur}" tcStart="{}" tcFormat="NDF"><spine><ref-clip ref="story" offset="{}" duration="{dur}" name="{name}" start="0s">"#,
        time(t.start),
        time(t.start)
    );
    for (track, items) in tracks(t)
        .into_iter()
        .filter(|(n, _)| *n == "V1")
        .chain(tracks(t).into_iter().filter(|(n, _)| *n != "V1"))
    {
        let audio = track.starts_with('A');
        let pos = if track == "V1" {
            String::new()
        } else if audio {
            sound += 1;
            format!(r#" lane="-{sound}""#)
        } else {
            lane += 1;
            format!(r#" lane="{lane}""#)
        };
        if sound + lane == 1 {
            doc.push_str(&compound);
        }
        for (_, c) in items {
            if track == "V1" && cursor < c.start {
                write!(
                    doc,
                    r#"<gap offset="{}" duration="{}"/>"#,
                    time(cursor),
                    time(c.start - cursor)
                )
                .unwrap()
            }
            let a = &t.assets[c.asset];
            let duration = time(c.len());
            let role = if audio {
                format!(
                    r#" srcEnable="audio" audioRole="{}""#,
                    match &track[..2] {
                        "A1" | "A2" => "dialogue",
                        "A3" => "music",
                        _ => "effects",
                    }
                )
            } else {
                " srcEnable=\"video\"".into()
            };
            let start = if c.speed == 1. {
                format!("{}/1000s", c.source_ms)
            } else {
                "0s".into()
            };
            write!(doc,r#"<asset-clip ref="a{}" name="{}" offset="{}" start="{start}" duration="{duration}"{pos}{role}>"#,c.asset,xml(&c.name),time(c.start)).unwrap();
            if c.speed != 1. {
                let last = c.source_end_ms;
                write!(doc,r#"<timeMap><timept time="0s" value="{}/1000s" interp="linear"/><timept time="{duration}" value="{}/1000s" interp="linear"/></timeMap>"#,c.source_ms,last.min(a.ms)).unwrap()
            }
            if audio {
                write!(
                    doc,
                    r#"<adjust-volume amount="{:.4}dB"/>"#,
                    20. * c.volume.log10()
                )
                .unwrap()
            }
            doc.push_str("</asset-clip>");
            cursor = c.end;
        }
    }
    if sound + lane == 0 {
        doc.push_str(&compound);
    }
    for (at, label) in &t.markers {
        write!(
            doc,
            r#"<marker start="{}" duration="{}" value="{}"/>"#,
            time(*at),
            time(1),
            xml(label)
        )
        .unwrap()
    }
    doc.push_str("</ref-clip></spine></sequence></project></event></library></fcpxml>");
    Ok(doc)
}
fn legacy_rate(r: Rate) -> String {
    format!(
        "<rate><timebase>{}</timebase><ntsc>{}</ntsc></rate>",
        r.fps().round() as u64,
        if r.1 == 1001 { "TRUE" } else { "FALSE" }
    )
}
// FCP7 的一个 sourcetrack 只指向一个源声道。双声道用两条轨道及独立 ID，不能都指向左声道。
fn premiere_id(i: usize, channel: u64) -> String {
    if channel == 1 {
        format!("clip-{i}")
    } else {
        format!("clip-{i}-ch{channel}")
    }
}
pub(super) fn channel_count(t: &Timeline, c: &Part) -> u64 {
    if c.track.starts_with('A') {
        t.assets[c.asset].channels
    } else {
        1
    }
}
fn premiere(t: &Timeline) -> Result<String> {
    let rate = legacy_rate(t.rate);
    let mut doc = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE xmeml>
<xmeml version="5"><sequence id="seq"><name>{}</name><duration>{}</duration>{rate}<timecode>{rate}<frame>{}</frame><displayformat>NDF</displayformat></timecode><media>"#,
        xml(&t.name),
        t.end,
        t.start
    );
    let mut files = std::collections::BTreeSet::new();
    for (typ, prefix) in [("video", 'V'), ("audio", 'A')] {
        write!(doc, "<{typ}>").unwrap();
        if typ == "video" {
            write!(doc,"<format><samplecharacteristics>{rate}<width>{}</width><height>{}</height><pixelaspectratio>square</pixelaspectratio></samplecharacteristics></format>",t.w,t.h).unwrap()
        } else {
            doc.push_str("<channelcount>2</channelcount><layout>stereo</layout><format><samplecharacteristics><depth>16</depth><samplerate>48000</samplerate></samplecharacteristics></format>")
        }
        for (_, items) in tracks(t).into_iter().filter(|(n, _)| n.starts_with(prefix)) {
            for (channels, channel) in [(1, 1), (2, 1), (2, 2)] {
                let row = items
                    .iter()
                    .copied()
                    .filter(|(_, c)| channel_count(t, c) == channels)
                    .collect::<Vec<_>>();
                if row.is_empty() {
                    continue;
                }
                doc.push_str("<track>");
                for (index, c) in row {
                    let a = &t.assets[c.asset];
                    let fid = c.asset;
                    let sr = legacy_rate(a.rate);
                    let first = a.frame_at(c.source_ms);
                    let last = a.frame_at(c.source_end_ms).max(first + 1);
                    let clip_id = premiere_id(index, channel);
                    let n = a.frame_at(a.ms);
                    let last = last.min(n);
                    if first >= last {
                        return Err(ws::conflict());
                    }
                    let name = xml(&c.name);
                    write!(doc,r#"<clipitem id="{clip_id}"><name>{name}</name><duration>{n}</duration>{sr}<start>{}</start><end>{}</end><in>{first}</in><out>{last}</out>"#,c.start,c.end).unwrap();
                    if files.insert(fid) {
                        write!(doc,r#"<file id="file-{fid}"><name>{}</name><pathurl>{}</pathurl>{sr}<duration>{n}</duration><media>"#,xml(a.path.rsplit('/').next().unwrap_or("")),url(a)?).unwrap();
                        if a.w > 0 {
                            write!(doc,"<video><samplecharacteristics>{sr}<width>{}</width><height>{}</height></samplecharacteristics></video>",a.w,a.h).unwrap()
                        }
                        if a.channels > 0 {
                            write!(
                                doc,
                                "<audio><channelcount>{}</channelcount></audio>",
                                a.channels
                            )
                            .unwrap()
                        }
                        doc.push_str("</media></file>");
                    } else {
                        write!(doc, r#"<file id="file-{fid}"/>"#).unwrap()
                    }
                    write!(doc,"<sourcetrack><mediatype>{typ}</mediatype><trackindex>{channel}</trackindex></sourcetrack>").unwrap();
                    if c.speed != 1. {
                        write!(doc,"<filter><effect><name>Time Remap</name><effectid>timeremap</effectid><effectcategory>motion</effectcategory><effecttype>motion</effecttype><mediatype>{typ}</mediatype><parameter><parameterid>speed</parameterid><name>speed</name><value>{}</value></parameter></effect></filter>",c.speed*100.).unwrap()
                    }
                    if c.pair.is_some() || channels == 2 {
                        for (other, linked) in
                            t.parts.iter().enumerate().filter(|(j, x)| {
                                *j == index || c.pair.is_some() && x.pair == c.pair
                            })
                        {
                            for ch in 1..=channel_count(t, linked) {
                                write!(
                                    doc,
                                    "<link><linkclipref>{}</linkclipref></link>",
                                    premiere_id(other, ch)
                                )
                                .unwrap();
                            }
                        }
                    }
                    doc.push_str("</clipitem>");
                }
                if channels == 2 {
                    write!(doc, "<outputchannelindex>{channel}</outputchannelindex>").unwrap()
                }
                doc.push_str("</track>");
            }
        }
        write!(doc, "</{typ}>").unwrap();
    }
    doc.push_str("</media>");
    for (at, label) in &t.markers {
        write!(
            doc,
            "<marker><name>{}</name><in>{at}</in><out>-1</out></marker>",
            xml(label)
        )
        .unwrap()
    }
    doc.push_str("</sequence></xmeml>");
    Ok(doc)
}
pub(super) fn encode(t: &Timeline, k: &str, v: &str) -> Result<String> {
    match k {
        "otio" => otio(t),
        "fcpxml" => fcpxml(t, v),
        "premiere_xml" => premiere(t),
        _ => Err(ws::conflict()),
    }
}
