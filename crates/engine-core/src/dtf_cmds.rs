//! Image › DTF Spot Channel, and the built-in Actions preset "DTF".
//!
//! A direct-to-film print file needs a spot channel of the artwork, shrunk by a pixel so the
//! white underbase does not peek past the colour. Photoshop's recorded action loads transparency,
//! contracts by 1px without treating the canvas edge as a selection edge, then makes a spot
//! channel named "Spot Color 1" (RGB red, solidity 60). [`run`] does that as one history step.
//! The Actions panel preset is that same command, filed in the action set "DTF", so the step's
//! numbers and text can be edited. The last successful settings are stored with the other
//! remembered dialogs and become the next dialog's defaults and, while the preset is still that
//! one step, the values Play uses.

use std::sync::Arc;

use photocraft_algo::selection::{self as sel, SelectionMode};
use photocraft_color::{Color, PixelFormat};
use photocraft_doc::{AlphaChannel, Document, LayerId};
use photocraft_geom::{Rect, TILE_SIZE};
use photocraft_raster::Surface;
use serde_json::{Value, json};

use crate::actions_cmds::{Action, ActionStep, ActionsExt};
use crate::commands::CommandSpec;
use crate::{EngineError, Result, Session};

/// Name of the built-in action in the Actions panel.
pub const ACTION_NAME: &str = "DTF";
/// Action set the built-in action is filed under.
pub const SET_NAME: &str = "DTF";
/// `source` value: transparency of the active layer.
pub const SOURCE_LAYER: &str = "layer";
/// `source` value: alpha of the composite of every visible layer.
pub const SOURCE_COMPOSITE: &str = "composite";
/// Contract radius, in pixels. `0` keeps the transparency mask as it is.
pub const DEFAULT_CONTRACT: f32 = 1.0;
pub const DEFAULT_NAME: &str = "Spot Color 1";
pub const DEFAULT_COLOR: &str = "#ff0000";
/// Solidity on Photoshop's 0..100 scale. Stored on the channel as a 0..1 fraction.
pub const DEFAULT_SOLIDITY: f64 = 60.0;

const CMD: &str = "image.dtf";
const MAX_CONTRACT: f32 = 500.0;
const MAX_NAME_CHARS: usize = 256;

fn bad(msg: impl Into<String>) -> EngineError {
    EngineError::BadParams { cmd: CMD.into(), msg: msg.into() }
}

fn enabled(s: &Session) -> std::result::Result<(), String> {
    s.active().map(|_| ()).ok_or_else(|| "no document open".into())
}

fn number(p: &Value, key: &str) -> Result<Option<f64>> {
    match p.get(key) {
        None => Ok(None),
        Some(Value::Number(n)) => {
            let v = n.as_f64().filter(|v| v.is_finite()).ok_or_else(|| bad(format!("`{key}` is not a usable number")))?;
            Ok(Some(v))
        }
        Some(_) => Err(bad(format!("`{key}` must be a number"))),
    }
}

fn flag(p: &Value, key: &str, default: bool) -> Result<bool> {
    match p.get(key) {
        None => Ok(default),
        Some(Value::Bool(v)) => Ok(*v),
        Some(_) => Err(bad(format!("`{key}` must be true or false"))),
    }
}

/// `#rrggbb`, or a JSON array of three components. Components above 1 are 0..255.
fn color_of(p: &Value) -> Result<Color> {
    match p.get("color") {
        None => Ok(Color::rgb(1.0, 0.0, 0.0)),
        Some(Value::String(s)) => {
            let c = crate::commands::parse_hex(s).ok_or_else(|| bad("color must be #rrggbb"))?;
            Ok(Color::rgb(c[0], c[1], c[2]))
        }
        Some(Value::Array(a)) if a.len() >= 3 => {
            let mut v = [0.0f32; 3];
            for (i, slot) in v.iter_mut().enumerate() {
                let n = a.get(i).and_then(Value::as_f64).filter(|n| n.is_finite()).ok_or_else(|| bad("color components must be numbers"))?;
                *slot = n as f32;
            }
            if v.iter().any(|c| *c > 1.0) {
                if v.iter().any(|c| !(0.0..=255.0).contains(c)) {
                    return Err(bad("color components must be 0..1 or 0..255"));
                }
                v = v.map(|c| c / 255.0);
            } else if v.iter().any(|c| *c < 0.0) {
                return Err(bad("color components must be 0..1 or 0..255"));
            }
            Ok(Color::rgb(v[0], v[1], v[2]))
        }
        Some(_) => Err(bad("color must be #rrggbb or [r, g, b]")),
    }
}

fn name_of(p: &Value) -> Result<String> {
    match p.get("name") {
        None => Ok(DEFAULT_NAME.to_string()),
        Some(Value::String(s)) if s.is_empty() => Err(bad("name must not be empty")),
        Some(Value::String(s)) if s.chars().count() > MAX_NAME_CHARS => Err(bad(format!("name must be at most {MAX_NAME_CHARS} characters"))),
        Some(Value::String(s)) => Ok(s.clone()),
        Some(_) => Err(bad("name must be a string")),
    }
}

fn source_of(p: &Value) -> Result<bool> {
    match p.get("source") {
        None => Ok(false),
        Some(Value::String(s)) if s == SOURCE_LAYER => Ok(false),
        Some(Value::String(s)) if s == SOURCE_COMPOSITE => Ok(true),
        Some(_) => Err(bad("source must be \"layer\" or \"composite\"")),
    }
}

fn hex_color(color: Color) -> String {
    let [r, g, b] = color.to_rgb();
    let byte = |c: f32| (c.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", byte(r), byte(g), byte(b))
}

/// The dialog and the built-in action start from these values.
pub fn default_params() -> Value {
    json!({
        "source": SOURCE_LAYER,
        "contract": DEFAULT_CONTRACT,
        "name": DEFAULT_NAME,
        "color": DEFAULT_COLOR,
        "solidity": DEFAULT_SOLIDITY,
        "applyAtCanvasBounds": false,
    })
}

/// Fields for the Image › DTF Spot Channel dialog, prefilled from the last successful run.
pub fn dialog_fields(saved: Option<&Value>) -> Value {
    let mut fields = default_params();
    if let Some(saved) = saved.and_then(Value::as_object)
        && let Some(fields_obj) = fields.as_object_mut()
    {
        for (key, value) in saved {
            if key.starts_with("__") {
                continue;
            }
            fields_obj.insert(key.clone(), value.clone());
        }
        let source = fields_obj.get("source").and_then(Value::as_str).unwrap_or("");
        if source != SOURCE_LAYER && source != SOURCE_COMPOSITE {
            fields_obj.insert("source".into(), json!(SOURCE_LAYER));
        }
        if !fields_obj.get("applyAtCanvasBounds").is_some_and(Value::is_boolean) {
            fields_obj.insert("applyAtCanvasBounds".into(), json!(false));
        }
    }
    fields
}

fn too_large() -> EngineError {
    bad("the selection is too large to modify")
}

/// Where the transparency comes from. Each read covers only the rows one strip needs, so a long
/// gang sheet never holds a full-canvas float mask.
enum AlphaSource<'a> {
    /// A layer without pixels (an adjustment or fill) covers the canvas.
    Solid,
    /// The active layer's transparency: 0 where it is clear.
    Layer(&'a Surface),
    /// Alpha of every visible layer composited. Hidden layers are left out.
    Composite(&'a Document),
}

impl AlphaSource<'_> {
    fn of<'a>(doc: &'a Document, active: Option<LayerId>, composite: bool) -> Result<AlphaSource<'a>> {
        if composite {
            return Ok(AlphaSource::Composite(doc));
        }
        let id = active.ok_or_else(|| EngineError::Other("transparency needs a layer".into()))?;
        let layer = doc.layer(id).ok_or(EngineError::NoLayer(id))?;
        Ok(layer.surface().map_or(AlphaSource::Solid, AlphaSource::Layer))
    }

    /// Alpha over `r`, row-major.
    fn alpha(&self, r: Rect) -> Result<Vec<f32>> {
        let n = (r.width() as usize).checked_mul(r.height() as usize).ok_or_else(|| bad("the canvas is too large"))?;
        match self {
            AlphaSource::Solid => crate::allocation::filled(n, 1.0, "DTF transparency"),
            AlphaSource::Layer(surf) => {
                let mut px = crate::allocation::filled(n, [0.0f32; 4], "DTF transparency")?;
                surf.read_rgba_into(r, &mut px);
                Ok(px.iter().map(|p| p[3]).collect())
            }
            AlphaSource::Composite(doc) => {
                let buf = photocraft_compose::render(doc, r);
                if buf.px.len() != n {
                    return Err(bad("the composite does not cover the canvas"));
                }
                Ok(buf.px.iter().map(|p| p[3]).collect())
            }
        }
    }

    /// Whether any outermost pixel of the `w`×`h` canvas has alpha above 0 (Select › Modify's
    /// test for padding the canvas edge).
    fn touches_edge(&self, w: usize, h: usize) -> Result<bool> {
        if w == 0 || h == 0 {
            return Ok(false);
        }
        let (wi, hi) = (w as i32, h as i32);
        let edges = [Rect::new(0, 0, wi, 1), Rect::new(0, hi - 1, wi, hi), Rect::new(0, 0, 1, hi), Rect::new(wi - 1, 0, wi, hi)];
        for edge in edges {
            if self.alpha(edge)?.iter().any(|v| *v > 0.0) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// Canvas rows per strip: whole tile rows, so every strip builds its own tiles, and at least the
/// contract's reach, so the halo stays a fraction of the window.
fn strip_rows(halo: usize) -> usize {
    let tile = TILE_SIZE as usize;
    halo.div_ceil(tile).max(1).saturating_mul(tile)
}

/// Select › Modify › Contract over the whole canvas, one strip of rows at a time.
struct Contract<'a> {
    src: &'a AlphaSource<'a>,
    w: usize,
    h: usize,
    radius: f32,
    /// "Apply effect at canvas bounds": the outside of the canvas is unselected.
    at_bounds: bool,
    /// Edge padding, as [`crate::selection_cmds::contract_mask`] adds it.
    pad: usize,
    /// Rows of the padded mask around a strip that can reach into it.
    halo: usize,
}

impl<'a> Contract<'a> {
    fn new(src: &'a AlphaSource<'a>, w: usize, h: usize, radius: f32, at_bounds: bool) -> Result<Self> {
        let reach = radius.ceil() as usize;
        let pad = if src.touches_edge(w, h)? { reach.saturating_add(2) } else { 0 };
        let grown = |n: usize| pad.checked_mul(2).and_then(|p| n.checked_add(p));
        let (Some(pw), Some(ph)) = (grown(w), grown(h)) else { return Err(too_large()) };
        if pw.checked_mul(ph).is_none_or(|n| n > crate::selection_cmds::MAX_MODIFY_PIXELS) {
            return Err(too_large());
        }
        // A seed counts only strictly inside `radius + 1`, so `ceil(radius) + 1` rows suffice.
        Ok(Contract { src, w, h, radius, at_bounds, pad, halo: reach.saturating_add(1) })
    }

    /// Contracted coverage of canvas rows `[y0, y1)`. The padded mask is cut to those rows plus
    /// the halo and contracted with the same [`sel::contract`]: seeds beyond the halo are past
    /// the radius, so the rows match the whole-canvas result exactly.
    fn rows(&self, y0: usize, y1: usize) -> Result<Vec<f32>> {
        let Contract { w, h, pad, halo, at_bounds, .. } = *self;
        let pw = w + 2 * pad;
        let ph = h + 2 * pad;
        let wy0 = (y0 + pad).saturating_sub(halo);
        let wy1 = (y1 + pad).saturating_add(halo).min(ph);
        let wh = wy1 - wy0;
        // Canvas rows the window reads: padded rows outside the canvas repeat its edge row.
        let cy0 = wy0.saturating_sub(pad).min(h - 1);
        let cy1 = (wy1 - 1).saturating_sub(pad).min(h - 1) + 1;
        let alpha = self.src.alpha(Rect::new(0, cy0 as i32, w as i32, cy1 as i32))?;
        let mut window = crate::allocation::filled(pw.checked_mul(wh).ok_or_else(too_large)?, 0.0f32, "DTF contract")?;
        for (py, row) in (wy0..wy1).zip(window.chunks_exact_mut(pw)) {
            if at_bounds && !(pad..pad + h).contains(&py) {
                continue;
            }
            let y = py.saturating_sub(pad).min(h - 1) - cy0;
            let (Some(src), Some((left, rest))) = (alpha.get(y * w..(y + 1) * w), row.split_at_mut_checked(pad)) else { continue };
            let Some((mid, right)) = rest.split_at_mut_checked(w) else { continue };
            mid.copy_from_slice(src);
            if !at_bounds {
                left.fill(src.first().copied().unwrap_or(0.0));
                right.fill(src.last().copied().unwrap_or(0.0));
            }
        }
        drop(alpha);
        let out = sel::contract(&window, pw, wh, self.radius);
        if out.len() != window.len() {
            return Err(too_large());
        }
        drop(window);
        let mut rows = Vec::new();
        rows.try_reserve_exact(w * (y1 - y0)).map_err(|_| too_large())?;
        for py in y0 + pad..y1 + pad {
            let at = (py - wy0) * pw + pad;
            rows.extend_from_slice(out.get(at..at + w).ok_or_else(too_large)?);
        }
        Ok(rows)
    }
}

/// The DTF selection and spot plane, built a strip of rows at a time. Strips are whole tile rows,
/// so the tiles each strip's [`sel::combine`] and [`crate::channel_cmds::plane_surface`] keep
/// are exactly the tiles the whole-canvas calls would keep.
fn spot_channel(doc: &Document, active: Option<LayerId>, composite: bool, contract: f32, at_bounds: bool) -> Result<(Option<Surface>, Surface)> {
    let area = doc.bounds();
    let (w, h) = (area.width() as usize, area.height() as usize);
    w.checked_mul(h).ok_or_else(|| bad("the canvas is too large"))?;
    let fmt = crate::channel_cmds::channel_format(doc);
    let mut spot = Surface::new(fmt);
    let mut selection = Surface::new(PixelFormat::GRAY8);
    let src = AlphaSource::of(doc, active, composite)?;
    if w == 0 || h == 0 {
        return Ok((None, spot));
    }
    let contract = if contract > 0.0 { Some(Contract::new(&src, w, h, contract, at_bounds)?) } else { None };
    let step = strip_rows(contract.as_ref().map_or(0, |c| c.halo));
    let mut y0 = 0usize;
    while y0 < h {
        let y1 = y0.saturating_add(step).min(h);
        let strip = Rect::new(0, y0 as i32, w as i32, y1 as i32);
        let mask = match &contract {
            Some(c) => c.rows(y0, y1)?,
            None => src.alpha(strip)?,
        };
        if let Some(part) = sel::combine(None, &mask, strip, SelectionMode::Replace) {
            selection.put_tiles(part.tiles().map(|(c, t)| (*c, Arc::clone(t))));
        }
        let plane = crate::channel_cmds::plane_surface(&mask, strip, fmt);
        spot.put_tiles(plane.tiles().map(|(c, t)| (*c, Arc::clone(t))));
        y0 = y1;
    }
    Ok(((selection.tile_count() > 0).then_some(selection), spot))
}

fn run(s: &mut Session, p: &Value) -> Result<Value> {
    let composite = source_of(p)?;
    let contract = number(p, "contract")?.unwrap_or(f64::from(DEFAULT_CONTRACT)) as f32;
    if !(0.0..=MAX_CONTRACT).contains(&contract) {
        return Err(bad(format!("contract must be a number in 0..={MAX_CONTRACT}")));
    }
    let name = name_of(p)?;
    let color = color_of(p)?;
    let solidity_pct = number(p, "solidity")?.unwrap_or(DEFAULT_SOLIDITY);
    if !(0.0..=100.0).contains(&solidity_pct) {
        return Err(bad("solidity must be a number in 0..=100"));
    }
    let solidity = (solidity_pct as f32) / 100.0;
    let at_bounds = flag(p, "applyAtCanvasBounds", false)?;

    let i = s.edit("DTF Spot Channel", |doc, active| {
        let (selection, surface) = spot_channel(doc, *active, composite, contract, at_bounds)?;
        doc.selection = selection;
        doc.channels.push(AlphaChannel { spot: Some((color, solidity)), ..AlphaChannel::new(name.clone(), surface) });
        Ok(doc.channels.len().saturating_sub(1))
    })?;
    if let Some(st) = s.active_mut() {
        st.channel_view.set_alpha_visible(i, true);
        crate::channel_cmds::touch(st);
    }
    let selected = s.active().is_some_and(|st| st.doc.selection.is_some());
    let params = json!({
        "source": if composite { SOURCE_COMPOSITE } else { SOURCE_LAYER },
        "contract": contract,
        "name": name,
        "color": hex_color(color),
        "solidity": solidity_pct,
        "applyAtCanvasBounds": at_bounds,
    });
    remember(s, params);
    Ok(json!({ "channel": i, "name": name, "solidity": solidity_pct, "selected": selected, "source": if composite { SOURCE_COMPOSITE } else { SOURCE_LAYER } }))
}

fn remember(s: &mut Session, params: Value) {
    s.edit_prefs(|prefs| {
        prefs.dialogs.insert(CMD.into(), params.clone());
    });
    let idx =
        s.actions().list.actions().iter().position(|a| a.name == ACTION_NAME && a.steps.len() == 1 && a.steps.first().is_some_and(|step| step.command == CMD));
    if let Some(idx) = idx {
        let _ = s.actions_mut().list.replace_step(idx, 0, ActionStep::new(CMD, params));
    }
}

/// The Actions panel edited the DTF step: the next dialog should open on those values.
pub fn note_edited_step(s: &mut Session, idx: usize) {
    let Some(action) = s.actions().list.action(idx) else { return };
    if action.name != ACTION_NAME || action.steps.len() != 1 {
        return;
    }
    let Some(step) = action.steps.first() else { return };
    if step.command != CMD {
        return;
    }
    let params = step.params.clone();
    s.edit_prefs(|prefs| {
        prefs.dialogs.insert(CMD.into(), params);
    });
}

fn params_for_preset(s: &Session) -> Value {
    dialog_fields(s.prefs().dialogs.get(CMD))
}

/// The one-step action, with the default values, filed in the DTF action set.
pub fn builtin_action() -> Action {
    let mut action = Action::new(ACTION_NAME, vec![ActionStep::new(CMD, default_params())]);
    action.set = Some(SET_NAME.into());
    action
}

/// The previous preset was the three Photoshop commands. Fold those into one `image.dtf` step,
/// keeping the contract, name, colour and solidity they recorded.
fn legacy_params(action: &Action) -> Option<Value> {
    if action.steps.len() != 3 {
        return None;
    }
    let (load, contract, spot) = (&action.steps[0], &action.steps[1], &action.steps[2]);
    if load.command != "select.loadSelection" || contract.command != "select.modify.contract" || spot.command != "channel.newSpot" {
        return None;
    }
    if load.params.get("channel").and_then(Value::as_str) != Some("transparency") {
        return None;
    }
    let mut params = default_params();
    let obj = params.as_object_mut()?;
    if let Some(radius) = contract.params.get("radius") {
        obj.insert("contract".into(), radius.clone());
    }
    if let Some(at) = contract.params.get("applyAtCanvasBounds") {
        obj.insert("applyAtCanvasBounds".into(), at.clone());
    }
    for key in ["name", "color", "solidity"] {
        if let Some(v) = spot.params.get(key) {
            obj.insert(key.into(), v.clone());
        }
    }
    Some(params)
}

/// Replaces the three-command recording at `idx` with one `image.dtf` step in the DTF set.
fn fold_legacy(s: &mut Session, idx: usize, params: Value) {
    let _ = s.actions_mut().list.replace_step(idx, 0, ActionStep::new(CMD, params));
    while s.actions().list.step_count(idx) > 1 {
        let last = s.actions().list.step_count(idx).saturating_sub(1);
        let _ = s.actions_mut().list.delete_step(idx, last);
    }
    if s.actions().list.set_of(idx).is_none() {
        let _ = s.actions_mut().list.assign_set(idx, Some(SET_NAME.into()));
    }
}

/// Install the built-in DTF action when the user asks. A list that already has an action
/// named DTF is left as the user kept it, except the old three-command recording, which
/// becomes the one `image.dtf` step. Startup does not call this.
pub fn ensure_preset(s: &mut Session) {
    if let Some(idx) = s.actions().list.actions().iter().position(|a| a.name == ACTION_NAME) {
        if let Some(params) = s.actions().list.action(idx).and_then(legacy_params) {
            fold_legacy(s, idx, params);
        }
        return;
    }
    let params = params_for_preset(s);
    let mut action = Action::new(ACTION_NAME, vec![ActionStep::new(CMD, params)]);
    action.set = Some(SET_NAME.into());
    let _ = s.actions_mut().list.push(action);
}

fn install_action(s: &mut Session, _p: &Value) -> Result<Value> {
    let had = s.actions().list.actions().iter().any(|a| a.name == ACTION_NAME);
    let legacy = s.actions().list.actions().iter().any(|a| a.name == ACTION_NAME && legacy_params(a).is_some());
    ensure_preset(s);
    Ok(json!({"installed": !had || legacy, "name": ACTION_NAME, "set": SET_NAME}))
}

pub fn specs() -> Vec<CommandSpec> {
    vec![
        CommandSpec {
            id: CMD,
            label: "DTF Spot Channel…",
            menu: &["Image"],
            shortcut: None,
            params: r##"{"source":"layer"|"composite"="layer","contract":0..500=1,"name":str="Spot Color 1","color":"#rrggbb"|[r,g,b]="#ff0000","solidity":0..100=60,"applyAtCanvasBounds":bool=false} → {channel,name,solidity,selected,source}. source "layer" is the active layer; "composite" is every visible layer. The values used are remembered for the next dialog and, while the DTF preset is still this one step, for Actions playback."##,
            enabled,
            run,
            journal: true,
        },
        CommandSpec {
            id: "image.installDtfAction",
            label: "Install DTF Action",
            menu: &["Image"],
            shortcut: None,
            params: r##"{} → {installed:bool,name,set}. Adds the DTF action to the Actions panel. An action already named DTF is left as the user kept it, except the old three-command recording, which becomes this one step. Loading PhotoCraft does not install it."##,
            enabled: |_| Ok(()),
            run: install_action,
            journal: false,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_geom::Rect;

    fn paint_rect(s: &mut Session, rect: Rect) {
        s.edit("paint", |doc, active| {
            let id = (*active).ok_or(EngineError::NoDocument)?;
            let fmt = doc.pixel_format();
            let px = photocraft_raster::from_rgba(&fmt, [0.2, 0.4, 0.6, 1.0]);
            doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?.surface_mut().ok_or_else(|| EngineError::Other("no pixels".into()))?.fill_rect(rect, &px);
            Ok(())
        })
        .unwrap();
    }

    fn first(s: &Session) -> &Action {
        &s.actions().list.actions()[0]
    }

    fn channel_at(s: &Session, x: i32, y: i32) -> f32 {
        let doc = &s.active().unwrap().doc;
        let ch = doc.channels.last().unwrap();
        let px = ch.surface.read_region(Rect::new(x, y, x + 1, y + 1));
        px.first().copied().unwrap_or(0.0)
    }

    #[test]
    fn contracts_an_inset_shape_by_one_pixel() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(2, 2, 6, 6));
        let r = s.execute(CMD, json!({})).unwrap();
        assert_eq!(r["name"], DEFAULT_NAME);
        assert_eq!(r["solidity"], DEFAULT_SOLIDITY);
        assert_eq!(r["selected"], true);
        let doc = &s.active().unwrap().doc;
        assert_eq!(doc.channels.len(), 1);
        let ch = &doc.channels[0];
        assert_eq!(ch.name, DEFAULT_NAME);
        let (ink, sol) = ch.spot.unwrap();
        assert_eq!(ink.to_rgb(), [1.0, 0.0, 0.0]);
        assert!((sol - 0.6).abs() < 1e-5);
        // The opaque rect was (2,2)-(6,6). Contracting by 1 drops the outer pixel.
        assert_eq!(channel_at(&s, 2, 3), 0.0);
        assert_eq!(channel_at(&s, 3, 3), 1.0);
        assert_eq!(channel_at(&s, 4, 4), 1.0);
        assert_eq!(channel_at(&s, 5, 4), 0.0);
        assert!(s.active().unwrap().channel_view.alpha_shown(0));
        assert_eq!(s.active().unwrap().history.undo_label(), Some("DTF Spot Channel"));
    }

    #[test]
    fn canvas_bounds_option_matches_select_modify() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 6, "height": 4, "background": "white"})).unwrap();
        // A locked white background is opaque to the canvas edge.
        s.execute(CMD, json!({"applyAtCanvasBounds": false, "name": "Edge"})).unwrap();
        assert_eq!(channel_at(&s, 0, 0), 1.0);
        assert_eq!(channel_at(&s, 5, 3), 1.0);
        s.execute("channel.delete", json!({"channel": "Edge"})).unwrap();
        s.execute(CMD, json!({"applyAtCanvasBounds": true, "name": "Inset"})).unwrap();
        assert_eq!(channel_at(&s, 0, 0), 0.0);
        assert_eq!(channel_at(&s, 1, 1), 1.0);
    }

    #[test]
    fn custom_color_solidity_and_contract_are_honoured() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(1, 1, 7, 7));
        s.execute(CMD, json!({"contract": 2, "name": "White", "color": [255, 0, 128], "solidity": 80})).unwrap();
        let ch = &s.active().unwrap().doc.channels[0];
        assert_eq!(ch.name, "White");
        let (ink, sol) = ch.spot.unwrap();
        assert!((ink.to_rgb()[0] - 1.0).abs() < 1e-5);
        assert!((ink.to_rgb()[2] - 128.0 / 255.0).abs() < 1e-5);
        assert!((sol - 0.8).abs() < 1e-5);
        // Two pixels in from the rect's left edge (x = 1).
        assert_eq!(channel_at(&s, 2, 3), 0.0);
        assert_eq!(channel_at(&s, 3, 3), 1.0);
    }

    #[test]
    fn zero_contract_keeps_the_transparency_edge() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 6, "height": 6, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(2, 2, 5, 5));
        s.execute(CMD, json!({"contract": 0})).unwrap();
        assert_eq!(channel_at(&s, 2, 2), 1.0);
        assert_eq!(channel_at(&s, 1, 2), 0.0);
    }

    #[test]
    fn bad_params_do_not_panic() {
        let mut s = crate::session();
        assert!(s.execute(CMD, json!({})).is_err());
        s.execute("file.new", json!({"width": 4, "height": 4, "background": "transparent"})).unwrap();
        for p in [
            json!({"contract": -1}),
            json!({"contract": 501}),
            json!({"contract": "1"}),
            json!({"solidity": 101}),
            json!({"solidity": -0.1}),
            json!({"solidity": false}),
            json!({"color": "red"}),
            json!({"color": 1}),
            json!({"color": [1, 2]}),
            json!({"name": ""}),
            json!({"name": 3}),
            json!({"applyAtCanvasBounds": "no"}),
            json!({"source": "both"}),
            json!({"source": 1}),
        ] {
            assert!(s.execute(CMD, p.clone()).is_err(), "should reject {p}");
        }
        assert!(s.active().unwrap().doc.channels.is_empty());
    }

    #[test]
    fn builtin_action_matches_the_command_defaults() {
        let prep = |s: &mut Session| {
            s.execute("file.new", json!({"width": 8, "height": 8, "background": "transparent"})).unwrap();
            paint_rect(s, Rect::new(2, 2, 6, 6));
        };
        let mut via_cmd = crate::session();
        prep(&mut via_cmd);
        via_cmd.execute(CMD, json!({})).unwrap();
        let mut via_action = crate::session();
        prep(&mut via_action);
        ensure_preset(&mut via_action);
        assert_eq!(first(&via_action).set.as_deref(), Some(SET_NAME));
        assert_eq!(first(&via_action).steps.len(), 1);
        assert_eq!(first(&via_action).steps[0].command, CMD);
        via_action.execute("actions.play", json!({"action": ACTION_NAME})).unwrap();
        let a = &via_cmd.active().unwrap().doc.channels[0];
        let b = &via_action.active().unwrap().doc.channels[0];
        assert_eq!(a.name, b.name);
        assert_eq!(a.spot, b.spot);
        let area = via_cmd.active().unwrap().doc.bounds();
        assert_eq!(a.surface.to_interleaved(area), b.surface.to_interleaved(area));
    }

    #[test]
    fn psd_and_tiff_keep_the_spot_channel() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 8, "height": 8, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(2, 2, 6, 6));
        s.execute(CMD, json!({})).unwrap();
        let doc = s.active().unwrap().doc.clone();
        let psd = photocraft_io::export(&doc, "spot.psd", &photocraft_io::ExportOptions::default()).unwrap();
        let back = photocraft_io::import("spot.psd", &psd.bytes).unwrap().document;
        let ch = &back.channels[0];
        assert_eq!(ch.name, DEFAULT_NAME);
        let (ink, sol) = ch.spot.expect("spot");
        assert_eq!(ink.to_rgb(), [1.0, 0.0, 0.0]);
        assert!((sol - 0.6).abs() < 1e-4);
        let area = doc.bounds();
        assert_eq!(ch.surface.to_interleaved(area), doc.channels[0].surface.to_interleaved(area));

        for (name, layers) in [("flat.tif", false), ("layered.tif", true)] {
            let opts = photocraft_io::ExportOptions { tiff_layers: layers, ..photocraft_io::ExportOptions::default() };
            let tiff = photocraft_io::export(&doc, name, &opts).unwrap();
            assert!(!tiff.warnings.iter().any(|w| w.contains("not written")), "{name}: {:?}", tiff.warnings);
            let back = photocraft_io::import(name, &tiff.bytes).unwrap().document;
            let ch = back
                .channels
                .iter()
                .find(|c| c.name == DEFAULT_NAME)
                .unwrap_or_else(|| panic!("{name}: channels {:?}", back.channels.iter().map(|c| &c.name).collect::<Vec<_>>()));
            let (ink, sol) = ch.spot.expect("spot");
            assert_eq!(ink.to_rgb(), [1.0, 0.0, 0.0], "{name}");
            assert!((sol - 0.6).abs() < 1e-4, "{name}");
            assert_eq!(ch.surface.to_interleaved(area), doc.channels[0].surface.to_interleaved(area), "{name}");
        }
    }

    #[test]
    fn composite_includes_every_visible_layer_and_skips_hidden_ones() {
        let prep = || {
            let mut s = crate::session();
            s.execute("file.new", json!({"width": 8, "height": 8, "background": "transparent"})).unwrap();
            paint_rect(&mut s, Rect::new(1, 1, 4, 4));
            let bottom = s.active().unwrap().doc.layers[0].id;
            s.execute("layer.new.layer", json!({})).unwrap();
            paint_rect(&mut s, Rect::new(4, 4, 7, 7));
            (s, bottom)
        };
        let (mut layer, _) = prep();
        layer.execute(CMD, json!({"contract": 0, "source": "layer", "name": "Layer"})).unwrap();
        assert_eq!(channel_at(&layer, 1, 1), 0.0, "the active layer does not cover the lower layer");
        assert_eq!(channel_at(&layer, 4, 4), 1.0);
        assert_eq!(layer.execute(CMD, json!({})).unwrap()["source"], "layer");

        let (mut both, bottom) = prep();
        both.execute(CMD, json!({"contract": 0, "source": "composite", "name": "Both"})).unwrap();
        assert_eq!(channel_at(&both, 1, 1), 1.0, "the lower layer is part of the composite");
        assert_eq!(channel_at(&both, 5, 5), 1.0);
        assert_eq!(channel_at(&both, 0, 0), 0.0);

        both.execute("channel.delete", json!({"channel": "Both"})).unwrap();
        both.execute("layer.setProps", json!({"layer": bottom.0, "visible": false})).unwrap();
        both.execute(CMD, json!({"contract": 0, "source": "composite", "name": "Top"})).unwrap();
        assert_eq!(channel_at(&both, 1, 1), 0.0, "a hidden layer is not in the composite");
        assert_eq!(channel_at(&both, 4, 4), 1.0);
    }

    #[test]
    fn last_settings_prefill_the_dialog_and_the_action() {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": 6, "height": 6, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(1, 1, 5, 5));
        ensure_preset(&mut s);
        s.execute(CMD, json!({"contract": 0, "name": "Varnish", "color": "#00ff00", "solidity": 40, "source": "composite", "applyAtCanvasBounds": true}))
            .unwrap();
        let saved = s.prefs().dialogs.get(CMD).expect("remembered");
        assert_eq!(saved["name"], "Varnish");
        assert_eq!(saved["source"], "composite");
        assert_eq!(saved["solidity"], json!(40.0));
        assert_eq!(saved["color"], "#00ff00");
        assert_eq!(saved["applyAtCanvasBounds"], json!(true));
        let fields = dialog_fields(Some(saved));
        assert_eq!(fields["name"], "Varnish");
        assert_eq!(fields["source"], "composite");
        assert_eq!(first(&s).steps[0].params["name"], "Varnish");
        assert_eq!(first(&s).steps[0].params["contract"], json!(0.0));

        s.execute("file.new", json!({"width": 6, "height": 6, "background": "transparent"})).unwrap();
        paint_rect(&mut s, Rect::new(0, 0, 6, 6));
        s.execute("actions.play", json!({"action": ACTION_NAME})).unwrap();
        let ch = s.active().unwrap().doc.channels.last().unwrap();
        assert_eq!(ch.name, "Varnish");
        assert!((ch.spot.unwrap().1 - 0.4).abs() < 1e-5);
        // Contract 0 on a full-canvas opaque layer keeps the edge.
        assert_eq!(channel_at(&s, 0, 0), 1.0);

        // The Actions panel stores a new step, then tells the dialog to follow it.
        s.actions_mut()
            .list
            .replace_step(
                0,
                0,
                ActionStep::new(
                    CMD,
                    json!({"contract": 2, "name": "Gloss", "source": "layer", "solidity": 60, "color": "#ff0000", "applyAtCanvasBounds": false}),
                ),
            )
            .unwrap();
        note_edited_step(&mut s, 0);
        assert_eq!(s.prefs().dialogs.get(CMD).unwrap()["name"], "Gloss");
        assert_eq!(first(&s).steps[0].params["contract"], json!(2));
    }

    #[test]
    fn a_saved_three_step_preset_becomes_one_dtf_step_in_the_set() {
        let mut s = crate::session();
        s.actions_mut()
            .list
            .push(Action::new(
                ACTION_NAME,
                vec![
                    ActionStep::new("select.loadSelection", json!({"channel": "transparency"})),
                    ActionStep::new("select.modify.contract", json!({"radius": 2, "applyAtCanvasBounds": true})),
                    ActionStep::new("channel.newSpot", json!({"name": "White", "color": "#ffffff", "solidity": 80, "fromSelection": true})),
                ],
            ))
            .unwrap();
        ensure_preset(&mut s);
        assert_eq!(s.actions().list.actions().len(), 1);
        assert_eq!(first(&s).set.as_deref(), Some(SET_NAME));
        assert_eq!(first(&s).steps.len(), 1);
        assert_eq!(first(&s).steps[0].command, CMD);
        assert_eq!(first(&s).steps[0].params["name"], "White");
        assert_eq!(first(&s).steps[0].params["contract"], json!(2));
        assert_eq!(first(&s).steps[0].params["applyAtCanvasBounds"], json!(true));
        // A customized action that is no longer those three commands is left in place.
        s.actions_mut().list.insert_step(0, 1, ActionStep::new("layer.new.layer", json!({}))).unwrap();
        s.actions_mut().list.assign_set(0, None).unwrap();
        ensure_preset(&mut s);
        assert_eq!(first(&s).steps.len(), 2);
        assert!(first(&s).set.is_none());
    }

    #[test]
    fn the_dtf_action_is_installed_only_when_asked() {
        let mut s = crate::session();
        assert!(s.actions().list.actions().iter().all(|a| a.name != ACTION_NAME), "startup does not install the action");
        let added = s.execute("image.installDtfAction", json!({})).unwrap();
        assert_eq!(added["installed"], json!(true));
        assert_eq!(s.actions().list.actions().len(), 1);
        assert_eq!(first(&s).set.as_deref(), Some(SET_NAME));
        let again = s.execute("image.installDtfAction", json!({})).unwrap();
        assert_eq!(again["installed"], json!(false), "a second install leaves the existing action");
        assert_eq!(s.actions().list.actions().len(), 1);
        let mut params = first(&s).steps[0].params.clone();
        params["contract"] = json!(4);
        s.actions_mut().list.replace_step(0, 0, ActionStep::new(CMD, params)).unwrap();
        s.execute("image.installDtfAction", json!({})).unwrap();
        assert_eq!(first(&s).steps[0].params["contract"], json!(4), "a customized action is not replaced");
    }

    /// The whole-canvas command: one float mask, contracted by `contract_mask`, then stored.
    fn reference(doc: &Document, layer: Option<LayerId>, composite: bool, contract: f32, at_bounds: bool) -> (Option<Surface>, Surface) {
        let area = doc.bounds();
        let (w, h) = (area.width() as usize, area.height() as usize);
        let mask: Vec<f32> = if composite {
            photocraft_compose::flatten(doc).px.iter().map(|p| p[3]).collect()
        } else {
            match layer.and_then(|id| doc.layer(id)).and_then(|l| l.surface()) {
                Some(surf) => {
                    let mut px = vec![[0.0f32; 4]; w * h];
                    surf.read_rgba_into(area, &mut px);
                    px.iter().map(|p| p[3]).collect()
                }
                None => vec![1.0; w * h],
            }
        };
        let mask = if contract > 0.0 { crate::selection_cmds::contract_mask(&mask, w, h, contract, at_bounds).unwrap() } else { mask };
        let selection = sel::combine(None, &mask, area, SelectionMode::Replace);
        let spot = crate::channel_cmds::plane_surface(&mask, area, crate::channel_cmds::channel_format(doc));
        (selection, spot)
    }

    fn tile_coords(s: &Surface) -> Vec<photocraft_geom::TileCoord> {
        s.tiles().map(|(c, _)| *c).collect()
    }

    fn paint_alpha(s: &mut Session, w: i32, h: i32, pixel: impl Fn(i32, i32) -> f32) {
        s.edit("alpha", |doc, active| {
            let id = (*active).ok_or(EngineError::NoDocument)?;
            let fmt = doc.pixel_format();
            let ch = fmt.channels();
            let mut data = vec![0.0f32; w as usize * h as usize * ch];
            for y in 0..h {
                for x in 0..w {
                    let px = photocraft_raster::from_rgba(&fmt, [0.2, 0.4, 0.6, pixel(x, y)]);
                    let o = (y as usize * w as usize + x as usize) * ch;
                    data[o..o + ch].copy_from_slice(&px);
                }
            }
            doc.layer_mut(id)
                .ok_or(EngineError::NoLayer(id))?
                .surface_mut()
                .ok_or_else(|| EngineError::Other("no pixels".into()))?
                .write_region(Rect::new(0, 0, w, h), &data);
            Ok(())
        })
        .unwrap();
    }

    fn assert_matches(s: &Session, composite: bool, contract: f32, at_bounds: bool) {
        let st = s.active().unwrap();
        let area = st.doc.bounds();
        let (expect_sel, expect_spot) = reference(&st.doc, st.active_layer, composite, contract, at_bounds);
        let got = &st.doc.channels.last().unwrap().surface;
        let case = format!("contract={contract} bounds={at_bounds} composite={composite}");
        assert_eq!(got.to_interleaved(area), expect_spot.to_interleaved(area), "spot {case}");
        assert_eq!(tile_coords(got), tile_coords(&expect_spot), "spot tiles {case}");
        match (&st.doc.selection, &expect_sel) {
            (None, None) => {}
            (Some(got), Some(expect)) => {
                assert_eq!(got.to_interleaved(area), expect.to_interleaved(area), "selection {case}");
                assert_eq!(tile_coords(got), tile_coords(expect), "selection tiles {case}");
            }
            (got, expect) => panic!("selection presence {case}: strips {}, whole canvas {}", got.is_some(), expect.is_some()),
        }
    }

    /// Edge pixels, half-coverage ties and shapes straddling the strip boundaries.
    fn pattern(w: i32, h: i32, boundary: i32) -> impl Fn(i32, i32) -> f32 {
        move |x, y| {
            let levels = [0.0, 0.25, 0.5, 0.51, 1.0, 10.0 / 255.0, 128.0 / 255.0, 200.0 / 255.0];
            if x == 0 && y < 6 {
                return 1.0;
            }
            if y == h - 1 && x > w / 2 {
                return 1.0;
            }
            if x == w - 1 && (10..18).contains(&y) {
                return 0.51;
            }
            if (boundary - 5..boundary + 5).contains(&y) && (8..28).contains(&x) {
                return 1.0;
            }
            if (boundary * 2 - 3..boundary * 2 + 7).contains(&y) && (30..48).contains(&x) {
                return 0.5;
            }
            if (4..14).contains(&x) && (4..14).contains(&y) {
                return levels[((x + y * 3) as usize) % levels.len()];
            }
            let k = (x as u32).wrapping_mul(1_664_525).wrapping_add((y as u32).wrapping_mul(1_013_904_223));
            if k.is_multiple_of(47) { levels[(k as usize) % levels.len()] } else { 0.0 }
        }
    }

    fn run_case(w: i32, h: i32, pixel: impl Fn(i32, i32) -> f32, params: Value) -> Session {
        let mut s = crate::session();
        s.execute("file.new", json!({"width": w, "height": h, "background": "transparent"})).unwrap();
        paint_alpha(&mut s, w, h, pixel);
        s.execute(CMD, params).unwrap();
        s
    }

    #[test]
    fn strip_contract_matches_the_whole_canvas_on_strip_boundaries() {
        let boundary = strip_rows(2) as i32;
        let (w, h) = (70, boundary * 2 + 40);
        for contract in [0.0, 1.0, 1.5, 2.5, 3.0, 5.0, 7.5] {
            for at_bounds in [false, true] {
                let s = run_case(w, h, pattern(w, h, boundary), json!({"contract": contract, "applyAtCanvasBounds": at_bounds, "source": "layer"}));
                assert_matches(&s, false, contract, at_bounds);
            }
        }
    }

    #[test]
    fn strip_contract_matches_with_a_halo_past_one_tile_row() {
        let contract = 300.0;
        let boundary = strip_rows(contract as usize + 1) as i32;
        let (w, h) = (90, boundary * 2 + 40);
        for at_bounds in [false, true] {
            let s = run_case(w, h, pattern(w, h, boundary), json!({"contract": contract, "applyAtCanvasBounds": at_bounds}));
            assert_matches(&s, false, contract, at_bounds);
        }
    }

    #[test]
    fn strip_contract_matches_on_clear_opaque_and_tiny_canvases() {
        for (w, h, alpha, contract, at_bounds) in [
            (1, 1, 1.0, 1.0, true),
            (1, 1, 1.0, 1.0, false),
            (3, 1, 1.0, 3.0, true),
            (8, 8, 0.0, 1.0, false),
            (8, 8, 1.0, 1.0, true),
            (8, 8, 1.0, 0.0, false),
            (300, 600, 1.0, 1.0, true),
            (300, 600, 1.0, 1.0, false),
        ] {
            let s = run_case(w, h, |_, _| alpha, json!({"contract": contract, "applyAtCanvasBounds": at_bounds}));
            assert_matches(&s, false, contract, at_bounds);
        }
    }

    #[test]
    fn strip_composite_matches_flatten() {
        let rows = strip_rows(4) as i32;
        let (w, h) = (48, rows + 20);
        let mut s = crate::session();
        s.execute("file.new", json!({"width": w, "height": h, "background": "transparent"})).unwrap();
        paint_alpha(&mut s, w, h, |x, y| if (2..20).contains(&x) && (rows - 3..rows + 3).contains(&y) { 1.0 } else { 0.0 });
        s.execute("layer.new.layer", json!({})).unwrap();
        paint_alpha(&mut s, w, h, |x, y| if (24..40).contains(&x) && (4..16).contains(&y) { 128.0 / 255.0 } else { 0.0 });
        s.execute(CMD, json!({"contract": 3, "source": "composite", "applyAtCanvasBounds": false})).unwrap();
        assert_matches(&s, true, 3.0, false);
    }

    #[test]
    fn strip_contract_matches_at_16_bit() {
        let boundary = strip_rows(2) as i32;
        let (w, h) = (36, boundary + 8);
        let mut s = crate::session();
        s.execute("file.new", json!({"width": w, "height": h, "background": "transparent"})).unwrap();
        paint_alpha(&mut s, w, h, pattern(w, h, boundary));
        s.edit("depth", |doc, active| {
            let id = (*active).ok_or(EngineError::NoDocument)?;
            let surf = doc.layer_mut(id).ok_or(EngineError::NoLayer(id))?.surface_mut().ok_or_else(|| EngineError::Other("no pixels".into()))?;
            *surf = surf.convert(PixelFormat::new(photocraft_color::ColorMode::Rgb, photocraft_color::SampleType::U16, true));
            doc.depth = photocraft_color::SampleType::U16;
            Ok(())
        })
        .unwrap();
        s.execute(CMD, json!({"contract": 1, "applyAtCanvasBounds": true})).unwrap();
        assert_matches(&s, false, 1.0, true);
    }

    /// Many strips, the last one partial.
    #[test]
    fn strips_cover_a_canvas_many_strips_tall() {
        let (w, h) = (64, strip_rows(2) as i32 * 9 + 17);
        let s = run_case(w, h, |x, y| if (x + y) % 37 < 20 { 1.0 } else { 0.0 }, json!({"contract": 1}));
        assert_matches(&s, false, 1.0, false);
    }
}
