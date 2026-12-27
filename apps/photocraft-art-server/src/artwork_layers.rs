//! Customer-facing artwork layers derived from the original prepared SVG.
//! Existing templates are mostly flattened into one generic Illustrator layer,
//! so graphics are grouped by their original paint without changing stored files.

use std::collections::HashMap;

use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use serde::{Deserialize, Serialize};

use crate::svg_edit::SvgEditError;

pub const PREFIX: &str = "artwork:";
const MAX_LAYERS: usize = 8;
const IMAGES: &str = "artwork:images";
const OTHER: &str = "artwork:other";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ArtworkLayer {
    pub id: String,
    pub label: String,
    pub colors: Vec<String>,
    pub color_ids: Vec<String>,
}

#[derive(Default, Clone)]
struct Context {
    excluded: bool,
    fill: Option<String>,
    stroke: Option<String>,
}

#[derive(Default)]
pub(crate) struct Tracker {
    stack: Vec<Context>,
}

fn get<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

fn style_value<'a>(attrs: &'a [(String, String)], key: &str) -> Option<&'a str> {
    get(attrs, "style")?.split(';').rev().find_map(|decl| {
        let (k, v) = decl.split_once(':')?;
        k.trim().eq_ignore_ascii_case(key).then(|| v.trim())
    })
}

fn normalize(raw: &str) -> String {
    let value = raw.trim().to_ascii_lowercase();
    if let Some(hex) = value.strip_prefix('#')
        && hex.len() == 3
        && hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return format!("#{}", hex.chars().flat_map(|c| [c, c]).collect::<String>());
    }
    match value.as_str() {
        "white" => "#ffffff".into(),
        "black" => "#000000".into(),
        _ => value,
    }
}

fn inherited(attrs: &[(String, String)], key: &str, parent: &Option<String>) -> Option<String> {
    match style_value(attrs, key).or_else(|| get(attrs, key)) {
        Some(v) if v != "inherit" => Some(normalize(v)),
        _ => parent.clone(),
    }
}

fn excluded_element(tag: &str, attrs: &[(String, String)]) -> bool {
    matches!(
        tag,
        "defs"
            | "clippath"
            | "mask"
            | "pattern"
            | "symbol"
            | "marker"
            | "metadata"
            | "title"
            | "desc"
            | "style"
            | "filter"
            | "lineargradient"
            | "radialgradient"
            | "text"
            | "tspan"
            | "textpath"
    ) || attrs.iter().any(|(k, v)| {
        matches!(k.as_str(), "data-slot" | "data-effect-for" | "data-slot-effect-for" | "data-generated-effect" | "data-effect-id")
            || (k == "data-manual" && v == "curved-text")
    })
}

fn is_painted(value: Option<&str>) -> bool {
    value.is_some_and(|v| !matches!(v, "" | "none" | "transparent"))
}

fn paint_key(paint: &str) -> String {
    if is_hex(paint) { format!("artwork:color:{paint}") } else { IMAGES.to_string() }
}

fn is_hex(value: &str) -> bool {
    value.len() == 7 && value.starts_with('#') && value.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
}

impl Tracker {
    pub(crate) fn enter(&mut self, tag: &str, attrs: &[(String, String)], push: bool) -> Option<String> {
        let parent = self.stack.last().cloned().unwrap_or_default();
        let tag = tag.rsplit(':').next().unwrap_or(tag).to_ascii_lowercase();
        let ctx = Context {
            excluded: parent.excluded || excluded_element(&tag, attrs),
            fill: inherited(attrs, "fill", &parent.fill),
            stroke: inherited(attrs, "stroke", &parent.stroke),
        };
        let key = if ctx.excluded { None } else { shape_key(&tag, &ctx) };
        if push {
            self.stack.push(ctx);
        }
        key
    }

    pub(crate) fn leave(&mut self) {
        self.stack.pop();
    }
}

fn shape_key(tag: &str, ctx: &Context) -> Option<String> {
    if matches!(tag, "image" | "use") {
        return Some(IMAGES.to_string());
    }
    if !matches!(tag, "path" | "rect" | "circle" | "ellipse" | "polygon" | "polyline" | "line") {
        return None;
    }
    let fill = ctx.fill.as_deref().unwrap_or("#000000");
    if tag != "line" && is_painted(Some(fill)) {
        return Some(paint_key(fill));
    }
    let stroke = ctx.stroke.as_deref();
    if is_painted(stroke) {
        return stroke.map(paint_key);
    }
    None
}

fn read_attrs(e: &BytesStart<'_>) -> Result<Vec<(String, String)>, SvgEditError> {
    e.attributes()
        .map(|raw| {
            let attr = raw.map_err(|err| SvgEditError::Xml(err.to_string()))?;
            let key = attr.key.as_ref().to_string();
            let value = attr.normalized_value(quick_xml::XmlVersion::default()).map_err(|err| SvgEditError::Xml(err.to_string()))?.into_owned();
            Ok((key, value))
        })
        .collect()
}

struct Group {
    layer: ArtworkLayer,
    count: usize,
}

fn add_unique(values: &mut Vec<String>, value: &str) {
    if !values.iter().any(|v| v == value) {
        values.push(value.to_string());
    }
}

fn collect_groups(svg: &str) -> Result<Vec<Group>, SvgEditError> {
    let mut reader = Reader::from_str(svg);
    let mut tracker = Tracker::default();
    let mut groups: Vec<Group> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    loop {
        let event = reader.read_event().map_err(|err| SvgEditError::Xml(err.to_string()))?;
        let (e, push) = match &event {
            Event::Start(e) => (e, true),
            Event::Empty(e) => (e, false),
            Event::End(_) => {
                tracker.leave();
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        let attrs = read_attrs(e)?;
        let tag = e.name().as_ref().to_string();
        let Some(key) = tracker.enter(&tag, &attrs, push) else { continue };
        let i = *index.entry(key.clone()).or_insert_with(|| {
            let colors = key.strip_prefix("artwork:color:").map(|c| vec![c.to_string()]).unwrap_or_default();
            groups.push(Group { layer: ArtworkLayer { id: key, label: String::new(), colors, color_ids: Vec::new() }, count: 0 });
            groups.len() - 1
        });
        groups[i].count += 1;
        if let Some(cid) = get(&attrs, "data-color") {
            add_unique(&mut groups[i].layer.color_ids, cid);
        }
    }
    Ok(groups)
}

fn color_name(hex: &str) -> &'static str {
    let n = u32::from_str_radix(hex.trim_start_matches('#'), 16).unwrap_or(0);
    let r = f32::from(((n >> 16) & 255) as u8) / 255.0;
    let g = f32::from(((n >> 8) & 255) as u8) / 255.0;
    let b = f32::from((n & 255) as u8) / 255.0;
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let delta = max - min;
    let light = (max + min) / 2.0;
    if light >= 0.94 {
        return "White";
    }
    if light <= 0.12 {
        return "Black";
    }
    if delta < 0.10 {
        return if light < 0.25 {
            "Dark gray"
        } else if light > 0.75 {
            "Light gray"
        } else {
            "Gray"
        };
    }
    let hue = if max == r {
        60.0 * ((g - b) / delta).rem_euclid(6.0)
    } else if max == g {
        60.0 * ((b - r) / delta + 2.0)
    } else {
        60.0 * ((r - g) / delta + 4.0)
    };
    hue_name(hue, light)
}

fn hue_name(hue: f32, light: f32) -> &'static str {
    match hue {
        h if !(15.0..345.0).contains(&h) => "Red",
        h if h < 45.0 => {
            if light < 0.35 {
                "Brown"
            } else {
                "Orange"
            }
        }
        h if h < 70.0 => "Yellow",
        h if h < 165.0 => "Green",
        h if h < 195.0 => "Teal",
        h if h < 255.0 => {
            if light < 0.25 {
                "Navy"
            } else {
                "Blue"
            }
        }
        h if h < 290.0 => "Purple",
        _ => "Pink",
    }
}

fn label_layers(layers: &mut [ArtworkLayer]) {
    let mut names = Vec::new();
    for layer in layers.iter() {
        let name = if layer.id == IMAGES {
            "Images and patterns".to_string()
        } else if layer.id == OTHER {
            "Other artwork details".to_string()
        } else {
            format!("{} artwork", color_name(&layer.colors[0]))
        };
        names.push(name);
    }
    for (i, layer) in layers.iter_mut().enumerate() {
        let duplicates = names.iter().filter(|n| **n == names[i]).count();
        if duplicates > 1 {
            let number = names[..=i].iter().filter(|n| **n == names[i]).count();
            layer.label = format!("{} {}", names[i], number);
        } else {
            layer.label = names[i].clone();
        }
    }
}

pub(crate) struct ArtworkPlan {
    pub layers: Vec<ArtworkLayer>,
    pub mapping: HashMap<String, String>,
}

pub(crate) fn plan(svg: &str) -> Result<ArtworkPlan, SvgEditError> {
    let mut groups = collect_groups(svg)?;
    // Stable sort preserves document order when element counts are equal.
    groups.sort_by_key(|g| std::cmp::Reverse(g.count));
    let mut mapping = HashMap::new();
    let mut layers = Vec::new();
    let overflow = groups.len() > MAX_LAYERS;
    let mut other = ArtworkLayer { id: OTHER.into(), label: String::new(), colors: Vec::new(), color_ids: Vec::new() };
    for (i, group) in groups.into_iter().enumerate() {
        if overflow && i >= MAX_LAYERS - 1 {
            mapping.insert(group.layer.id, OTHER.to_string());
            for c in &group.layer.colors {
                add_unique(&mut other.colors, c);
            }
            for c in &group.layer.color_ids {
                add_unique(&mut other.color_ids, c);
            }
        } else {
            mapping.insert(group.layer.id.clone(), group.layer.id.clone());
            layers.push(group.layer);
        }
    }
    if overflow {
        layers.push(other);
    }
    label_layers(&mut layers);
    Ok(ArtworkPlan { layers, mapping })
}

/// List up to eight artwork layers without exposing SVG source or text effects.
pub fn list_artwork_layers(svg: &str) -> Result<Vec<ArtworkLayer>, SvgEditError> {
    plan(svg).map(|p| p.layers)
}

pub(crate) fn set_visibility(attrs: &mut Vec<(String, String)>, visible: bool) {
    // Every edit starts from the base SVG, so showing a layer restores its original state.
    if visible {
        return;
    }
    for (key, value) in [("display", "none"), ("visibility", "hidden")] {
        if let Some((_, existing)) = attrs.iter_mut().find(|(k, _)| k == key) {
            *existing = value.to_string();
        } else {
            attrs.push((key.to_string(), value.to_string()));
        }
    }
    if let Some((_, style)) = attrs.iter_mut().find(|(k, _)| k == "style") {
        let mut declarations: Vec<String> = style
            .split(';')
            .map(str::trim)
            .filter(|d| !d.is_empty())
            .filter(|d| {
                let key = d.split(':').next().unwrap_or("").trim();
                !key.eq_ignore_ascii_case("display") && !key.eq_ignore_ascii_case("visibility")
            })
            .map(str::to_string)
            .collect();
        declarations.push("display:none;visibility:hidden".to_string());
        *style = declarations.join(";");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::svg_edit::{EditOp, EditState, apply_edits};
    use serde_json::json;

    const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="200" height="100" viewBox="0 0 200 100">
<defs><clipPath id="clip"><path id="clip-path" fill="#ffae60" d="M0 0H200V100H0Z"/></clipPath><mask id="mask"><rect id="mask-rect" fill="#123456" width="200" height="100"/></mask></defs>
<g>
<path id="orange" fill="#ffae60" data-color="color-2" d="M0 0H40V40H0Z"/>
<g fill="#FFAE60" clip-path="url(#clip)"><path id="inherited" d="M45 0H60V40H45Z"/></g>
<path id="stroke" fill="none" stroke="#ffae60" d="M65 0H80V40"/>
<path id="blue" fill="#0076a9" data-color="color-3" mask="url(#mask)" d="M0 60H40V100H0Z"/>
<path id="outline" data-effect-for="effect-1" data-effect-layer="0" fill="none" stroke="#ffae60" d="M100 20H180"/>
<path id="legacy-outline" data-slot-effect-for="sports" fill="#abcdef" d="M100 20H180"/>
<g data-manual="curved-text"><text id="curved" fill="#ffae60" x="100" y="90">C</text></g>
<text id="title" data-slot="sports" data-color="color-2" data-effect-id="effect-1" data-text-effects='[{"order":0,"type":"stroke","color":"#ffae60","width":3,"placement":"before","colorId":"color-2"}]' fill="#ffae60" font-size="20" x="100" y="50">SPORTS</text>
<image id="image" width="10" height="10"/>
</g>
</svg>"##;

    fn ops(v: serde_json::Value) -> Vec<EditOp> {
        serde_json::from_value(v).unwrap()
    }

    fn elements(svg: &str) -> Vec<(String, Vec<(String, String)>)> {
        let mut reader = Reader::from_str(svg);
        let mut out = Vec::new();
        loop {
            match reader.read_event().unwrap() {
                Event::Start(e) | Event::Empty(e) => out.push((e.name().as_ref().to_string(), read_attrs(&e).unwrap())),
                Event::Eof => break,
                _ => {}
            }
        }
        out
    }

    fn hidden(svg: &str, id: &str) -> bool {
        let all = elements(svg);
        let (_, a) = all.iter().find(|(_, a)| get(a, "id") == Some(id)).unwrap();
        get(a, "display") == Some("none")
    }

    #[test]
    fn lists_only_rendered_artwork_grouped_by_paint() {
        let layers = list_artwork_layers(SVG).unwrap();
        assert_eq!(layers.len(), 3);
        assert_eq!(layers[0].id, "artwork:color:#ffae60");
        assert_eq!(layers[0].label, "Orange artwork");
        assert_eq!(layers[0].color_ids, vec!["color-2"]);
        assert_eq!(layers[1].id, "artwork:color:#0076a9");
        assert_eq!(layers[2].id, "artwork:images");
        assert!(list_artwork_layers(r#"<svg><text data-slot="a">Only text</text></svg>"#).unwrap().is_empty());
    }

    #[test]
    fn hiding_artwork_preserves_text_effects_and_definitions() {
        let out = apply_edits(SVG, &ops(json!([{"op":"set_visibility","target":"artwork:color:#ffae60","visible":false}]))).unwrap();
        for id in ["orange", "inherited", "stroke"] {
            assert!(hidden(&out, id), "{id} should be hidden");
        }
        for id in ["blue", "outline", "legacy-outline", "curved", "title", "clip-path", "mask-rect", "image"] {
            assert!(!hidden(&out, id), "{id} should remain visible");
        }
        assert!(!out.contains("data-generated-effect"));
    }

    #[test]
    fn artwork_and_text_visibility_are_independent_after_recoloring() {
        let out = apply_edits(
            SVG,
            &ops(json!([
                {"op":"set_color","color_id":"color-2","hex":"#00ff00"},
                {"op":"set_text","slot":"sports","text":"JAM 4"},
                {"op":"set_visibility","target":"artwork:color:#ffae60","visible":false}
            ])),
        )
        .unwrap();
        assert!(hidden(&out, "orange"));
        assert!(!hidden(&out, "title"));
        assert!(out.contains("JAM 4"));
        assert!(out.contains("data-generated-effect"));
        for (_, a) in elements(&out) {
            if get(&a, "data-generated-effect").is_some() {
                assert_ne!(get(&a, "display"), Some("none"));
            }
        }
        let text_hidden = apply_edits(
            SVG,
            &ops(json!([
                {"op":"set_visibility","target":"sports","visible":false},
                {"op":"set_visibility","target":"artwork:color:#0076a9","visible":false}
            ])),
        )
        .unwrap();
        assert!(hidden(&text_hidden, "title"));
        assert!(hidden(&text_hidden, "blue"));
        assert!(!hidden(&text_hidden, "orange"));
        assert!(!text_hidden.contains("id=\"outline\""));
    }

    #[test]
    fn history_restores_artwork_and_original_visibility() {
        let mut state = EditState::new(Vec::new());
        state.apply(EditOp::SetVisibility { target: "artwork:color:#ffae60".into(), visible: false }).unwrap();
        assert!(hidden(&apply_edits(SVG, state.ops()).unwrap(), "orange"));
        assert!(state.undo());
        assert_eq!(apply_edits(SVG, state.ops()).unwrap(), SVG);
        assert!(state.redo());
        assert!(hidden(&apply_edits(SVG, state.ops()).unwrap(), "orange"));
        assert!(state.reset());
        assert_eq!(apply_edits(SVG, state.ops()).unwrap(), SVG);

        let original = r##"<svg><path id="a" fill="#f00" display="none"/><path id="b" fill="#f00" style="display:inline;opacity:.5"/></svg>"##;
        let shown = apply_edits(original, &ops(json!([{"op":"set_visibility","target":"artwork:color:#ff0000","visible":true}]))).unwrap();
        assert!(hidden(&shown, "a"));
        let out = apply_edits(original, &ops(json!([{"op":"set_visibility","target":"artwork:color:#ff0000","visible":false}]))).unwrap();
        assert!(out.contains("opacity:.5;display:none;visibility:hidden"));
    }

    #[test]
    fn many_colors_are_combined_into_eight_layers() {
        let mut svg = String::from("<svg>");
        for i in 0..12 {
            svg.push_str(&format!(r##"<path id="p{i}" fill="#0000{i:02x}" d="M0 0H1V1Z"/>"##));
        }
        svg.push_str("</svg>");
        let layers = list_artwork_layers(&svg).unwrap();
        assert_eq!(layers.len(), 8);
        assert_eq!(layers[7].id, "artwork:other");
        let out = apply_edits(&svg, &ops(json!([{"op":"set_visibility","target":"artwork:other","visible":false}]))).unwrap();
        for i in 0..12 {
            assert_eq!(hidden(&out, &format!("p{i}")), i >= 7);
        }
        let labels: std::collections::HashSet<_> = layers.iter().map(|l| &l.label).collect();
        assert_eq!(labels.len(), layers.len());
    }
}
