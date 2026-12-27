use std::sync::Arc;

use photocraft_io::ExportOptions;
use serde::{Deserialize, Serialize};
use serde_json::json;
use thiserror::Error;
use tiny_skia::{Pixmap, Transform};
use usvg::fontdb;

const INCHES_PER_METER: f64 = 39.370_078_740_157_48;
const PRINT_DPI: f32 = 300.0;
const PROOF_MAX_DIM: u32 = 1200;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("SVG parse failed: {0}")]
    SvgParse(String),
    #[error("invalid render dimensions: {width}x{height}")]
    InvalidDimensions { width: u32, height: u32 },
    #[error("PNG encode failed: {0}")]
    PngEncode(String),
    #[error("PhotoCraft IO failed: {0}")]
    Io(String),
    #[error("PhotoCraft engine command failed: {0}")]
    Engine(String),
}

#[derive(Debug, Clone, Copy)]
pub enum FitMode {
    /// Fit proportionally so `max(width, height) == max_dim`.
    MaxDim(u32),
    /// Fit proportionally inside `(width, height)` centered on a transparent canvas.
    ExactCanvas { width: u32, height: u32 },
}

#[derive(Debug, Clone)]
pub struct RenderedRgba {
    pub width: u32,
    pub height: u32,
    /// Straight (unpremultiplied) RGBA8 bytes.
    pub rgba: Vec<u8>,
}

/// Requested output formats for `POST /v1/sessions/{id}/export`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportFormat {
    #[serde(rename = "png_300dpi")]
    Png300dpi,
    DtfTiff,
    ProofPng,
    SvgPrint,
}

#[derive(Debug, Clone)]
pub struct ExportRequestParams {
    pub formats: Vec<ExportFormat>,
    pub print_width_in: f32,
    pub print_height_in: f32,
    pub dtf_contract_px: f32,
}

#[derive(Debug, Clone)]
pub struct GeneratedArtifact {
    pub format: ExportFormat,
    pub content_type: &'static str,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: Vec<u8>,
}

/// Rasterize an SVG string using `usvg` + `resvg` with the server's private `fontdb`.
pub fn rasterize_svg(svg: &str, fonts: &Arc<fontdb::Database>, mode: FitMode) -> Result<RenderedRgba, RenderError> {
    let options = usvg::Options { fontdb: Arc::clone(fonts), ..usvg::Options::default() };
    let tree = usvg::Tree::from_str(svg, &options).map_err(|err| RenderError::SvgParse(err.to_string()))?;

    let src_w = tree.size().width().max(1.0);
    let src_h = tree.size().height().max(1.0);

    let (canvas_w, canvas_h, scale, offset_x, offset_y) = match mode {
        FitMode::MaxDim(max_dim) => {
            let max_dim_f = max_dim.max(1) as f32;
            let s = (max_dim_f / src_w.max(src_h)).min(100.0);
            let w = (src_w * s).round().clamp(1.0, max_dim_f) as u32;
            let h = (src_h * s).round().clamp(1.0, max_dim_f) as u32;
            (w, h, s, 0.0f32, 0.0f32)
        }
        FitMode::ExactCanvas { width, height } => {
            if width == 0 || height == 0 || width > 16_000 || height > 16_000 {
                return Err(RenderError::InvalidDimensions { width, height });
            }
            let s = (width as f32 / src_w).min(height as f32 / src_h);
            let rendered_w = src_w * s;
            let rendered_h = src_h * s;
            let ox = ((width as f32) - rendered_w) * 0.5;
            let oy = ((height as f32) - rendered_h) * 0.5;
            (width, height, s, ox, oy)
        }
    };

    let mut pixmap = Pixmap::new(canvas_w, canvas_h).ok_or(RenderError::InvalidDimensions { width: canvas_w, height: canvas_h })?;
    let transform = Transform::from_scale(scale, scale).post_translate(offset_x, offset_y);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    let rgba = unpremultiply_rgba(pixmap.data());
    Ok(RenderedRgba { width: canvas_w, height: canvas_h, rgba })
}

/// Render a fast transparent PNG preview capped at `max_dim` px.
pub fn render_preview_png(svg: &str, fonts: &Arc<fontdb::Database>, max_dim: u32) -> Result<(u32, u32, Vec<u8>), RenderError> {
    let rendered = rasterize_svg(svg, fonts, FitMode::MaxDim(max_dim))?;
    let bytes = encode_png_rgba(rendered.width, rendered.height, &rendered.rgba, None)?;
    Ok((rendered.width, rendered.height, bytes))
}

/// Encode straight RGBA8 pixels as a transparent PNG, optionally embedding a `pHYs` DPI chunk.
pub fn encode_png_rgba(width: u32, height: u32, rgba: &[u8], dpi: Option<u32>) -> Result<Vec<u8>, RenderError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        if let Some(d) = dpi {
            let ppm = ((d as f64) * INCHES_PER_METER).round() as u32;
            encoder.set_pixel_dims(Some(png::PixelDimensions { xppu: ppm, yppu: ppm, unit: png::Unit::Meter }));
        }
        let mut writer = encoder.write_header().map_err(|e| RenderError::PngEncode(e.to_string()))?;
        writer.write_image_data(rgba).map_err(|e| RenderError::PngEncode(e.to_string()))?;
    }
    Ok(out)
}

/// Export final print-ready outputs using PhotoCraft's Rust engine (`photocraft-io` + `image.dtf`).
pub fn export_artifacts(edited_svg: &str, fonts: &Arc<fontdb::Database>, params: &ExportRequestParams) -> Result<Vec<GeneratedArtifact>, RenderError> {
    let mut out = Vec::with_capacity(params.formats.len());

    let needs_print_doc = params.formats.iter().any(|f| matches!(f, ExportFormat::Png300dpi | ExportFormat::DtfTiff));

    let print_doc_data = if needs_print_doc {
        let target_w = (params.print_width_in.clamp(0.5, 48.0) * PRINT_DPI).round() as u32;
        let target_h = (params.print_height_in.clamp(0.5, 48.0) * PRINT_DPI).round() as u32;
        let rendered = rasterize_svg(edited_svg, fonts, FitMode::ExactCanvas { width: target_w, height: target_h })?;
        let raw_png = encode_png_rgba(rendered.width, rendered.height, &rendered.rgba, Some(300))?;
        let mut imported = photocraft_io::import("art-export.png", &raw_png).map_err(|e| RenderError::Io(e.to_string()))?;
        imported.document.resolution_dpi = PRINT_DPI;
        Some((rendered.width, rendered.height, imported.document))
    } else {
        None
    };

    for &format in &params.formats {
        match format {
            ExportFormat::Png300dpi => {
                let (w, h, doc) = print_doc_data.as_ref().ok_or_else(|| RenderError::Engine("missing print document".into()))?;
                let exported = photocraft_io::export(doc, "print.png", &ExportOptions::default()).map_err(|e| RenderError::Io(e.to_string()))?;
                out.push(GeneratedArtifact { format, content_type: "image/png", width: Some(*w), height: Some(*h), bytes: exported.bytes });
            }
            ExportFormat::DtfTiff => {
                let (w, h, doc) = print_doc_data.as_ref().ok_or_else(|| RenderError::Engine("missing print document".into()))?;
                let tiff_bytes = export_dtf_tiff(doc.clone(), params.dtf_contract_px)?;
                out.push(GeneratedArtifact { format, content_type: "image/tiff", width: Some(*w), height: Some(*h), bytes: tiff_bytes });
            }
            ExportFormat::ProofPng => {
                let (w, h, bytes) = render_preview_png(edited_svg, fonts, PROOF_MAX_DIM)?;
                out.push(GeneratedArtifact { format, content_type: "image/png", width: Some(w), height: Some(h), bytes });
            }
            ExportFormat::SvgPrint => {
                out.push(GeneratedArtifact { format, content_type: "image/svg+xml", width: None, height: None, bytes: edited_svg.as_bytes().to_vec() });
            }
        }
    }

    Ok(out)
}

fn export_dtf_tiff(doc: photocraft_doc::Document, contract_px: f32) -> Result<Vec<u8>, RenderError> {
    let mut session = photocraft_engine::Session::new();
    session.add_document(doc, None);
    session
        .execute(
            "image.dtf",
            json!({
                "source": "composite",
                "contract": contract_px.clamp(0.0, 25.0),
                "name": "Spot Color 1",
                "color": "#ff0000",
                "solidity": 60.0,
                "applyAtCanvasBounds": false
            }),
        )
        .map_err(|e| RenderError::Engine(e.to_string()))?;

    let dtf_doc = &session.active().ok_or_else(|| RenderError::Engine("no active document after image.dtf".into()))?.doc;

    let mut opts = ExportOptions { tiff_transparency: Some(true), ..ExportOptions::default() };
    opts.encode.tiff_compression = photocraft_codecs::TiffCompression::Lzw;
    let exported = photocraft_io::export(dtf_doc, "print-dtf.tiff", &opts).map_err(|e| RenderError::Io(e.to_string()))?;
    Ok(exported.bytes)
}

fn unpremultiply_rgba(premul: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; premul.len()];
    for (src, dst) in premul.as_chunks::<4>().0.iter().zip(out.as_chunks_mut::<4>().0.iter_mut()) {
        let a = src[3];
        if a == 0 {
            dst.copy_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            dst.copy_from_slice(src);
        } else {
            let a_u16 = u16::from(a);
            dst[0] = ((u16::from(src[0]) * 255 + (a_u16 / 2)) / a_u16).min(255) as u8;
            dst[1] = ((u16::from(src[1]) * 255 + (a_u16 / 2)) / a_u16).min(255) as u8;
            dst[2] = ((u16::from(src[2]) * 255 + (a_u16 / 2)) / a_u16).min(255) as u8;
            dst[3] = a;
        }
    }
    out
}
