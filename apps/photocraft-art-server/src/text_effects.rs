//! Replace flattened Illustrator text effects with live text when a slot is edited.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, Writer};
use serde::{Deserialize, Serialize};

use crate::svg_edit::SvgEditError;

type Attrs = Vec<(String, String)>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Effect {
    #[serde(default)]
    order: usize,
    #[serde(rename = "type")]
    kind: String,
    color: String,
    #[serde(default)]
    width: f64,
    #[serde(default)]
    dx: f64,
    #[serde(default)]
    dy: f64,
    #[serde(default = "before")]
    placement: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linejoin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linecap: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    miterlimit: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opacity: Option<f64>,
    #[serde(default, rename = "colorId", skip_serializing_if = "Option::is_none")]
    color_id: Option<String>,
    #[serde(default, rename = "anchorTransform", skip_serializing_if = "Option::is_none")]
    anchor_transform: Option<String>,
}

fn before() -> String {
    "before".into()
}

#[derive(Default)]
pub(crate) struct EffectEdits {
    pub text: HashMap<String, String>,
    pub fonts: HashSet<String>,
    pub moved_or_hidden: HashSet<String>,
    /// color id -> replacement color
    pub colors: HashMap<String, String>,
    /// text slot -> explicit stroke color
    pub slot_strokes: HashMap<String, String>,
}

fn xml_err(e: impl std::fmt::Display) -> SvgEditError {
    SvgEditError::Xml(e.to_string())
}

fn get<'a>(attrs: &'a Attrs, key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn set(attrs: &mut Attrs, key: &str, value: impl Into<String>) {
    let value = value.into();
    if let Some((_, v)) = attrs.iter_mut().find(|(k, _)| k == key) {
        *v = value;
    } else {
        attrs.push((key.to_string(), value));
    }
}

fn attrs_of(e: &BytesStart<'_>) -> Result<Attrs, SvgEditError> {
    let mut out = Vec::new();
    for a in e.attributes() {
        let a = a.map_err(xml_err)?;
        let key = a.key.as_ref().to_string();
        let value = a.normalized_value(quick_xml::XmlVersion::default()).map_err(xml_err)?.into_owned();
        out.push((key, value));
    }
    Ok(out)
}

fn start_of(tag: &str, attrs: &Attrs) -> BytesStart<'static> {
    let mut e = BytesStart::new(tag.to_string());
    for (k, v) in attrs {
        e.push_attribute((k.as_str(), v.as_str()));
    }
    e
}

fn events(svg: &str) -> Result<Vec<Event<'static>>, SvgEditError> {
    let mut reader = Reader::from_str(svg);
    let mut out = Vec::new();
    loop {
        let e = reader.read_event().map_err(xml_err)?;
        if matches!(e, Event::Eof) {
            break;
        }
        out.push(e.into_owned());
    }
    Ok(out)
}

fn append_content(e: &Event<'_>, out: &mut String) -> Result<(), SvgEditError> {
    match e {
        Event::Text(t) => out.push_str(&t.xml_content(quick_xml::XmlVersion::default())),
        Event::CData(t) => out.push_str(&t.xml_content(quick_xml::XmlVersion::default())),
        Event::GeneralRef(r) => {
            if let Some(c) = r.resolve_char_ref().map_err(xml_err)? {
                out.push(c);
            } else {
                match r.clone().into_inner().as_ref() {
                    "amp" => out.push('&'),
                    "lt" => out.push('<'),
                    "gt" => out.push('>'),
                    "quot" => out.push('"'),
                    "apos" => out.push('\''),
                    other => {
                        out.push('&');
                        out.push_str(other);
                        out.push(';');
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn original_texts(svg: &str) -> Result<HashMap<String, String>, SvgEditError> {
    let mut out = HashMap::new();
    let mut current: Option<(String, String)> = None;
    for e in events(svg)? {
        match &e {
            Event::Start(s) if s.name().as_ref() == "text" => {
                let a = attrs_of(s)?;
                if let Some(id) = get(&a, "data-effect-id") {
                    current = Some((id.to_string(), String::new()));
                }
            }
            Event::End(end) if end.name().as_ref() == "text" => {
                if let Some((id, text)) = current.take() {
                    out.insert(id, text);
                }
            }
            other => {
                if let Some((_, text)) = current.as_mut() {
                    append_content(other, text)?;
                }
            }
        }
    }
    Ok(out)
}

fn recolor(effect: &mut Effect, slot: &str, edits: &EffectEdits) {
    if let Some(cid) = effect.color_id.as_deref()
        && let Some(color) = edits.colors.get(cid)
    {
        effect.color = color.clone();
    }
    if effect.kind == "stroke"
        && let Some(color) = edits.slot_strokes.get(slot)
    {
        effect.color = color.clone();
    }
}

fn number(v: f64) -> String {
    let s = format!("{v:.3}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s == "-0" || s.is_empty() { "0".into() } else { s.into() }
}

fn clone_effect(text: &[Event<'static>], effect: &Effect, id: &str) -> Result<Vec<Event<'static>>, SvgEditError> {
    let mut out = Vec::with_capacity(text.len());
    for (i, e) in text.iter().enumerate() {
        match e {
            Event::Start(s) | Event::Empty(s) => {
                let tag = s.name().as_ref().to_string();
                let mut a = attrs_of(s)?;
                a.retain(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "id" | "data-slot"
                            | "data-color"
                            | "data-label"
                            | "data-effect-id"
                            | "data-text-effects"
                            | "fill"
                            | "stroke"
                            | "stroke-width"
                            | "stroke-linejoin"
                            | "stroke-linecap"
                            | "stroke-miterlimit"
                            | "paint-order"
                    )
                });
                if let Some((_, style)) = a.iter_mut().find(|(k, _)| k == "style") {
                    *style = style
                        .split(';')
                        .filter(|d| {
                            let p = d.split(':').next().unwrap_or("").trim();
                            !matches!(p, "fill" | "stroke" | "stroke-width" | "paint-order")
                        })
                        .collect::<Vec<_>>()
                        .join(";");
                }
                if i == 0 {
                    set(&mut a, "data-generated-effect", id);
                    set(&mut a, "aria-hidden", "true");
                    set(&mut a, "paint-order", "stroke fill");
                    if effect.kind == "stroke" {
                        set(&mut a, "fill", "none");
                    } else {
                        set(&mut a, "fill", effect.color.clone());
                    }
                    if effect.kind == "stroke" || effect.width > 0.0 {
                        set(&mut a, "stroke", effect.color.clone());
                        set(&mut a, "stroke-width", number(effect.width));
                        set(&mut a, "stroke-linejoin", effect.linejoin.clone().unwrap_or_else(|| "round".into()));
                        set(&mut a, "stroke-linecap", effect.linecap.clone().unwrap_or_else(|| "round".into()));
                        set(&mut a, "stroke-miterlimit", number(effect.miterlimit.unwrap_or(4.0)));
                    } else {
                        set(&mut a, "stroke", "none");
                    }
                    if effect.dx.abs() > 0.0001 || effect.dy.abs() > 0.0001 {
                        let shift = format!("translate({} {})", number(effect.dx), number(effect.dy));
                        let transform = match get(&a, "transform") {
                            Some(t) if !t.is_empty() => format!("{shift} {t}"),
                            _ => shift,
                        };
                        set(&mut a, "transform", transform);
                    }
                    if let Some(op) = effect.opacity {
                        let existing = get(&a, "opacity").and_then(|v| v.parse::<f64>().ok()).unwrap_or(1.0);
                        set(&mut a, "opacity", number(existing * op));
                    }
                }
                let rebuilt = start_of(&tag, &a);
                if matches!(e, Event::Empty(_)) {
                    out.push(Event::Empty(rebuilt));
                } else {
                    out.push(Event::Start(rebuilt));
                }
            }
            other => out.push(other.clone()),
        }
    }
    Ok(out)
}

struct TextInfo {
    id: String,
    slot: String,
    effects: Vec<Effect>,
    active: bool,
    end: usize,
}

fn inspect_texts(ev: &[Event<'static>], original: &HashMap<String, String>, edits: &EffectEdits) -> Result<HashMap<usize, TextInfo>, SvgEditError> {
    let mut out = HashMap::new();
    let mut i = 0;
    while i < ev.len() {
        if let Event::Start(s) = &ev[i]
            && s.name().as_ref() == "text"
        {
            let a = attrs_of(s)?;
            if let (Some(id), Some(raw)) = (get(&a, "data-effect-id"), get(&a, "data-text-effects")) {
                let mut effects: Vec<Effect> = serde_json::from_str(raw).map_err(xml_err)?;
                effects.sort_by_key(|e| e.order);
                let slot = get(&a, "data-slot").unwrap_or("").to_string();
                let mut end = i + 1;
                while end < ev.len() {
                    if matches!(&ev[end], Event::End(e) if e.name().as_ref() == "text") {
                        break;
                    }
                    end += 1;
                }
                if end >= ev.len() {
                    return Err(xml_err("unterminated text element"));
                }
                let changed_text = edits.text.get(&slot).is_some_and(|next| original.get(id).is_none_or(|old| old != next));
                let active = changed_text
                    || edits.fonts.contains(&slot)
                    || edits.moved_or_hidden.contains(&slot)
                    || get(&a, "id").is_some_and(|x| edits.moved_or_hidden.contains(x));
                for effect in &mut effects {
                    recolor(effect, &slot, edits);
                }
                out.insert(i, TextInfo { id: id.to_string(), slot, effects, active, end });
                i = end;
            }
        }
        i += 1;
    }
    Ok(out)
}

fn paint_baked(a: &mut Attrs, edits: &EffectEdits, slot: Option<&str>) {
    let mut color = get(a, "data-effect-color").and_then(|c| edits.colors.get(c)).cloned();
    let stroked = get(a, "stroke").is_some_and(|s| s != "none");
    if stroked && let Some(c) = slot.and_then(|s| edits.slot_strokes.get(s)) {
        color = Some(c.clone());
    }
    if let Some(c) = color {
        if stroked {
            set(a, "stroke", c.clone());
        }
        if get(a, "fill").is_some_and(|s| s != "none") {
            set(a, "fill", c);
        }
    }
}

/// Apply linked effects after the ordinary edit pass. SVGs without effect metadata
/// are returned unchanged.
pub(crate) fn apply(base: &str, edited: String, edits: &EffectEdits) -> Result<String, SvgEditError> {
    if !base.contains("data-text-effects") {
        return Ok(edited);
    }
    let original = original_texts(base)?;
    let ev = events(&edited)?;
    let texts = inspect_texts(&ev, &original, edits)?;
    let active: HashSet<String> = texts.values().filter(|t| t.active).map(|t| t.id.clone()).collect();
    let slots: HashMap<String, String> = texts.values().map(|t| (t.id.clone(), t.slot.clone())).collect();

    // Masked text keeps its outlines at the original outline paths, outside the mask.
    let mut anchored: HashMap<(String, String), Vec<Event<'static>>> = HashMap::new();
    for (start, t) in &texts {
        if !t.active {
            continue;
        }
        let text = &ev[*start..=t.end];
        let mut content = String::new();
        for e in text {
            append_content(e, &mut content)?;
        }
        if content.is_empty() {
            continue;
        }
        for effect in &t.effects {
            if let Some(transform) = &effect.anchor_transform {
                let group: Attrs = vec![
                    ("transform".into(), transform.clone()),
                    ("data-generated-effect".into(), t.id.clone()),
                    ("data-effect-layer".into(), effect.order.to_string()),
                ];
                let mut generated = vec![Event::Start(start_of("g", &group))];
                generated.extend(clone_effect(text, effect, &t.id)?);
                generated.push(Event::End(quick_xml::events::BytesEnd::new("g")));
                anchored.insert((t.id.clone(), effect.order.to_string()), generated);
            }
        }
    }

    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(edited.len())));
    let mut i = 0;
    while i < ev.len() {
        if let Some(t) = texts.get(&i) {
            write_text(&mut writer, &ev[i..=t.end], t)?;
            i = t.end + 1;
            continue;
        }
        match &ev[i] {
            Event::Start(s) | Event::Empty(s) => {
                let mut a = attrs_of(s)?;
                if let Some(id) = get(&a, "data-effect-for").map(str::to_string) {
                    if active.contains(&id) {
                        if get(&a, "data-effect-anchor") == Some("1") {
                            let layer = get(&a, "data-effect-layer").unwrap_or("").to_string();
                            if let Some(generated) = anchored.remove(&(id.clone(), layer)) {
                                for e in generated {
                                    writer.write_event(e).map_err(xml_err)?;
                                }
                            }
                        }
                        if matches!(&ev[i], Event::Start(_)) {
                            let mut depth = 1;
                            while depth > 0 && i + 1 < ev.len() {
                                i += 1;
                                match &ev[i] {
                                    Event::Start(_) => depth += 1,
                                    Event::End(_) => depth -= 1,
                                    _ => {}
                                }
                            }
                        }
                        i += 1;
                        continue;
                    }
                    paint_baked(&mut a, edits, slots.get(&id).map(String::as_str));
                    let rebuilt = start_of(s.name().as_ref(), &a);
                    let event = if matches!(&ev[i], Event::Empty(_)) { Event::Empty(rebuilt) } else { Event::Start(rebuilt) };
                    writer.write_event(event).map_err(xml_err)?;
                } else {
                    writer.write_event(ev[i].clone()).map_err(xml_err)?;
                }
            }
            other => writer.write_event(other.clone()).map_err(xml_err)?,
        }
        i += 1;
    }
    let output = String::from_utf8(writer.into_inner().into_inner()).map_err(xml_err)?;
    Ok(quote_metadata(&output))
}

/// The web sanitizer decodes XML entities before parsing, so JSON metadata uses
/// single-quoted attributes to avoid escaping its double quotes.
fn quote_metadata(svg: &str) -> String {
    const START: &str = "data-text-effects=\"";
    let mut out = String::with_capacity(svg.len());
    let mut rest = svg;
    while let Some(i) = rest.find(START) {
        out.push_str(&rest[..i]);
        let value_start = &rest[i + START.len()..];
        let Some(end) = value_start.find('"') else {
            out.push_str(&rest[i..]);
            return out;
        };
        let value = value_start[..end].replace("&quot;", "\"").replace("&apos;", "'").replace('\'', "&#39;");
        out.push_str("data-text-effects='");
        out.push_str(&value);
        out.push('\'');
        rest = &value_start[end + 1..];
    }
    out.push_str(rest);
    out
}

fn write_text(writer: &mut Writer<Cursor<Vec<u8>>>, text: &[Event<'static>], t: &TextInfo) -> Result<(), SvgEditError> {
    let mut content = String::new();
    for e in text {
        append_content(e, &mut content)?;
    }
    if t.active && !content.is_empty() {
        for effect in t.effects.iter().filter(|e| e.placement != "after" && e.anchor_transform.is_none()) {
            for e in clone_effect(text, effect, &t.id)? {
                writer.write_event(e).map_err(xml_err)?;
            }
        }
    }

    if let Some(Event::Start(s)) = text.first() {
        let mut a = attrs_of(s)?;
        set(&mut a, "data-text-effects", serde_json::to_string(&t.effects).map_err(xml_err)?);
        writer.write_event(Event::Start(start_of("text", &a))).map_err(xml_err)?;
        for e in &text[1..] {
            writer.write_event(e.clone()).map_err(xml_err)?;
        }
    }

    if t.active && !content.is_empty() {
        for effect in t.effects.iter().filter(|e| e.placement == "after" && e.anchor_transform.is_none()) {
            for e in clone_effect(text, effect, &t.id)? {
                writer.write_event(e).map_err(xml_err)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg_edit::{EditOp, apply_edits};
    use serde_json::json;

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
<path id="dark" data-effect-for="effect-1" data-effect-layer="0" data-effect-color="color-3" fill="none" stroke="#2d2a26" d="M0 0H10"/>
<path id="orange" data-effect-for="effect-1" data-effect-layer="1" data-effect-color="color-2" fill="none" stroke="#ffae60" d="M0 0H10"/>
<path id="decoration" fill="#abcdef" d="M50 50H60Z"/>
<text data-slot="sports" data-color="color-1" data-effect-id="effect-1" data-text-effects='[{"order":1,"type":"stroke","color":"#ffae60","width":6.51,"dx":0,"dy":0,"placement":"before","linejoin":"round","colorId":"color-2"},{"order":0,"type":"stroke","color":"#2d2a26","width":17.36,"dx":2,"dy":3,"placement":"before","linejoin":"round","colorId":"color-3"}]' fill="#ffffff" font-family="sans-serif" font-size="40" text-anchor="middle" transform="translate(5 6)"><tspan x="20 30" y="50">AB</tspan></text>
</svg>"##;

    fn edit(svg: &str, ops: serde_json::Value) -> String {
        let ops: Vec<EditOp> = serde_json::from_value(ops).unwrap();
        apply_edits(svg, &ops).unwrap()
    }

    fn tags(svg: &str, name: &str) -> Vec<Attrs> {
        events(svg)
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                Event::Start(s) | Event::Empty(s) if s.name().as_ref() == name => Some(attrs_of(s).unwrap()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn edited_text_replaces_baked_paths_with_ordered_effects() {
        let out = edit(SVG, json!([{"op":"set_text","slot":"sports","text":"JAM & 4"}]));
        assert!(!out.contains("data-effect-for"));
        assert!(out.contains("id=\"decoration\""));
        assert!(!out.contains(">AB<"));
        let texts = tags(&out, "text");
        assert_eq!(texts.len(), 3);
        assert_eq!(get(&texts[0], "stroke"), Some("#2d2a26"));
        assert_eq!(get(&texts[0], "stroke-width"), Some("17.36"));
        assert_eq!(get(&texts[0], "stroke-linejoin"), Some("round"));
        assert_eq!(get(&texts[0], "transform"), Some("translate(2 3) translate(5 6)"));
        assert_eq!(get(&texts[1], "stroke"), Some("#ffae60"));
        assert_eq!(get(&texts[2], "fill"), Some("#ffffff"));
        assert_eq!(get(&texts[2], "data-slot"), Some("sports"));
        for t in &texts[..2] {
            assert_eq!(get(t, "data-slot"), None);
            assert_eq!(get(t, "text-anchor"), Some("middle"));
            assert_eq!(get(t, "paint-order"), Some("stroke fill"));
        }
        assert!(out.contains("data-text-effects='"));
        let fonts = crate::FontRegistry::load(None).svg_db();
        crate::render::rasterize_svg(&out, &fonts, crate::render::FitMode::MaxDim(200)).unwrap();
    }

    #[test]
    fn recoloring_updates_only_the_matching_swatch() {
        let out = edit(SVG, json!([{"op":"set_color","color_id":"color-2","hex":"#00ff00"}]));
        let paths = tags(&out, "path");
        assert_eq!(get(&paths[0], "stroke"), Some("#2d2a26"));
        assert_eq!(get(&paths[1], "stroke"), Some("#00ff00"));
        assert!(!out.contains("data-generated-effect"));

        let edited = edit(out.as_str(), json!([{"op":"set_text","slot":"sports","text":"NEW"}]));
        let texts = tags(&edited, "text");
        assert_eq!(get(&texts[0], "stroke"), Some("#2d2a26"));
        assert_eq!(get(&texts[1], "stroke"), Some("#00ff00"));

        let fill = edit(SVG, json!([{"op":"set_color","color_id":"color-1","hex":"#0000ff"}]));
        assert_eq!(get(&tags(&fill, "path")[1], "stroke"), Some("#ffae60"));
    }

    #[test]
    fn hiding_and_moving_text_also_hides_and_moves_effects() {
        let hidden = edit(SVG, json!([{"op":"set_visibility","target":"sports","visible":false}]));
        assert!(!hidden.contains("data-effect-for"));
        for t in tags(&hidden, "text") {
            assert_eq!(get(&t, "display"), Some("none"));
        }
        let moved = edit(SVG, json!([{"op":"set_transform","target":"sports","dx":10,"dy":0}]));
        assert!(!moved.contains("data-effect-for"));
        for t in tags(&moved, "text") {
            assert!(get(&t, "transform").unwrap().contains("translate(10.000 0.000)"));
        }
    }

    #[test]
    fn masked_text_effects_are_inserted_at_original_paths() {
        let masked = r##"<svg xmlns="http://www.w3.org/2000/svg"><defs><mask id="m"><text data-slot="a" data-effect-id="effect-1" data-text-effects='[{"order":0,"type":"fill","color":"#123456","width":0,"dx":3,"dy":4,"placement":"before","anchorTransform":"matrix(1 0 0 1 0 0)"}]' fill="#ffffff">AB</text></mask></defs><path data-effect-for="effect-1" data-effect-layer="0" data-effect-anchor="1" fill="#123456" d="M0 0H1Z"/><g mask="url(#m)"><rect width="10" height="10"/></g></svg>"##;
        let out = edit(masked, json!([{"op":"set_text","slot":"a","text":"CD"}]));
        let end_mask = out.find("</mask>").unwrap();
        let generated = out.find("<g transform=").unwrap();
        assert!(generated > end_mask);
        assert!(!out.contains("data-effect-for"));
        assert_eq!(tags(&out, "text").len(), 2);
    }

    #[test]
    fn unchanged_and_legacy_text_keep_existing_behavior() {
        let same = edit(SVG, json!([{"op":"set_text","slot":"sports","text":"AB"}]));
        assert!(same.contains("id=\"dark\""));
        assert!(!same.contains("data-generated-effect"));
        let legacy = r#"<svg xmlns="http://www.w3.org/2000/svg"><path d="M0 0H1Z"/><text data-slot="camp">Camp</text></svg>"#;
        let out = edit(legacy, json!([{"op":"set_text","slot":"camp","text":"Crew"}]));
        assert!(out.contains("<path"));
        assert!(out.contains("Crew"));
        assert!(!out.contains("data-generated-effect"));
    }
}
