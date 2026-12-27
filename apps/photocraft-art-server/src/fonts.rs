use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing::{info, warn};
use usvg::fontdb;

/// Server-side font registry shared between `usvg`/`resvg` SVG rasterization and PhotoCraft's `FontDb`.
///
/// Private TTF/OTF fonts are loaded exclusively into server memory and are never served to clients.
pub struct FontRegistry {
    svg_db: Arc<fontdb::Database>,
    photocraft_db: Arc<Mutex<photocraft_text::FontDb>>,
    loaded_private_files: usize,
    total_faces: usize,
}

impl FontRegistry {
    /// Initialize the font registry from bundled Craft fonts, optional system fonts,
    /// and an optional private directory (`ART_SERVER_FONTS_DIR`).
    pub fn load(private_dir: Option<&Path>) -> Self {
        let mut svg_db = fontdb::Database::new();
        let mut pc_db = photocraft_text::FontDb::new();

        // 1. Always load bundled Craft fallback fonts so rendering works even in minimal containers.
        for font in photocraft_text::CRAFT_FONTS {
            svg_db.load_font_data(font.bytes.to_vec());
            let _ = pc_db.register_font_data(font.bytes.to_vec());
        }

        // 2. Load system fonts as secondary fallback.
        svg_db.load_system_fonts();
        pc_db.load_system_fonts();

        let loaded_private_files = private_dir.map_or(0, |dir| load_private_dir(dir, &mut svg_db, &mut pc_db));

        configure_generic_families(&mut svg_db);
        let total_faces = svg_db.len();
        info!(total_faces, loaded_private_files, "font registry ready");

        Self { svg_db: Arc::new(svg_db), photocraft_db: Arc::new(Mutex::new(pc_db)), loaded_private_files, total_faces }
    }

    /// Shared `usvg::fontdb::Database` for SVG rasterization.
    pub fn svg_db(&self) -> Arc<fontdb::Database> {
        Arc::clone(&self.svg_db)
    }

    /// Shared PhotoCraft `FontDb` for native PhotoCraft text operations.
    pub fn photocraft_db(&self) -> Arc<Mutex<photocraft_text::FontDb>> {
        Arc::clone(&self.photocraft_db)
    }

    /// Number of private font files loaded from `ART_SERVER_FONTS_DIR`.
    pub fn loaded_private_files(&self) -> usize {
        self.loaded_private_files
    }

    /// Total font faces available in the server font database (reported by `/healthz`).
    pub fn total_faces(&self) -> usize {
        self.total_faces
    }
}

fn collect_font_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_font_files(&path, out);
        } else if is_font_file(&path) {
            out.push(path);
        }
    }
}

fn is_font_file(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| matches!(ext.to_ascii_lowercase().as_str(), "ttf" | "otf" | "ttc"))
}

fn configure_generic_families(db: &mut fontdb::Database) {
    let first_family = db.faces().find_map(|f| f.families.first()).map(|(name, _)| name.clone());
    let Some(fallback) = first_family else {
        return;
    };

    let pick = |candidates: &[&str]| -> String {
        for name in candidates {
            let exists = db.faces().any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)));
            if exists {
                return (*name).to_string();
            }
        }
        fallback.clone()
    };

    let sans = pick(&["Liberation Sans", "DejaVu Sans", "Noto Sans", photocraft_text::fonts::DEFAULT_FAMILY]);
    let serif = pick(&["Liberation Serif", "DejaVu Serif", "Noto Serif"]);
    let mono = pick(&["Liberation Mono", "DejaVu Sans Mono", photocraft_text::fonts::MONO_FAMILY]);

    db.set_sans_serif_family(sans.clone());
    db.set_serif_family(serif);
    db.set_monospace_family(mono);
    db.set_cursive_family(sans.clone());
    db.set_fantasy_family(sans);
}

fn load_private_dir(dir: &Path, svg_db: &mut fontdb::Database, pc_db: &mut photocraft_text::FontDb) -> usize {
    if !dir.is_dir() {
        warn!(dir = %dir.display(), "ART_SERVER_FONTS_DIR does not exist or is not a directory");
        return 0;
    }
    let mut font_files = Vec::new();
    collect_font_files(dir, &mut font_files);
    font_files.sort();
    let mut loaded = 0usize;
    for path in font_files {
        match fs::read(&path) {
            Ok(bytes) => {
                svg_db.load_font_data(bytes.clone());
                let _ = pc_db.register_font_data(bytes);
                loaded += 1;
            }
            Err(err) => {
                warn!(path = %path.display(), error = %err, "failed to read private font file");
            }
        }
    }
    info!(dir = %dir.display(), loaded_private_files = loaded, "loaded private server-side fonts");
    loaded
}
