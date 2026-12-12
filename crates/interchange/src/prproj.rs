//! Clean-room Adobe Premiere Pro project (`.prproj`) importer.
//!
//! A `.prproj` file is a UTF-8 XML document (`<PremiereData Version="3">`), usually wrapped in a
//! standard RFC 1952 gzip container. Premiere Pro stores timeline positions and durations in exact
//! ticks (`254_016_000_000` ticks/second), which matches [`filmcraft_time::TICKS_PER_SECOND`]
//! without rounding.
//!
//! Every input byte is treated as untrusted: gzip header offsets and inflated size are strictly
//! bounded, XML recursion/reference chains are bounded, and unmapped proprietary effects are
//! recorded in the [`Report`] rather than failing the import.

use std::collections::HashMap;

use filmcraft_project::{
    EffectInstance, ItemId, Label, Marker, MarkerId, MarkerKind, SequenceSettings, TrackKind, Transition, TransitionAlign, TransitionId, find_effect,
};
use filmcraft_time::{FrameRate, TICKS_PER_SECOND, Tick};
use roxmltree::{Document, Node};

use crate::common::{Builder, MediaSpec, empty_sequence, file_stem, file_url_to_path, resolve_path};
use crate::{Error, Format, ImportOptions, Imported, Report, Result};

/// Maximum inflated XML size accepted from a `.prproj` (128 MiB).
const MAX_XML_BYTES: usize = 128 * 1024 * 1024;
/// Maximum reference hops when resolving `ObjectRef` / `ObjectURef`.
const MAX_REF_DEPTH: usize = 16;

/// Whether `bytes` look like a Premiere Pro `.prproj` document (either gzip with `.prproj`
/// extension or plain XML containing `<PremiereData`).
pub fn sniff(bytes: &[u8], extension: Option<&str>) -> bool {
    let is_prproj_ext = extension.is_some_and(|e| e.trim_start_matches('.').eq_ignore_ascii_case("prproj"));
    if bytes.len() >= 3 && bytes[0] == 0x1f && bytes[1] == 0x8b && bytes[2] == 0x08 {
        return is_prproj_ext;
    }
    let head = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]);
    let head = head.trim_start_matches('\u{feff}').trim_start();
    head.starts_with('<') && head.contains("<PremiereData")
}

/// Decompress an RFC 1952 gzip buffer using our pure-Rust DEFLATE inflater, capped at `MAX_XML_BYTES`.
fn gunzip_bounded(b: &[u8]) -> Result<Vec<u8>> {
    if b.len() < 18 || b[0] != 0x1f || b[1] != 0x8b || b[2] != 0x08 {
        return Err(Error::parse(Format::Prproj, "invalid gzip header"));
    }
    let flg = b[3];
    let mut pos = 10usize;
    // FEXTRA
    if flg & 0x04 != 0 {
        let len_bytes = b.get(pos..pos.saturating_add(2)).ok_or_else(|| Error::parse(Format::Prproj, "truncated gzip FEXTRA"))?;
        let xlen = usize::from(u16::from_le_bytes([len_bytes[0], len_bytes[1]]));
        pos = pos.checked_add(2).and_then(|p| p.checked_add(xlen)).ok_or_else(|| Error::parse(Format::Prproj, "gzip FEXTRA overflow"))?;
    }
    // FNAME (zero-terminated)
    if flg & 0x08 != 0 {
        while pos < b.len() && b[pos] != 0 {
            pos += 1;
        }
        pos = pos.checked_add(1).ok_or_else(|| Error::parse(Format::Prproj, "truncated gzip FNAME"))?;
    }
    // FCOMMENT (zero-terminated)
    if flg & 0x10 != 0 {
        while pos < b.len() && b[pos] != 0 {
            pos += 1;
        }
        pos = pos.checked_add(1).ok_or_else(|| Error::parse(Format::Prproj, "truncated gzip FCOMMENT"))?;
    }
    // FHCRC
    if flg & 0x02 != 0 {
        pos = pos.checked_add(2).ok_or_else(|| Error::parse(Format::Prproj, "truncated gzip FHCRC"))?;
    }
    if pos + 8 > b.len() {
        return Err(Error::parse(Format::Prproj, "truncated gzip payload"));
    }
    let raw = &b[pos..b.len() - 8];
    let trailer = &b[b.len() - 4..];
    let isize_hint = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]) as usize;
    let limit = if isize_hint == 0 { MAX_XML_BYTES } else { isize_hint.min(MAX_XML_BYTES) };
    filmcraft_media::still::exr::inflate::inflate(raw, limit).map_err(|e| Error::parse(Format::Prproj, format!("gzip inflate failed: {e}")))
}

/// Import a Premiere Pro `.prproj` (gzipped or plain XML).
pub fn import(bytes: &[u8], opts: &ImportOptions, report: &mut Report) -> Result<Imported> {
    let owned_xml: Vec<u8>;
    let xml_bytes: &[u8] = if bytes.len() >= 3 && bytes[0] == 0x1f && bytes[1] == 0x8b && bytes[2] == 0x08 {
        owned_xml = gunzip_bounded(bytes)?;
        &owned_xml
    } else {
        if bytes.len() > MAX_XML_BYTES {
            return Err(Error::parse(Format::Prproj, "project XML exceeds maximum supported size"));
        }
        bytes
    };
    let xml_bytes = xml_bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(xml_bytes);
    let text = std::str::from_utf8(xml_bytes).map_err(|_| Error::parse(Format::Prproj, "project XML is not valid UTF-8"))?;
    import_xml(text, opts, report)
}

fn child_text<'a>(n: Node<'a, 'a>, tag: &str) -> Option<&'a str> {
    n.children().find(|c| c.is_element() && c.tag_name().name() == tag).and_then(|c| c.text()).map(str::trim).filter(|s| !s.is_empty())
}

fn child_ref<'a>(n: Node<'a, 'a>, tag: &str) -> Option<(&'a str, bool)> {
    let c = n.children().find(|c| c.is_element() && c.tag_name().name() == tag)?;
    if let Some(id) = c.attribute("ObjectRef") {
        Some((id, false))
    } else if let Some(uid) = c.attribute("ObjectURef") {
        Some((uid, true))
    } else {
        None
    }
}

fn parse_tick(s: &str) -> Option<Tick> {
    s.trim().parse::<i64>().ok().map(Tick)
}

fn rate_from_frame_ticks(ticks_per_frame: i64) -> FrameRate {
    if ticks_per_frame <= 0 {
        return FrameRate::FPS_24;
    }
    for r in FrameRate::COMMON {
        let fd = r.frame_duration().0;
        if (fd - ticks_per_frame).abs() <= 2 {
            return r;
        }
    }
    let fps = TICKS_PER_SECOND as f64 / ticks_per_frame as f64;
    if !fps.is_finite() || fps <= 0.0 || fps > 1000.0 {
        return FrameRate::FPS_24;
    }
    let rounded = fps.round() as i64;
    if (fps - rounded as f64).abs() < 0.01 && rounded > 0 { FrameRate::new(rounded, 1) } else { FrameRate::new((fps * 1000.0).round() as i64, 1000) }
}

fn parse_frame_rect(s: &str) -> Option<(u32, u32)> {
    let parts: Vec<i64> = s.split(',').filter_map(|p| p.trim().parse::<i64>().ok()).collect();
    if parts.len() == 4 {
        let w = (parts[2] - parts[0]).max(0);
        let h = (parts[3] - parts[1]).max(0);
        if (16..=16384).contains(&w) && (16..=16384).contains(&h) {
            return Some((w as u32, h as u32));
        }
    }
    None
}

fn map_premiere_effect(match_name: &str) -> Option<&'static str> {
    let m = match_name.to_ascii_lowercase();
    if m.contains("lumetri") {
        Some("lumetri")
    } else if m.contains("gaussian blur") {
        Some("gaussian_blur")
    } else if m.contains("sharpen") {
        Some("sharpen")
    } else if m.contains("black & white") || m.contains("black_white") {
        Some("black_white")
    } else if m.contains("brightness") && m.contains("contrast") {
        Some("brightness_contrast")
    } else if m.contains("tint") {
        Some("tint")
    } else if m.contains("crop") {
        Some("crop")
    } else if m.contains("vignette") {
        Some("vignette")
    } else if m.contains("invert") {
        Some("invert")
    } else if m.contains("horizontal flip") {
        Some("horizontal_flip")
    } else if m.contains("vertical flip") {
        Some("vertical_flip")
    } else if m.contains("denoise") || m.contains("de-noise") {
        Some("denoise")
    } else if m.contains("highpass") || m.contains("high-pass") {
        Some("highpass")
    } else if m.contains("lowpass") || m.contains("low-pass") {
        Some("lowpass")
    } else if m.contains("parametric") && m.contains("eq") {
        Some("parametric_eq")
    } else if m.contains("dynamics") || m.contains("compressor") {
        Some("dynamics_rack")
    } else {
        None
    }
}

fn map_premiere_transition(name: &str, is_audio: bool) -> &'static str {
    let n = name.to_ascii_lowercase();
    if is_audio {
        if n.contains("exponential") {
            "exponential_fade"
        } else if n.contains("constant gain") {
            "constant_gain"
        } else {
            "constant_power"
        }
    } else if n.contains("black") {
        "dip_to_black"
    } else if n.contains("white") {
        "dip_to_white"
    } else if n.contains("wipe") {
        "wipe"
    } else if n.contains("slide") {
        "slide"
    } else if n.contains("push") {
        "push"
    } else {
        "cross_dissolve"
    }
}

struct Index<'a> {
    by_id: HashMap<&'a str, Node<'a, 'a>>,
    by_uid: HashMap<&'a str, Node<'a, 'a>>,
}

impl<'a> Index<'a> {
    fn build(root: Node<'a, 'a>) -> Self {
        let mut by_id = HashMap::new();
        let mut by_uid = HashMap::new();
        for child in root.children().filter(Node::is_element) {
            if let Some(id) = child.attribute("ObjectID") {
                by_id.insert(id, child);
            }
            if let Some(uid) = child.attribute("ObjectUID") {
                by_uid.insert(uid, child);
            }
        }
        Self { by_id, by_uid }
    }

    fn get(&self, key: &str, is_uid: bool) -> Option<Node<'a, 'a>> {
        if is_uid { self.by_uid.get(key).copied() } else { self.by_id.get(key).copied() }
    }

    /// Follow `SubClip` → `Clip` → `Source` → `MediaSource` → `Media` to find the `<Media>` ObjectID.
    fn resolve_media_id(&self, start: Node<'a, 'a>) -> Option<&'a str> {
        let mut cur = start;
        for _ in 0..MAX_REF_DEPTH {
            if cur.tag_name().name() == "Media" {
                return cur.attribute("ObjectID");
            }
            let next_ref = child_ref(cur, "Media")
                .or_else(|| child_ref(cur, "Source"))
                .or_else(|| child_ref(cur, "SubClip"))
                .or_else(|| child_ref(cur, "Clip"))
                .or_else(|| {
                    cur.children().find(|c| c.is_element() && matches!(c.tag_name().name(), "ClipTrackItem" | "TrackItem" | "MediaSource")).and_then(|inner| {
                        child_ref(inner, "Media")
                            .or_else(|| child_ref(inner, "Source"))
                            .or_else(|| child_ref(inner, "SubClip"))
                            .or_else(|| child_ref(inner, "Clip"))
                    })
                });
            let Some((k, is_uid)) = next_ref else { break };
            cur = self.get(k, is_uid)?;
        }
        None
    }
}

fn import_xml(text: &str, opts: &ImportOptions, report: &mut Report) -> Result<Imported> {
    let doc = Document::parse(text).map_err(|e| Error::parse(Format::Prproj, e.to_string()))?;
    let root = doc.root_element();
    if root.tag_name().name() != "PremiereData" {
        return Err(Error::parse(Format::Prproj, "expected <PremiereData> root element"));
    }
    let idx = Index::build(root);
    let proj_name = opts.name.as_deref().unwrap_or("Premiere Project");
    let mut b = Builder::new(proj_name);
    let base_dir = opts.base_dir.as_deref();

    // 1. Register all <Media> elements as file-backed project items
    let mut media_map: HashMap<&str, (ItemId, String)> = HashMap::new();
    for child in root.children().filter(|n| n.is_element() && n.tag_name().name() == "Media") {
        let Some(oid) = child.attribute("ObjectID") else { continue };
        let raw_path = child_text(child, "ActualMediaFilePath").or_else(|| child_text(child, "FilePath")).unwrap_or("");
        if raw_path.is_empty() {
            continue;
        }
        let unurl = file_url_to_path(raw_path);
        let resolved = resolve_path(&unurl, base_dir);
        let title = child_text(child, "Title").map(str::to_string).unwrap_or_else(|| file_stem(&resolved).to_string());
        let spec = MediaSpec { duration: child_text(child, "Duration").and_then(parse_tick), video: None, audio: None, ..Default::default() };
        let item_id = b.file_media(&resolved, &title, &resolved, &spec, None);
        media_map.insert(oid, (item_id, title));
    }

    // 2. Parse each <Sequence>
    let mut link_groups: HashMap<String, u64> = HashMap::new();
    for seq_node in root.children().filter(|n| n.is_element() && n.tag_name().name() == "Sequence") {
        let seq_name = child_text(seq_node, "Name").unwrap_or("Imported Sequence");
        let (w, h) = seq_node
            .descendants()
            .find(|n| n.is_element() && n.tag_name().name() == "FrameRect")
            .and_then(|n| n.text())
            .and_then(parse_frame_rect)
            .unwrap_or((1920, 1080));
        let fps_ticks = child_text(seq_node, "FrameRate")
            .or_else(|| seq_node.descendants().find(|n| n.is_element() && n.tag_name().name() == "FrameRate").and_then(|n| n.text()))
            .and_then(|s| s.trim().parse::<i64>().ok())
            .unwrap_or(FrameRate::FPS_24.frame_duration().0);
        let frame_rate = rate_from_frame_ticks(fps_ticks);
        let settings = SequenceSettings { width: w, height: h, frame_rate, sample_rate: 48_000, ..Default::default() };
        let seq_id = b.reserve_sequence(seq_name, settings.clone(), None);
        let mut seq = empty_sequence(settings);

        // Find referenced track groups (VideoTrackGroup & AudioTrackGroup)
        let mut video_track_refs: Vec<(&str, bool)> = Vec::new();
        let mut audio_track_refs: Vec<(&str, bool)> = Vec::new();
        for tg_ref in seq_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "TrackGroup") {
            let Some((k, is_uid)) = tg_ref
                .attribute("ObjectRef")
                .map(|s| (s, false))
                .or_else(|| tg_ref.attribute("ObjectURef").map(|s| (s, true)))
                .or_else(|| child_ref(tg_ref, "Second"))
            else {
                continue;
            };
            let Some(tg_node) = idx.get(k, is_uid) else { continue };
            let is_video = tg_node.tag_name().name().contains("Video");
            let is_audio = tg_node.tag_name().name().contains("Audio");
            for tr in tg_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "Track") {
                if let Some(id) = tr.attribute("ObjectRef") {
                    if is_video {
                        video_track_refs.push((id, false));
                    } else if is_audio {
                        audio_track_refs.push((id, false));
                    }
                } else if let Some(uid) = tr.attribute("ObjectURef") {
                    if is_video {
                        video_track_refs.push((uid, true));
                    } else if is_audio {
                        audio_track_refs.push((uid, true));
                    }
                }
            }
        }

        // Fallback: if TrackGroup refs were nested differently, collect direct VideoClipTrack/AudioClipTrack refs
        if video_track_refs.is_empty() && audio_track_refs.is_empty() {
            for child in root.children().filter(Node::is_element) {
                match child.tag_name().name() {
                    "VideoClipTrack" => {
                        if let Some(id) = child.attribute("ObjectID") {
                            video_track_refs.push((id, false));
                        }
                    }
                    "AudioClipTrack" => {
                        if let Some(id) = child.attribute("ObjectID") {
                            audio_track_refs.push((id, false));
                        }
                    }
                    _ => {}
                }
            }
        }

        for (kind, refs) in [(TrackKind::Video, video_track_refs), (TrackKind::Audio, audio_track_refs)] {
            if refs.is_empty() {
                continue;
            }
            if !b.ensure_tracks(&mut seq, kind, refs.len()) {
                report.warn("sequence exceeded maximum supported track count");
                continue;
            }
            for (ti, (tk, t_uid)) in refs.into_iter().enumerate() {
                let Some(track_node) = idx.get(tk, t_uid) else { continue };
                // Clips on this track
                for item_ref in track_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "TrackItem") {
                    let Some((ik, i_uid)) = item_ref.attribute("ObjectRef").map(|s| (s, false)).or_else(|| item_ref.attribute("ObjectURef").map(|s| (s, true)))
                    else {
                        continue;
                    };
                    let Some(item_node) = idx.get(ik, i_uid) else { continue };
                    let ti_inner = item_node.descendants().find(|n| n.is_element() && n.tag_name().name() == "TrackItem").unwrap_or(item_node);
                    let start = child_text(ti_inner, "Start").and_then(parse_tick).unwrap_or(Tick::ZERO);
                    let end = child_text(ti_inner, "End").and_then(parse_tick).unwrap_or(start);
                    let duration = end - start;
                    if duration <= Tick::ZERO {
                        continue;
                    }
                    let source_in = item_node
                        .descendants()
                        .find(|n| n.is_element() && n.tag_name().name() == "InPoint")
                        .and_then(|n| n.text())
                        .and_then(parse_tick)
                        .unwrap_or(Tick::ZERO)
                        .max(Tick::ZERO);

                    let (media_item_id, default_name) = match idx.resolve_media_id(item_node).and_then(|mid| media_map.get(mid)) {
                        Some((id, name)) => (*id, name.clone()),
                        None => {
                            let fallback_name = child_text(item_node, "Name").unwrap_or("Offline Clip").to_string();
                            let key = format!("offline:{ik}");
                            let id = b.file_media(&key, &fallback_name, &fallback_name, &MediaSpec { duration: Some(duration), ..Default::default() }, None);
                            (id, fallback_name)
                        }
                    };
                    let clip_name = child_text(item_node, "Name").map(str::to_string).unwrap_or(default_name);

                    // Link video + audio clips sharing a MasterClip / LinkGroup
                    let link_key = child_ref(item_node, "MasterClip")
                        .or_else(|| {
                            item_node
                                .descendants()
                                .find(|n| n.is_element() && n.tag_name().name() == "MasterClip")
                                .and_then(|n| n.attribute("ObjectURef").or_else(|| n.attribute("ObjectRef")).map(|s| (s, true)))
                        })
                        .map(|(k, _)| format!("{k}:{}", start.0));
                    let link = link_key.map(|lk| *link_groups.entry(lk).or_insert_with(|| b.link_id()));

                    let mut clip = b.clip(media_item_id, kind, &clip_name, start, duration, source_in);
                    clip.label = if kind == TrackKind::Video { Label::Iris } else { Label::Caribbean };
                    clip.link = link;

                    // Map Premiere effects attached to this clip's ComponentOwner
                    for comp_ref in item_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "Component") {
                        let Some((ck, c_uid)) =
                            comp_ref.attribute("ObjectRef").map(|s| (s, false)).or_else(|| comp_ref.attribute("ObjectURef").map(|s| (s, true)))
                        else {
                            continue;
                        };
                        let Some(comp_node) = idx.get(ck, c_uid) else { continue };
                        let Some(match_name) = child_text(comp_node, "MatchName") else { continue };
                        // Skip built-in intrinsic Motion/Opacity/Volume components
                        let lower = match_name.to_ascii_lowercase();
                        if lower.contains("motion") || lower.contains("opacity") || lower.contains("volume") || lower.contains("panner") {
                            continue;
                        }
                        if let Some(fc_id) = map_premiere_effect(match_name)
                            && let Some(def) = find_effect(fc_id)
                        {
                            let mut inst: EffectInstance = def.instance();
                            inst.enabled = true;
                            clip.effects.push(inst);
                        } else {
                            report.warn(format!("unmapped Premiere effect \"{match_name}\""));
                        }
                    }

                    if let Some(tr) = seq.tracks_mut(kind).get_mut(ti) {
                        tr.items.push(clip);
                    }
                }

                // Transitions on this track
                for tr_ref in track_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "TransitionItem") {
                    let Some((tk_id, t_is_uid)) =
                        tr_ref.attribute("ObjectRef").map(|s| (s, false)).or_else(|| tr_ref.attribute("ObjectURef").map(|s| (s, true)))
                    else {
                        continue;
                    };
                    let Some(tnode) = idx.get(tk_id, t_is_uid) else { continue };
                    let start = tnode.descendants().find(|n| n.is_element() && n.tag_name().name() == "Start").and_then(|n| n.text()).and_then(parse_tick);
                    let end = tnode.descendants().find(|n| n.is_element() && n.tag_name().name() == "End").and_then(|n| n.text()).and_then(parse_tick);
                    if let (Some(s0), Some(s1)) = (start, end)
                        && s1 > s0
                    {
                        let tname = child_text(tnode, "EffectName").or_else(|| child_text(tnode, "MatchName")).unwrap_or("Cross Dissolve");
                        let eff_id = map_premiere_transition(tname, kind == TrackKind::Audio);
                        if let Some(def) = find_effect(eff_id)
                            && let Some(tr) = seq.tracks_mut(kind).get_mut(ti)
                        {
                            tr.transitions.push(Transition {
                                id: TransitionId(b.p.alloc_id()),
                                effect: def.instance(),
                                start: s0,
                                duration: s1 - s0,
                                from: None,
                                to: None,
                                align: TransitionAlign::CenterAtCut,
                                reverse: false,
                            });
                        }
                    }
                }
            }
        }

        // Sequence markers
        for mnode in seq_node.descendants().filter(|n| n.is_element() && n.tag_name().name() == "Marker") {
            let start = child_text(mnode, "StartTime").and_then(parse_tick).unwrap_or(Tick::ZERO);
            let dur = child_text(mnode, "Duration").and_then(parse_tick).unwrap_or(Tick::ZERO).max(Tick::ZERO);
            let name = child_text(mnode, "Name").unwrap_or("").to_string();
            let comment = child_text(mnode, "Comment").unwrap_or("").to_string();
            if !name.is_empty() || !comment.is_empty() {
                seq.markers.push(Marker {
                    id: MarkerId(b.p.alloc_id()),
                    start,
                    duration: dur,
                    name,
                    comment,
                    kind: MarkerKind::Comment,
                    color: Label::Forest,
                    custom_color: None,
                    author: String::new(),
                    url: String::new(),
                });
            }
        }

        b.put_sequence(seq_id, seq);
        b.top.push(seq_id);
    }

    if b.top.is_empty() && media_map.is_empty() {
        return Err(Error::Empty);
    }
    report.info(format!("Imported Premiere Pro project ({} sequence(s), {} media item(s))", b.top.len(), media_map.len()));
    Ok(Imported { project: b.p, sequences: b.top })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_PRPROJ: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<PremiereData Version="3">
  <Media ObjectID="10">
    <Title>Interview.mp4</Title>
    <ActualMediaFilePath>/tmp/Interview.mp4</ActualMediaFilePath>
    <Duration>2540160000000</Duration>
  </Media>
  <MediaSource ObjectID="11">
    <Media ObjectRef="10"/>
  </MediaSource>
  <VideoClip ObjectID="12">
    <Source ObjectRef="11"/>
    <InPoint>0</InPoint>
  </VideoClip>
  <SubClip ObjectID="13">
    <Clip ObjectRef="12"/>
  </SubClip>
  <VideoFilterComponent ObjectID="20">
    <MatchName>AE.ADBE Lumetri</MatchName>
  </VideoFilterComponent>
  <VideoClipTrackItem ObjectID="30">
    <Name>Interview Clip</Name>
    <TrackItem>
      <Start>0</Start>
      <End>1270080000000</End>
    </TrackItem>
    <SubClip ObjectRef="13"/>
    <MasterClip ObjectURef="master-1"/>
    <Components>
      <Component ObjectRef="20"/>
    </Components>
  </VideoClipTrackItem>
  <AudioClipTrackItem ObjectID="31">
    <Name>Interview Audio</Name>
    <TrackItem>
      <Start>0</Start>
      <End>1270080000000</End>
    </TrackItem>
    <SubClip ObjectRef="13"/>
    <MasterClip ObjectURef="master-1"/>
  </AudioClipTrackItem>
  <VideoClipTrack ObjectID="40">
    <ClipItems>
      <TrackItems>
        <TrackItem ObjectRef="30"/>
      </TrackItems>
    </ClipItems>
  </VideoClipTrack>
  <AudioClipTrack ObjectID="41">
    <ClipItems>
      <TrackItems>
        <TrackItem ObjectRef="31"/>
      </TrackItems>
    </ClipItems>
  </AudioClipTrack>
  <VideoTrackGroup ObjectID="50">
    <Tracks><Track ObjectRef="40"/></Tracks>
  </VideoTrackGroup>
  <AudioTrackGroup ObjectID="51">
    <Tracks><Track ObjectRef="41"/></Tracks>
  </AudioTrackGroup>
  <Sequence ObjectUID="seq-1">
    <Name>Main Edit</Name>
    <FrameRect>0,0,1920,1080</FrameRect>
    <FrameRate>8467200000</FrameRate>
    <TrackGroups>
      <TrackGroup ObjectRef="50"/>
      <TrackGroup ObjectRef="51"/>
    </TrackGroups>
  </Sequence>
</PremiereData>"#;

    #[test]
    fn imports_premiere_xml_with_linked_video_audio_and_lumetri() {
        let mut rep = Report::default();
        let imp = import(SAMPLE_PRPROJ.as_bytes(), &ImportOptions::default(), &mut rep).unwrap();
        assert_eq!(imp.sequences.len(), 1);
        let seq = imp.project.sequence(imp.sequences[0]).unwrap();
        assert_eq!(seq.settings.width, 1920);
        assert_eq!(seq.settings.height, 1080);
        assert_eq!(seq.video_tracks[0].items.len(), 1);
        assert_eq!(seq.audio_tracks[0].items.len(), 1);
        let vclip = &seq.video_tracks[0].items[0];
        let aclip = &seq.audio_tracks[0].items[0];
        assert!(vclip.link.is_some());
        assert_eq!(vclip.link, aclip.link);
        assert!(vclip.effects.iter().any(|e| e.effect == "lumetri"));
    }

    #[test]
    fn corrupt_and_truncated_prproj_never_panics() {
        for sample in [b"".as_slice(), b"\x1f\x8b\x08\x00\x00", b"<PremiereData><broken"] {
            let mut rep = Report::default();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| import(sample, &ImportOptions::default(), &mut rep)))
                .expect("must not panic on corrupt input");
        }
    }
}
