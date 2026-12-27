use std::collections::HashMap;
use std::io::Cursor;

use quick_xml::events::{BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A single deterministic edit operation applied to a prepared `.editable.svg` template.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum EditOp {
    SetText {
        slot: String,
        text: String,
    },
    SetFont {
        slot: String,
        font_family: String,
        #[serde(default)]
        font_size: Option<f32>,
        #[serde(default)]
        font_weight: Option<String>,
        #[serde(default)]
        font_style: Option<String>,
    },
    SetColor {
        /// Global palette key matching `data-color="<color_id>"`.
        #[serde(default)]
        color_id: Option<String>,
        /// Per-slot key matching `data-slot="<slot>"`.
        #[serde(default)]
        slot: Option<String>,
        /// Replacement hex color (`#RGB` or `#RRGGBB`).
        hex: String,
        /// Optional attribute target (`"fill"` or `"stroke"`, defaults to `"fill"`).
        #[serde(default)]
        attr: Option<String>,
    },
    SetVisibility {
        /// Target matching `data-slot` or `id`.
        target: String,
        visible: bool,
    },
    SetTransform {
        /// Target matching `data-slot` or `id`.
        target: String,
        #[serde(default)]
        dx: f32,
        #[serde(default)]
        dy: f32,
        #[serde(default)]
        scale: Option<f32>,
        #[serde(default)]
        rotation: Option<f32>,
    },
}

/// Command-based undo/redo history for an editing session.
#[derive(Debug, Clone)]
pub struct EditState {
    history: Vec<Vec<EditOp>>,
    cursor: usize,
    revision: u64,
}

impl EditState {
    pub fn new(initial_ops: Vec<EditOp>) -> Self {
        Self { history: vec![initial_ops], cursor: 0, revision: 1 }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn ops(&self) -> &[EditOp] {
        &self.history[self.cursor]
    }

    pub fn can_undo(&self) -> bool {
        self.cursor > 0
    }

    pub fn can_redo(&self) -> bool {
        self.cursor + 1 < self.history.len()
    }

    pub fn apply(&mut self, op: EditOp) -> Result<u64, SvgEditError> {
        validate_op(&op)?;
        let mut next = self.history[self.cursor].clone();
        next.push(op);
        self.history.truncate(self.cursor + 1);
        self.history.push(next);
        self.cursor += 1;
        self.revision += 1;
        Ok(self.revision)
    }

    pub fn undo(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        self.cursor -= 1;
        self.revision += 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        if self.cursor + 1 >= self.history.len() {
            return false;
        }
        self.cursor += 1;
        self.revision += 1;
        true
    }

    pub fn reset(&mut self) -> bool {
        if self.history[self.cursor].is_empty() {
            return false;
        }
        self.history.truncate(self.cursor + 1);
        self.history.push(Vec::new());
        self.cursor += 1;
        self.revision += 1;
        true
    }
}

#[derive(Debug, Error)]
pub enum SvgEditError {
    #[error("invalid edit operation: {0}")]
    InvalidOp(String),
    #[error("invalid SVG XML: {0}")]
    Xml(String),
}

#[derive(Debug, Clone)]
struct FontEdit {
    family: String,
    size: Option<f32>,
    weight: Option<String>,
    style: Option<String>,
}

#[derive(Debug, Clone)]
struct ColorEdit {
    hex: String,
    attr: String,
}

#[derive(Debug, Clone)]
struct TransformEdit {
    dx: f32,
    dy: f32,
    scale: f32,
    rotation: f32,
}

#[derive(Default)]
struct EditPlan {
    text_by_slot: HashMap<String, String>,
    font_by_slot: HashMap<String, FontEdit>,
    color_by_id: HashMap<String, ColorEdit>,
    color_by_slot: HashMap<String, ColorEdit>,
    visibility_by_target: HashMap<String, bool>,
    transform_by_target: HashMap<String, TransformEdit>,
}

/// Validate a single `EditOp` before accepting it into session history.
pub fn validate_op(op: &EditOp) -> Result<(), SvgEditError> {
    match op {
        EditOp::SetText { slot, text } => {
            if slot.trim().is_empty() {
                return Err(SvgEditError::InvalidOp("slot must not be empty".into()));
            }
            if text.len() > 2048 {
                return Err(SvgEditError::InvalidOp("text exceeds 2048 bytes".into()));
            }
        }
        EditOp::SetFont { slot, font_family, font_size, .. } => {
            if slot.trim().is_empty() || font_family.trim().is_empty() {
                return Err(SvgEditError::InvalidOp("slot and font_family must not be empty".into()));
            }
            if let Some(sz) = font_size
                && (!sz.is_finite() || *sz <= 0.0 || *sz > 5000.0)
            {
                return Err(SvgEditError::InvalidOp("font_size out of range".into()));
            }
        }
        EditOp::SetColor { color_id, slot, hex, attr } => {
            if color_id.as_deref().unwrap_or("").trim().is_empty() && slot.as_deref().unwrap_or("").trim().is_empty() {
                return Err(SvgEditError::InvalidOp("set_color requires either color_id or slot".into()));
            }
            normalize_hex(hex)?;
            if let Some(a) = attr
                && !matches!(a.as_str(), "fill" | "stroke")
            {
                return Err(SvgEditError::InvalidOp("color attr must be 'fill' or 'stroke'".into()));
            }
        }
        EditOp::SetVisibility { target, .. } => {
            if target.trim().is_empty() {
                return Err(SvgEditError::InvalidOp("target must not be empty".into()));
            }
        }
        EditOp::SetTransform { target, dx, dy, scale, rotation } => {
            if target.trim().is_empty() {
                return Err(SvgEditError::InvalidOp("target must not be empty".into()));
            }
            let s = scale.unwrap_or(1.0);
            let r = rotation.unwrap_or(0.0);
            if !dx.is_finite() || !dy.is_finite() || !s.is_finite() || !r.is_finite() || s <= 0.01 || s > 50.0 {
                return Err(SvgEditError::InvalidOp("transform values out of range".into()));
            }
        }
    }
    Ok(())
}

/// Normalize `#RGB` or `#RRGGBB` into lowercase `#rrggbb`.
pub fn normalize_hex(raw: &str) -> Result<String, SvgEditError> {
    let trimmed = raw.trim();
    let hex = trimmed.strip_prefix('#').ok_or_else(|| SvgEditError::InvalidOp(format!("invalid hex color: {raw}")))?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(SvgEditError::InvalidOp(format!("invalid hex color: {raw}")));
    }
    match hex.len() {
        3 => {
            let b = hex.as_bytes();
            Ok(format!(
                "#{}{}{}{}{}{}",
                (b[0] as char).to_ascii_lowercase(),
                (b[0] as char).to_ascii_lowercase(),
                (b[1] as char).to_ascii_lowercase(),
                (b[1] as char).to_ascii_lowercase(),
                (b[2] as char).to_ascii_lowercase(),
                (b[2] as char).to_ascii_lowercase()
            ))
        }
        6 => Ok(format!("#{}", hex.to_ascii_lowercase())),
        _ => Err(SvgEditError::InvalidOp(format!("invalid hex color: {raw}"))),
    }
}

fn build_plan(ops: &[EditOp]) -> Result<EditPlan, SvgEditError> {
    let mut plan = EditPlan::default();
    for op in ops {
        validate_op(op)?;
        match op {
            EditOp::SetText { slot, text } => {
                plan.text_by_slot.insert(slot.clone(), text.clone());
            }
            EditOp::SetFont { slot, font_family, font_size, font_weight, font_style } => {
                plan.font_by_slot
                    .insert(slot.clone(), FontEdit { family: font_family.clone(), size: *font_size, weight: font_weight.clone(), style: font_style.clone() });
            }
            EditOp::SetColor { color_id, slot, hex, attr } => {
                let edit = ColorEdit { hex: normalize_hex(hex)?, attr: attr.clone().unwrap_or_else(|| "fill".to_string()) };
                if let Some(cid) = color_id.as_deref().filter(|s| !s.trim().is_empty()) {
                    plan.color_by_id.insert(cid.to_string(), edit.clone());
                }
                if let Some(sl) = slot.as_deref().filter(|s| !s.trim().is_empty()) {
                    plan.color_by_slot.insert(sl.to_string(), edit);
                }
            }
            EditOp::SetVisibility { target, visible } => {
                plan.visibility_by_target.insert(target.clone(), *visible);
            }
            EditOp::SetTransform { target, dx, dy, scale, rotation } => {
                plan.transform_by_target
                    .insert(target.clone(), TransformEdit { dx: *dx, dy: *dy, scale: scale.unwrap_or(1.0), rotation: rotation.unwrap_or(0.0) });
            }
        }
    }
    Ok(plan)
}

struct ActiveTextSlot {
    depth: usize,
    replacement: Option<String>,
    written: bool,
    has_font_override: bool,
}

/// Apply structured Jam 4 Apparel template edits to a prepared `.editable.svg`.
pub fn apply_edits(base_svg: &str, ops: &[EditOp]) -> Result<String, SvgEditError> {
    let edited = apply_base_edits(base_svg, ops)?;
    if ops.is_empty() || !base_svg.contains("data-text-effects") {
        return Ok(edited);
    }
    let plan = build_plan(ops)?;
    let mut edits = crate::text_effects::EffectEdits {
        text: plan.text_by_slot.clone(),
        fonts: plan.font_by_slot.keys().cloned().collect(),
        moved_or_hidden: plan.visibility_by_target.keys().chain(plan.transform_by_target.keys()).cloned().collect(),
        ..Default::default()
    };
    edits.colors = plan.color_by_id.iter().map(|(k, v)| (k.clone(), v.hex.clone())).collect();
    edits.slot_strokes = plan.color_by_slot.iter().filter(|(_, v)| v.attr == "stroke").map(|(k, v)| (k.clone(), v.hex.clone())).collect();
    crate::text_effects::apply(base_svg, edited, &edits)
}

fn apply_base_edits(base_svg: &str, ops: &[EditOp]) -> Result<String, SvgEditError> {
    if ops.is_empty() {
        return Ok(base_svg.to_string());
    }
    let plan = build_plan(ops)?;

    let mut reader = Reader::from_str(base_svg);
    reader.config_mut().trim_text(false);
    let mut writer = Writer::new(Cursor::new(Vec::with_capacity(base_svg.len() + 256)));

    let mut depth = 0usize;
    let mut active_text: Option<ActiveTextSlot> = None;
    let artwork = if plan.visibility_by_target.keys().any(|k| k.starts_with(crate::artwork_layers::PREFIX)) {
        Some(crate::artwork_layers::plan(base_svg)?)
    } else {
        None
    };
    let mut tracker = crate::artwork_layers::Tracker::default();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                depth += 1;
                let tag = e.name().as_ref().to_string();
                let (mut attrs, slot, color_id, elem_id) = collect_attrs(&e)?;
                let artwork_key = if artwork.is_some() { tracker.enter(&tag, &attrs, true) } else { None };
                apply_element_attrs(&plan, &mut attrs, slot.as_deref(), color_id.as_deref(), elem_id.as_deref());
                if let Some(visible) =
                    artwork_key.as_ref().and_then(|key| artwork.as_ref()?.mapping.get(key)).and_then(|layer| plan.visibility_by_target.get(layer))
                {
                    crate::artwork_layers::set_visibility(&mut attrs, *visible);
                }

                if tag == "text"
                    && let Some(sl) = slot.as_deref()
                    && (plan.text_by_slot.contains_key(sl) || plan.font_by_slot.contains_key(sl))
                {
                    active_text = Some(ActiveTextSlot {
                        depth,
                        replacement: plan.text_by_slot.get(sl).cloned(),
                        written: false,
                        has_font_override: plan.font_by_slot.contains_key(sl),
                    });
                } else if tag == "tspan"
                    && let Some(active) = active_text.as_mut()
                {
                    if active.has_font_override {
                        attrs.retain(|(k, _)| k != "font-family");
                    }
                    if active.replacement.is_some() {
                        collapse_tspan_x_list(&mut attrs);
                    }
                }

                let start = rebuild_start(&tag, &attrs);
                writer.write_event(Event::Start(start)).map_err(|err| SvgEditError::Xml(err.to_string()))?;
            }
            Ok(Event::Empty(e)) => {
                let tag = e.name().as_ref().to_string();
                let (mut attrs, slot, color_id, elem_id) = collect_attrs(&e)?;
                let artwork_key = if artwork.is_some() { tracker.enter(&tag, &attrs, false) } else { None };
                apply_element_attrs(&plan, &mut attrs, slot.as_deref(), color_id.as_deref(), elem_id.as_deref());
                if let Some(visible) =
                    artwork_key.as_ref().and_then(|key| artwork.as_ref()?.mapping.get(key)).and_then(|layer| plan.visibility_by_target.get(layer))
                {
                    crate::artwork_layers::set_visibility(&mut attrs, *visible);
                }
                let empty = rebuild_start(&tag, &attrs);
                writer.write_event(Event::Empty(empty)).map_err(|err| SvgEditError::Xml(err.to_string()))?;
            }
            Ok(Event::Text(t)) => {
                if let Some(active) = active_text.as_mut()
                    && let Some(replacement) = active.replacement.as_deref()
                {
                    if !active.written {
                        active.written = true;
                        writer.write_event(Event::Text(BytesText::new(replacement))).map_err(|err| SvgEditError::Xml(err.to_string()))?;
                    }
                    continue;
                }
                writer.write_event(Event::Text(t)).map_err(|err| SvgEditError::Xml(err.to_string()))?;
            }
            Ok(Event::End(e)) => {
                if artwork.is_some() {
                    tracker.leave();
                }
                if let Some(active) = active_text.as_ref()
                    && active.depth == depth
                {
                    if let Some(replacement) = active.replacement.as_deref()
                        && !active.written
                    {
                        writer.write_event(Event::Text(BytesText::new(replacement))).map_err(|err| SvgEditError::Xml(err.to_string()))?;
                    }
                    active_text = None;
                }
                depth = depth.saturating_sub(1);
                writer.write_event(Event::End(e)).map_err(|err| SvgEditError::Xml(err.to_string()))?;
            }
            Ok(Event::Eof) => break,
            Ok(other) => {
                writer.write_event(other).map_err(|err| SvgEditError::Xml(err.to_string()))?;
            }
            Err(err) => return Err(SvgEditError::Xml(err.to_string())),
        }
    }

    let bytes = writer.into_inner().into_inner();
    String::from_utf8(bytes).map_err(|err| SvgEditError::Xml(err.to_string()))
}

type AttrList = Vec<(String, String)>;
type CollectedAttrs = (AttrList, Option<String>, Option<String>, Option<String>);

fn collect_attrs(e: &BytesStart<'_>) -> Result<CollectedAttrs, SvgEditError> {
    let mut attrs = Vec::new();
    let mut slot = None;
    let mut color_id = None;
    let mut elem_id = None;

    for raw in e.attributes() {
        let attr = raw.map_err(|err| SvgEditError::Xml(err.to_string()))?;
        let key = attr.key.as_ref().to_string();
        let val = attr.normalized_value(quick_xml::XmlVersion::default()).map_err(|err| SvgEditError::Xml(err.to_string()))?.into_owned();
        if key == "data-slot" {
            slot = Some(val.clone());
        } else if key == "data-color" {
            color_id = Some(val.clone());
        } else if key == "id" {
            elem_id = Some(val.clone());
        }
        attrs.push((key, val));
    }

    Ok((attrs, slot, color_id, elem_id))
}

fn apply_element_attrs(plan: &EditPlan, attrs: &mut AttrList, slot: Option<&str>, color_id: Option<&str>, elem_id: Option<&str>) {
    // 1. Global palette color override via data-color
    if let Some(cid) = color_id
        && let Some(cedit) = plan.color_by_id.get(cid)
    {
        set_color_attr(attrs, &cedit.attr, &cedit.hex);
    }

    // 2. Per-slot color override via data-slot (takes precedence over global palette)
    if let Some(sl) = slot
        && let Some(cedit) = plan.color_by_slot.get(sl)
    {
        set_color_attr(attrs, &cedit.attr, &cedit.hex);
    }

    // 3. Per-slot font override
    if let Some(sl) = slot
        && let Some(fedit) = plan.font_by_slot.get(sl)
    {
        set_attr(attrs, "font-family", &fedit.family);
        if let Some(sz) = fedit.size {
            set_attr(attrs, "font-size", &format!("{sz:.2}"));
        }
        if let Some(w) = fedit.weight.as_deref() {
            set_attr(attrs, "font-weight", w);
        }
        if let Some(st) = fedit.style.as_deref() {
            set_attr(attrs, "font-style", st);
        }
    }

    // 4. Visibility & transform by data-slot or id
    let target_key = slot
        .filter(|s| plan.visibility_by_target.contains_key(*s) || plan.transform_by_target.contains_key(*s))
        .or_else(|| elem_id.filter(|id| plan.visibility_by_target.contains_key(*id) || plan.transform_by_target.contains_key(*id)));

    if let Some(target) = target_key {
        if let Some(&visible) = plan.visibility_by_target.get(target)
            && !target.starts_with(crate::artwork_layers::PREFIX)
        {
            if visible {
                attrs.retain(|(k, _)| k != "display" && k != "visibility");
            } else {
                set_attr(attrs, "display", "none");
                set_attr(attrs, "visibility", "hidden");
            }
        }
        if let Some(tr) = plan.transform_by_target.get(target) {
            let prefix = format_transform(tr);
            if !prefix.is_empty() {
                if let Some((_, existing)) = attrs.iter_mut().find(|(k, _)| k == "transform") {
                    *existing = format!("{prefix} {existing}");
                } else {
                    attrs.push(("transform".to_string(), prefix));
                }
            }
        }
    }
}

fn format_transform(tr: &TransformEdit) -> String {
    let mut parts = Vec::new();
    if tr.dx.abs() > 1e-4 || tr.dy.abs() > 1e-4 {
        parts.push(format!("translate({:.3} {:.3})", tr.dx, tr.dy));
    }
    if tr.rotation.abs() > 1e-4 {
        parts.push(format!("rotate({:.3})", tr.rotation));
    }
    if (tr.scale - 1.0).abs() > 1e-4 {
        parts.push(format!("scale({:.4})", tr.scale));
    }
    parts.join(" ")
}

fn set_attr(attrs: &mut AttrList, key: &str, value: &str) {
    if let Some((_, existing)) = attrs.iter_mut().find(|(k, _)| k == key) {
        *existing = value.to_string();
    } else {
        attrs.push((key.to_string(), value.to_string()));
    }
}

fn set_color_attr(attrs: &mut AttrList, attr_name: &str, hex: &str) {
    set_attr(attrs, attr_name, hex);
    if let Some((_, style)) = attrs.iter_mut().find(|(k, _)| k == "style") {
        let mut updated = Vec::new();
        for decl in style.split(';') {
            let trimmed = decl.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some((prop, _)) = trimmed.split_once(':')
                && prop.trim().eq_ignore_ascii_case(attr_name)
            {
                updated.push(format!("{attr_name}:{hex}"));
                continue;
            }
            updated.push(trimmed.to_string());
        }
        *style = updated.join(";");
    }
}

/// Illustrator/pdf2svg exports per-character `x="105.89 172.51 244.34 ..."` lists on `<tspan>`.
/// When replacing text content, collapse to the starting x anchor so the new text flows naturally.
fn collapse_tspan_x_list(attrs: &mut AttrList) {
    if let Some((_, val)) = attrs.iter_mut().find(|(k, _)| k == "x")
        && let Some(first) = val.split_whitespace().next()
        && val.contains(char::is_whitespace)
    {
        *val = first.to_string();
    }
}

fn rebuild_start(tag: &str, attrs: &[(String, String)]) -> BytesStart<'static> {
    let mut elem = BytesStart::new(tag.to_string());
    for (k, v) in attrs {
        elem.push_attribute((k.as_str(), v.as_str()));
    }
    elem
}
