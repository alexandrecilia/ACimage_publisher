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

/// Supprime toutes les métadonnées EXIF/XMP/IPTC/ICC/COM du buffer JPEG.
/// On reconstruit un JPEG minimal en conservant uniquement SOI, APP0 (JFIF),
/// DQT, SOF, DHT, DRI, SOS et EOI.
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
            // APP1–APP15 (EXIF, XMP, IPTC, ICC_PROFILE, Adobe…) et COM : supprimés
            0xE1..=0xEF | 0xFE => {
                if pos + 1 >= data.len() {
                    break;
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if len < 2 || pos + len > data.len() {
                    break;
                }
                pos += len;
            }
            // Tous les autres marqueurs essentiels (APP0, DQT, SOF, DHT, DRI…) : conservés
            _ => {
                if pos + 1 >= data.len() {
                    break;
                }
                let len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
                if len < 2 || pos + len > data.len() {
                    break;
                }
                out.extend_from_slice(&[0xFF, marker]);
                out.extend_from_slice(&data[pos..pos + len]);
                pos += len;
            }
        }
    }

    out
}

/// Supprime tous les chunks de métadonnées PNG (`eXIf`, `tEXt`, `iTXt`, `zTXt`,
/// `iCCP`, `pHYs`, `tIME`, etc.) en ne conservant que les chunks strictement
/// nécessaires aux pixels (`IHDR`, `PLTE`, `IDAT`, `IEND`, `tRNS`).
fn strip_metadata_png(data: Vec<u8>) -> Vec<u8> {
    const SIG: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
    if data.len() < 8 || &data[0..8] != SIG {
        return data;
    }

    let mut out = Vec::with_capacity(data.len());
    out.extend_from_slice(SIG);
    let mut pos = 8usize;

    while pos + 12 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        let chunk_type = &data[pos + 4..pos + 8];
        let total = 12usize.saturating_add(len);
        if pos + total > data.len() {
            break;
        }

        let keep = matches!(chunk_type, b"IHDR" | b"PLTE" | b"IDAT" | b"IEND" | b"tRNS");
        if keep {
            out.extend_from_slice(&data[pos..pos + total]);
        }
        pos += total;

        if chunk_type == b"IEND" {
            break;
        }
    }

    out
}

/// Supprime les chunks de métadonnées WebP (`EXIF`, `XMP `, `ICCP`) et nettoie
/// les drapeaux correspondants dans l'en-tête `VP8X`.
fn strip_metadata_webp(data: Vec<u8>) -> Vec<u8> {
    if data.len() < 12 || &data[0..4] != b"RIFF" || &data[8..12] != b"WEBP" {
        return data;
    }

    let mut body = Vec::with_capacity(data.len());
    body.extend_from_slice(b"WEBP");
    let mut pos = 12usize;

    while pos + 8 <= data.len() {
        let fourcc = &data[pos..pos + 4];
        let chunk_size =
            u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize;
        let padded = chunk_size + (chunk_size % 2);
        if pos + 8 + padded > data.len() {
            break;
        }

        if matches!(fourcc, b"EXIF" | b"XMP " | b"ICCP") {
            pos += 8 + padded;
            continue;
        }

        if fourcc == b"VP8X" && chunk_size >= 1 {
            body.extend_from_slice(fourcc);
            body.extend_from_slice(&data[pos + 4..pos + 8]);
            let mut flags = data[pos + 8];
            // Effacer les bits ICCP (0x20), EXIF (0x08) et XMP (0x04)
            flags &= !(0x20 | 0x08 | 0x04);
            body.push(flags);
            body.extend_from_slice(&data[pos + 9..pos + 8 + padded]);
        } else {
            body.extend_from_slice(&data[pos..pos + 8 + padded]);
        }

        pos += 8 + padded;
    }

    let riff_size = body.len() as u32;
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(&body);
    out
}

/// Supprime toutes les métadonnées selon le format de sortie.
fn strip_metadata(data: Vec<u8>, format: ExportFormat) -> Vec<u8> {
    match format {
        ExportFormat::Jpeg => strip_exif_jpeg(data),
        ExportFormat::Png => strip_metadata_png(data),
        ExportFormat::WebP => strip_metadata_webp(data),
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
