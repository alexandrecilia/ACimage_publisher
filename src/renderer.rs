use std::collections::HashMap;
use std::sync::OnceLock;

use ab_glyph::{FontArc, PxScale};
use image::imageops;
use image::{DynamicImage, GenericImageView, Rgba, RgbaImage};
use imageproc::{drawing, rect};

use crate::model::{CropSettings, LayerKind, Project};

static FONT_BYTES: &[u8] = include_bytes!("../assets/NotoSans-Regular.ttf");

static FONT: OnceLock<FontArc> = OnceLock::new();

fn get_font() -> &'static FontArc {
    FONT.get_or_init(|| FontArc::try_from_slice(FONT_BYTES).expect("Police NotoSans invalide"))
}

/// Ouvre une image depuis le disque (JPEG, PNG, WebP, et HEIC/HEIF sous Windows via WIC/WinRT).
pub fn open_image(path: &str) -> Result<DynamicImage, String> {
    if let Ok(img) = image::open(path) {
        return Ok(img);
    }

    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_lowercase();

    if matches!(ext.as_str(), "heic" | "heif") {
        return decode_heic_via_windows(path);
    }

    image::open(path).map_err(|e| e.to_string())
}

#[cfg(target_os = "windows")]
fn decode_heic_via_windows(path: &str) -> Result<DynamicImage, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let clean_path = path.strip_prefix(r"\\?\").unwrap_or(path);
    let tmp_png = std::env::temp_dir().join(format!(
        "acimage_heic_{}.png",
        uuid::Uuid::new_v4()
    ));
    let tmp_str = tmp_png.to_string_lossy().to_string();

    // Décodage via PresentationCore / WIC (utilise « Microsoft HEIF Decoder » nativement,
    // synchrone et compatible 8-bit / 10-bit / HDR via conversion en Bgra32).
    let ps_script = r#"
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName PresentationCore
$uri = New-Object System.Uri($env:AC_HEIC_SRC)
$decoder = [System.Windows.Media.Imaging.BitmapDecoder]::Create(
    $uri,
    [System.Windows.Media.Imaging.BitmapCreateOptions]::PreservePixelFormat,
    [System.Windows.Media.Imaging.BitmapCacheOption]::OnLoad
)
$frame = $decoder.Frames[0]
$converted = New-Object System.Windows.Media.Imaging.FormatConvertedBitmap
$converted.BeginInit()
$converted.Source = $frame
$converted.DestinationFormat = [System.Windows.Media.PixelFormats]::Bgra32
$converted.EndInit()
$encoder = New-Object System.Windows.Media.Imaging.PngBitmapEncoder
$encoder.Frames.Add([System.Windows.Media.Imaging.BitmapFrame]::Create($converted))
$fs = [System.IO.File]::Open($env:AC_HEIC_DST, [System.IO.FileMode]::Create)
try { $encoder.Save($fs) } finally { $fs.Close() }
"#;

    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", ps_script])
        .env("AC_HEIC_SRC", clean_path)
        .env("AC_HEIC_DST", &tmp_str)
        .creation_flags(CREATE_NO_WINDOW)
        .output();

    let result = match status {
        Ok(out) if out.status.success() && tmp_png.exists() => {
            image::open(&tmp_png).map_err(|e| format!("Lecture PNG temporaire HEIC : {}", e))
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            Err(format!(
                "Impossible de décoder le fichier HEIC (vérifiez que « HEIF Image Extensions » est installé sur Windows). {}",
                err
            ))
        }
        Err(e) => Err(format!("Impossible de lancer le décodeur HEIC : {}", e)),
    };

    let _ = std::fs::remove_file(&tmp_png);
    result
}

#[cfg(not(target_os = "windows"))]
fn decode_heic_via_windows(_path: &str) -> Result<DynamicImage, String> {
    Err("Le décodage HEIC natif n'est disponible que sous Windows.".to_string())
}

/// Cache mémoire des images décodées pour éviter de relire le disque à chaque rendu.
#[derive(Default)]
pub struct RenderCache {
    source_path: Option<String>,
    source_dims: Option<(u32, u32)>,
    preview_base_max_px: u32,
    preview_base: Option<RgbaImage>,
    logos: HashMap<String, RgbaImage>,
}

impl RenderCache {
    pub fn clear_source(&mut self) {
        self.source_path = None;
        self.source_dims = None;
        self.preview_base_max_px = 0;
        self.preview_base = None;
    }

    pub fn get_logo(&mut self, path: &str) -> Option<&RgbaImage> {
        if !self.logos.contains_key(path) {
            let img = image::open(path).ok()?.to_rgba8();
            self.logos.insert(path.to_string(), img);
        }
        self.logos.get(path)
    }

    pub fn get_preview_base(&mut self, path: &str, max_px: u32) -> Option<(u32, u32, &RgbaImage)> {
        let needs_reload = self.source_path.as_deref() != Some(path)
            || self.preview_base.is_none()
            || self.preview_base_max_px < max_px;

        if needs_reload {
            let src_img = open_image(path).ok()?;
            let (src_w, src_h) = src_img.dimensions();
            let src_rgba = src_img.to_rgba8();
            let scale = if src_w >= src_h {
                (max_px as f32 / src_w as f32).min(1.0)
            } else {
                (max_px as f32 / src_h as f32).min(1.0)
            };
            let canvas_w = (src_w as f32 * scale).round().max(1.0) as u32;
            let canvas_h = (src_h as f32 * scale).round().max(1.0) as u32;
            let base = if canvas_w == src_w && canvas_h == src_h {
                src_rgba
            } else {
                imageops::resize(&src_rgba, canvas_w, canvas_h, imageops::FilterType::Triangle)
            };
            self.source_path = Some(path.to_string());
            self.source_dims = Some((src_w, src_h));
            self.preview_base_max_px = max_px;
            self.preview_base = Some(base);
        }

        let (sw, sh) = self.source_dims?;
        Some((sw, sh, self.preview_base.as_ref()?))
    }
}

pub struct RenderedComposition {
    pub image: RgbaImage,
}

/// Calcule le rectangle de crop `(x, y, w, h)` en pixels sur une image `(src_w, src_h)`.
/// Préserve strictement le ratio prédéfini même près des bords.
pub fn crop_rect(src_w: u32, src_h: u32, crop: &CropSettings) -> (u32, u32, u32, u32) {
    let crop_x = (crop.x.clamp(0.0, 1.0) * src_w as f32)
        .round()
        .clamp(0.0, src_w.saturating_sub(1) as f32) as u32;
    let crop_y = (crop.y.clamp(0.0, 1.0) * src_h as f32)
        .round()
        .clamp(0.0, src_h.saturating_sub(1) as f32) as u32;

    let max_w = src_w.saturating_sub(crop_x).max(1);
    let max_h = src_h.saturating_sub(crop_y).max(1);

    let (crop_w, crop_h) = match crop.ratio.aspect() {
        Some(aspect) => {
            let mut w = (crop.width.clamp(0.01, 1.0) * src_w as f32).round().max(1.0);
            let mut h = (w / aspect).round().max(1.0);

            if w > max_w as f32 {
                w = max_w as f32;
                h = (w / aspect).round().max(1.0);
            }
            if h > max_h as f32 {
                h = max_h as f32;
                w = (h * aspect).round().max(1.0);
            }

            let w_u32 = (w as u32).clamp(1, max_w);
            let h_u32 = (h as u32).clamp(1, max_h);
            (w_u32, h_u32)
        }
        None => {
            let w = (crop.width.clamp(0.01, 1.0) * src_w as f32).round() as u32;
            let h = (crop.height.clamp(0.01, 1.0) * src_h as f32).round() as u32;
            (w.clamp(1, max_w), h.clamp(1, max_h))
        }
    };

    (crop_x, crop_y, crop_w, crop_h)
}

/// Normalise les dimensions de `crop` pour correspondre exactement au ratio sélectionné
/// en tenant compte des dimensions réelles `(src_w, src_h)` de l'image source.
pub fn normalize_crop_for_ratio(crop: &mut CropSettings, src_w: u32, src_h: u32) {
    if src_w == 0 || src_h == 0 {
        return;
    }
    crop.x = crop.x.clamp(0.0, 0.99);
    crop.y = crop.y.clamp(0.0, 0.99);
    if let Some(aspect) = crop.ratio.aspect() {
        let mut w_px = (crop.width.clamp(0.05, 1.0) * src_w as f32).min(src_w as f32);
        let mut h_px = w_px / aspect;
        if h_px > src_h as f32 {
            h_px = src_h as f32;
            w_px = h_px * aspect;
        }
        let max_w_px = (1.0 - crop.x) * src_w as f32;
        let max_h_px = (1.0 - crop.y) * src_h as f32;
        if w_px > max_w_px {
            crop.x = (1.0 - w_px / src_w as f32).max(0.0);
        }
        if h_px > max_h_px {
            crop.y = (1.0 - h_px / src_h as f32).max(0.0);
        }
        crop.width = (w_px / src_w as f32).clamp(0.01, 1.0);
        crop.height = (h_px / src_h as f32).clamp(0.01, 1.0);
    } else {
        crop.width = crop.width.clamp(0.05, 1.0 - crop.x);
        crop.height = crop.height.clamp(0.05, 1.0 - crop.y);
    }
}

/// Applique le crop selon les paramètres (optionnel, avec différents ratios).
/// `fast = true` → filtre Triangle (live canvas), `false` → Lanczos3 (export).
pub fn apply_crop(
    src: &DynamicImage,
    crop: &CropSettings,
    output_px: u32,
    fast: bool,
) -> DynamicImage {
    let filter = if fast {
        imageops::FilterType::Triangle
    } else {
        imageops::FilterType::Lanczos3
    };

    if !crop.enabled {
        // Pas de crop : redimensionner l'image entière en conservant le ratio
        return src.resize(output_px, output_px, filter);
    }

    let (src_w, src_h) = src.dimensions();
    let (crop_x, crop_y, crop_w, crop_h) = crop_rect(src_w, src_h, crop);
    let cropped = src.crop_imm(crop_x, crop_y, crop_w, crop_h);
    cropped.resize(output_px, output_px, filter)
}

fn resize_logo_preserve_aspect(rgba: &RgbaImage, w_px: u32, h_px: u32, fast: bool) -> RgbaImage {
    let (orig_w, orig_h) = rgba.dimensions();
    let orig_aspect = orig_w as f32 / orig_h.max(1) as f32;
    let target_aspect = w_px.max(1) as f32 / h_px.max(1) as f32;

    let (final_w, final_h) = if orig_aspect > target_aspect {
        (w_px, (w_px as f32 / orig_aspect).round() as u32)
    } else {
        ((h_px as f32 * orig_aspect).round() as u32, h_px)
    };

    let filter = if fast {
        imageops::FilterType::Triangle
    } else {
        imageops::FilterType::Lanczos3
    };
    imageops::resize(rgba, final_w.max(1), final_h.max(1), filter)
}

fn blit_logo(canvas: &mut RgbaImage, logo: &RgbaImage, x: i32, y: i32, opacity: f32) {
    let (lw, lh) = logo.dimensions();
    let (cw, ch) = canvas.dimensions();
    let op = opacity.clamp(0.0, 1.0);
    if op <= 0.0 {
        return;
    }

    let start_lx = (-x).max(0) as u32;
    let start_ly = (-y).max(0) as u32;
    let end_lx = (cw as i32 - x).clamp(0, lw as i32) as u32;
    let end_ly = (ch as i32 - y).clamp(0, lh as i32) as u32;

    for ly in start_ly..end_ly {
        let cy = (y + ly as i32) as u32;
        for lx in start_lx..end_lx {
            let cx = (x + lx as i32) as u32;
            let src_px = logo.get_pixel(lx, ly);
            let src_a = (src_px[3] as f32 / 255.0) * op;
            if src_a < f32::EPSILON {
                continue;
            }
            let dst_px = canvas.get_pixel(cx, cy);
            let dst_a = dst_px[3] as f32 / 255.0;
            let out_a = src_a + dst_a * (1.0 - src_a);
            if out_a < f32::EPSILON {
                continue;
            }

            let inv_out = 1.0 / out_a;
            let s_factor = src_a * inv_out;
            let d_factor = dst_a * (1.0 - src_a) * inv_out;

            canvas.put_pixel(
                cx,
                cy,
                Rgba([
                    (src_px[0] as f32 * s_factor + dst_px[0] as f32 * d_factor).round() as u8,
                    (src_px[1] as f32 * s_factor + dst_px[1] as f32 * d_factor).round() as u8,
                    (src_px[2] as f32 * s_factor + dst_px[2] as f32 * d_factor).round() as u8,
                    (out_a * 255.0).round() as u8,
                ]),
            );
        }
    }
}

fn draw_text_layer(
    canvas: &mut RgbaImage,
    text: &str,
    font_size_ratio: f32,
    full_img_h_scaled: f32,
    color: [u8; 4],
    x: i32,
    y: i32,
    opacity: f32,
) {
    let font = get_font();
    let px_size = (font_size_ratio * full_img_h_scaled).max(8.0);
    let scale = PxScale::from(px_size);
    let a = (color[3] as f32 / 255.0 * opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
    let text_color = Rgba([color[0], color[1], color[2], a]);
    drawing::draw_text_mut(canvas, text_color, x, y, scale, font, text);
}

/// Dessine les calques sur `canvas` en utilisant un repère exprimé sur l'image source entière
/// `(src_w, src_h)`, translaté de `(-origin_x, -origin_y)` puis mis à l'échelle par `(scale_x, scale_y)`.
///
/// L'ordre suit la spécification (§5) : les calques plus haut dans la liste (indice 0)
/// sont prioritaires et sont donc dessinés en dernier (au-dessus).
fn draw_layers_transformed(
    canvas: &mut RgbaImage,
    project: &Project,
    src_w: f32,
    src_h: f32,
    origin_x: f32,
    origin_y: f32,
    scale_x: f32,
    scale_y: f32,
    fast: bool,
    cache: Option<&mut RenderCache>,
) {
    let mut local_cache;
    let cache = match cache {
        Some(c) => c,
        None => {
            local_cache = RenderCache::default();
            &mut local_cache
        }
    };

    for layer in project.layers.iter().rev() {
        if !layer.visible {
            continue;
        }

        let abs_x = ((layer.x * src_w - origin_x) * scale_x).round() as i32;
        let abs_y = ((layer.y * src_h - origin_y) * scale_y).round() as i32;
        let abs_w = (layer.width * src_w * scale_x).round().max(1.0) as u32;
        let abs_h = (layer.height * src_h * scale_y).round().max(1.0) as u32;

        match &layer.kind {
            LayerKind::Logo { path } => {
                if let Some(orig) = cache.get_logo(path) {
                    let logo = resize_logo_preserve_aspect(orig, abs_w, abs_h, fast);
                    blit_logo(canvas, &logo, abs_x, abs_y, layer.opacity);
                }
            }
            LayerKind::Text {
                content,
                font_size_ratio,
                color,
            } => {
                draw_text_layer(
                    canvas,
                    content,
                    *font_size_ratio,
                    src_h * scale_y,
                    *color,
                    abs_x,
                    abs_y,
                    layer.opacity,
                );
            }
        }
    }
}

/// Rendu complet de la composition pour l'export.
/// Les calques sont positionnés dans le repère de l'image source entière pour correspondre
/// exactement à l'aperçu interactif, même lorsque le crop est activé.
pub fn render_composition(
    project: &Project,
    output_px: u32,
    fast: bool,
) -> Option<RenderedComposition> {
    let source_path = project.active_image_path.as_ref()?;
    let src_img = open_image(source_path).ok()?;
    let (src_w, src_h) = src_img.dimensions();

    let (origin_x, origin_y, crop_w, crop_h) = if project.crop.enabled {
        crop_rect(src_w, src_h, &project.crop)
    } else {
        (0, 0, src_w, src_h)
    };

    let cropped = apply_crop(&src_img, &project.crop, output_px, fast);
    let mut canvas: RgbaImage = cropped.to_rgba8();
    let canvas_w = canvas.width();
    let canvas_h = canvas.height();

    let scale_x = canvas_w as f32 / crop_w.max(1) as f32;
    let scale_y = canvas_h as f32 / crop_h.max(1) as f32;

    draw_layers_transformed(
        &mut canvas,
        project,
        src_w as f32,
        src_h as f32,
        origin_x as f32,
        origin_y as f32,
        scale_x,
        scale_y,
        fast,
        None,
    );

    Some(RenderedComposition { image: canvas })
}

/// Rendu de l'image source entière avec superposition du contour blanc de crop (sous les calques)
/// puis des calques par-dessus.
pub fn render_live_preview(project: &Project, max_px: u32, fast: bool) -> Option<RgbaImage> {
    let mut cache = RenderCache::default();
    render_live_preview_cached(project, max_px, fast, &mut cache)
}

/// Variante utilisant un `RenderCache` pour éviter tout décodage disque répété.
pub fn render_live_preview_cached(
    project: &Project,
    max_px: u32,
    fast: bool,
    cache: &mut RenderCache,
) -> Option<RgbaImage> {
    let source_path = project.active_image_path.as_ref()?.clone();

    let (src_w, src_h, mut canvas) = if fast {
        let (sw, sh, base) = cache.get_preview_base(&source_path, max_px)?;
        let (bw, bh) = base.dimensions();
        let scale = if bw >= bh {
            max_px as f32 / bw as f32
        } else {
            max_px as f32 / bh as f32
        };
        let canvas_w = (bw as f32 * scale).round().max(1.0) as u32;
        let canvas_h = (bh as f32 * scale).round().max(1.0) as u32;
        let img = if canvas_w == bw && canvas_h == bh {
            base.clone()
        } else {
            imageops::resize(base, canvas_w, canvas_h, imageops::FilterType::Triangle)
        };
        (sw, sh, img)
    } else {
        let src_img = open_image(&source_path).ok()?;
        let (sw, sh) = src_img.dimensions();
        let scale = if sw >= sh {
            max_px as f32 / sw as f32
        } else {
            max_px as f32 / sh as f32
        };
        let canvas_w = (sw as f32 * scale).round().max(1.0) as u32;
        let canvas_h = (sh as f32 * scale).round().max(1.0) as u32;
        let img = imageops::resize(
            &src_img.to_rgba8(),
            canvas_w,
            canvas_h,
            imageops::FilterType::Lanczos3,
        );
        (sw, sh, img)
    };

    let (canvas_w, canvas_h) = canvas.dimensions();
    let scale_x = canvas_w as f32 / src_w.max(1) as f32;
    let scale_y = canvas_h as f32 / src_h.max(1) as f32;

    // Contour blanc de crop dessiné AU-DESSUS de l'image mais SOUS les calques (§3, §7).
    if project.crop.enabled {
        let (crop_x, crop_y, crop_w, crop_h) = crop_rect(src_w, src_h, &project.crop);
        let scaled_crop_x = (crop_x as f32 * scale_x).round() as i32;
        let scaled_crop_y = (crop_y as f32 * scale_y).round() as i32;
        let scaled_crop_w = (crop_w as f32 * scale_x).round().max(1.0) as u32;
        let scaled_crop_h = (crop_h as f32 * scale_y).round().max(1.0) as u32;

        let border = Rgba([255, 255, 255, 235]);
        let thickness = if canvas_w.max(canvas_h) > 800 { 2 } else { 1 };
        for t in 0..thickness {
            let rx = scaled_crop_x + t;
            let ry = scaled_crop_y + t;
            let rw = scaled_crop_w.saturating_sub((t * 2) as u32).max(1);
            let rh = scaled_crop_h.saturating_sub((t * 2) as u32).max(1);
            drawing::draw_hollow_rect_mut(&mut canvas, rect::Rect::at(rx, ry).of_size(rw, rh), border);
        }
    }

    draw_layers_transformed(
        &mut canvas,
        project,
        src_w as f32,
        src_h as f32,
        0.0,
        0.0,
        scale_x,
        scale_y,
        fast,
        Some(cache),
    );

    Some(canvas)
}
