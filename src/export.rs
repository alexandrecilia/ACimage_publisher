use std::io::Cursor;
use std::path::{Path, PathBuf};

use image::{DynamicImage, ImageFormat, RgbaImage};

use crate::model::{ExportFormat, ExportSettings, Project};
use crate::renderer::render_composition;

/// Résultat d'un export.
pub struct ExportResult {
    pub output_path: PathBuf,
    pub final_size_bytes: u64,
    pub final_quality: u8,
    pub final_resolution: u32,
}

/// Encode une image RGBA en buffer mémoire au format et qualité donnés.
/// Retourne le buffer encodé ou une erreur texte.
fn encode_image(
    img: &RgbaImage,
    format: ExportFormat,
    quality: u8,
) -> Result<Vec<u8>, String> {
    let dynamic = DynamicImage::ImageRgba8(img.clone());

    let mut buf = Cursor::new(Vec::new());
    match format {
        ExportFormat::Jpeg => {
            let rgb = dynamic.to_rgb8();
            let mut jpeg_buf = Cursor::new(Vec::new());
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut jpeg_buf,
                quality,
            );
            encoder
                .encode_image(&DynamicImage::ImageRgb8(rgb))
                .map_err(|e| e.to_string())?;
            return Ok(jpeg_buf.into_inner());
        }
        ExportFormat::Png => {
            dynamic
                .write_to(&mut buf, ImageFormat::Png)
                .map_err(|e| e.to_string())?;
        }
        ExportFormat::WebP => {
            dynamic
                .write_to(&mut buf, ImageFormat::WebP)
                .map_err(|e| e.to_string())?;
        }
    }
    Ok(buf.into_inner())
}

/// Supprime toutes les métadonnées EXIF/XMP/IPTC du buffer JPEG.
/// On reconstruit un JPEG minimal en recopiant uniquement
/// les marqueurs SOI, DQT, SOF, DHT, SOS et EOI.
fn strip_exif_jpeg(data: Vec<u8>) -> Vec<u8> {
    if data.len() < 2 || data[0] != 0xFF || data[1] != 0xD8 {
        return data;
    }

    let mut out = vec![0xFF, 0xD8];
    let mut pos = 2usize;

    while pos + 1 < data.len() {
        if data[pos] != 0xFF {
            break;
        }
        let marker = data[pos + 1];
        pos += 2;

        match marker {
            0xD9 => {
                out.extend_from_slice(&[0xFF, 0xD9]);
                break;
            }
            0xDA => {
                out.extend_from_slice(&[0xFF, 0xDA]);
                out.extend_from_slice(&data[pos..]);
                break;
            }
            // APP0–APP15 et COM : on les ignore (EXIF est dans APP1)
            0xE0..=0xEF | 0xFE => {
                if pos + 1 >= data.len() {
                    break;
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                // Conserver APP0 (JFIF) uniquement
                if marker == 0xE0 {
                    out.extend_from_slice(&[0xFF, marker]);
                    out.extend_from_slice(&data[pos..pos + len]);
                }
                pos += len;
            }
            // Tous les autres marqueurs utiles (DQT, SOF, DHT…) : conserver
            _ => {
                if pos + 1 >= data.len() {
                    break;
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                out.extend_from_slice(&[0xFF, marker]);
                out.extend_from_slice(&data[pos..pos + len]);
                pos += len;
            }
        }
    }

    out
}

/// Supprime les métadonnées selon le format.
fn strip_metadata(data: Vec<u8>, format: ExportFormat) -> Vec<u8> {
    match format {
        ExportFormat::Jpeg => strip_exif_jpeg(data),
        // PNG : on re-encode depuis l'image (imageproc ne copie pas les chunks iTXt/tEXt)
        // WebP : le codec image n'injecte pas de métadonnées
        ExportFormat::Png | ExportFormat::WebP => data,
    }
}

/// Algorithme de maîtrise du poids maximum.
///
/// 1. Tente l'encodage avec la qualité initiale.
/// 2. Si le buffer dépasse `max_size_kb`, réduit la qualité de 15 points et réessaie.
/// 3. Si la qualité minimale (10) est atteinte et que c'est encore trop lourd,
///    réduit la résolution de 10 % et réinitialise la qualité.
/// 4. S'arrête quand la taille est acceptable ou quand la résolution
///    tombe sous 100 px (garde-fou minimal).
pub fn encode_within_budget(
    img: &RgbaImage,
    settings: &ExportSettings,
) -> Result<(Vec<u8>, u8, u32), String> {
    const MIN_QUALITY: u8 = 10;
    const QUALITY_STEP: u8 = 15;
    const SCALE_STEP: f32 = 0.90;
    const MIN_RESOLUTION: u32 = 100;

    let max_bytes = if settings.max_size_kb == 0 {
        u64::MAX
    } else {
        settings.max_size_kb as u64 * 1024
    };

    let mut quality = settings.initial_quality.clamp(MIN_QUALITY, 100);
    let mut cur_w = img.width();
    let mut cur_h = img.height();
    let mut current_img = img.clone();

    loop {
        let buf = encode_image(&current_img, settings.format, quality)?;
        let size = buf.len() as u64;

        if size <= max_bytes {
            return Ok((buf, quality, cur_w.max(cur_h)));
        }

        if quality > MIN_QUALITY {
            quality = quality.saturating_sub(QUALITY_STEP).max(MIN_QUALITY);
        } else {
            let new_w = ((cur_w as f32) * SCALE_STEP).round() as u32;
            let new_h = ((cur_h as f32) * SCALE_STEP).round() as u32;
            if new_w.max(new_h) < MIN_RESOLUTION || new_w == 0 || new_h == 0 {
                return Ok((buf, quality, cur_w.max(cur_h)));
            }
            cur_w = new_w;
            cur_h = new_h;
            current_img = image::imageops::resize(
                &current_img,
                cur_w,
                cur_h,
                image::imageops::FilterType::Lanczos3,
            );
            quality = settings.initial_quality.clamp(MIN_QUALITY, 100);
        }
    }
}

/// Construit le chemin de sortie à partir du nom de fichier source et des réglages.
pub fn build_output_path(source_path: &str, settings: &ExportSettings) -> PathBuf {
    let stem = Path::new(source_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("image");

    let filename = format!(
        "{}{}.{}",
        stem,
        settings.suffix,
        settings.format.extension()
    );

    if settings.output_dir.is_empty() {
        Path::new(source_path)
            .parent()
            .unwrap_or(Path::new("."))
            .join(filename)
    } else {
        Path::new(&settings.output_dir).join(filename)
    }
}

/// Exporte une seule image avec les réglages courants du projet.
/// Retourne un `ExportResult` décrivant le fichier produit.
pub fn export_single(project: &Project) -> Result<ExportResult, String> {
    let source_path = project
        .active_image_path
        .as_ref()
        .ok_or("Aucune image active")?;

    let composition = render_composition(project, project.export.output_size_px, false)
        .ok_or("Échec du rendu de la composition")?;

    let (raw_buf, final_quality, final_resolution) =
        encode_within_budget(&composition.image, &project.export)?;

    let clean_buf = strip_metadata(raw_buf, project.export.format);

    let output_path = build_output_path(source_path, &project.export);

    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    std::fs::write(&output_path, &clean_buf).map_err(|e| e.to_string())?;

    Ok(ExportResult {
        final_size_bytes: clean_buf.len() as u64,
        output_path,
        final_quality,
        final_resolution,
    })
}

/// Rendu haute qualité pour la modale de prévisualisation :
/// applique le crop et les calques exactement comme à l'export final.
pub fn preview_render(project: &Project) -> Option<RgbaImage> {
    let preview_size = project.export.output_size_px.min(1280);
    render_composition(project, preview_size, false).map(|c| c.image)
}
