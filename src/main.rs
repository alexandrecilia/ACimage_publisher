#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod export;
mod model;
mod renderer;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{
    self, Color32, ColorImage, Context, FontData, FontDefinitions, FontFamily, Pos2, Rect, Stroke,
    TextureHandle, TextureOptions, Vec2,
};
use image::RgbaImage;
use model::{BatchItem, BatchStatus, CropRatio, ExportFormat, Language, Layer, Project};
use uuid::Uuid;

const NOTO_SANS_BYTES: &[u8] = include_bytes!("../assets/NotoSans-Regular.ttf");

#[inline]
fn tr<'a>(lang: Language, fr: &'a str, en: &'a str) -> &'a str {
    match lang {
        Language::Fr => fr,
        Language::En => en,
    }
}

/// Retourne la position réelle du curseur dans la fenêtre en points logiques egui,
/// y compris pendant un glisser-déposer OLE depuis l'Explorateur Windows.
fn real_pointer_pos(ctx: &Context) -> Option<Pos2> {
    #[cfg(target_os = "windows")]
    {
        #[repr(C)]
        struct WinPoint {
            x: i32,
            y: i32,
        }
        extern "system" {
            fn GetCursorPos(lp_point: *mut WinPoint) -> i32;
        }
        if let Some(inner) = ctx.input(|i| i.viewport().inner_rect) {
            let ppp = ctx.pixels_per_point().max(0.01);
            let mut pt = WinPoint { x: 0, y: 0 };
            if unsafe { GetCursorPos(&mut pt) } != 0 {
                return Some(Pos2::new(
                    pt.x as f32 / ppp - inner.min.x,
                    pt.y as f32 / ppp - inner.min.y,
                ));
            }
        }
    }
    ctx.input(|i| {
        i.pointer
            .latest_pos()
            .or_else(|| i.pointer.hover_pos())
            .or_else(|| i.pointer.interact_pos())
    })
}

// ── Drag state ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DragHandle {
    Body,
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

struct DragState {
    layer_id: Uuid,
    handle: DragHandle,
}

struct CropDragState {
    start_cursor: Pos2,
    start_x: f32,
    start_y: f32,
    start_w: f32,
    start_h: f32,
    handle: Option<DragHandle>,
}

// ── Messages async ────────────────────────────────────────────────────────────

enum BatchMsg {
    Started(usize),
    Done { index: usize, size_bytes: u64 },
    Error { index: usize, message: String },
    Finished,
}

struct SourceLoadResult {
    path: String,
    src_dims: (u32, u32),
    preview_img: RgbaImage,
}

// ── AppState ──────────────────────────────────────────────────────────────────

struct AppState {
    project: Project,
    project_path: Option<String>,
    batch_queue: Vec<BatchItem>,
    preview_texture: Option<TextureHandle>,
    show_preview_modal: bool,
    show_about_modal: bool,
    status_message: String,
    selected_layer_id: Option<Uuid>,

    // Cache GPU pour un positionnement fluide à 60 FPS des watermarks
    source_texture: Option<TextureHandle>,
    source_texture_size: Option<[usize; 2]>,
    source_image_dimensions: Option<(u32, u32)>,
    logo_textures: HashMap<String, Option<TextureHandle>>,

    // Interaction canvas
    comp_dirty: bool,
    drag: Option<DragState>,
    crop_drag: Option<CropDragState>,

    // Rendu et chargement asynchrones (threads de fond)
    render_cache: Arc<Mutex<renderer::RenderCache>>,
    source_loading: Arc<AtomicBool>,
    source_load_result: Arc<Mutex<Option<SourceLoadResult>>>,
    comp_rendering: Arc<AtomicBool>,
    last_dirty_time: Instant,

    // Export / Batch asynchrone
    export_running: Arc<AtomicBool>,
    export_result_rx: Option<Receiver<Result<export::ExportResult, String>>>,
    batch_running: bool,
    batch_rx: Option<Receiver<BatchMsg>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            project: Project::default(),
            project_path: None,
            batch_queue: Vec::new(),
            preview_texture: None,
            show_preview_modal: false,
            show_about_modal: false,
            status_message: String::from("Prêt."),
            selected_layer_id: None,
            source_texture: None,
            source_texture_size: None,
            source_image_dimensions: None,
            logo_textures: HashMap::new(),
            comp_dirty: false,
            drag: None,
            crop_drag: None,
            render_cache: Arc::new(Mutex::new(renderer::RenderCache::default())),
            source_loading: Arc::new(AtomicBool::new(false)),
            source_load_result: Arc::new(Mutex::new(None)),
            comp_rendering: Arc::new(AtomicBool::new(false)),
            last_dirty_time: Instant::now(),
            export_running: Arc::new(AtomicBool::new(false)),
            export_result_rx: None,
            batch_running: false,
            batch_rx: None,
        }
    }
}

impl AppState {
    /// Marque la composition comme modifiée et réinitialise le timer de debounce (150 ms).
    fn mark_dirty(&mut self) {
        self.comp_dirty = true;
        self.last_dirty_time = Instant::now();
    }

    /// Définit l'image source active, réinitialise le cache associé et lance le chargement asynchrone.
    fn set_active_image(&mut self, path: String, ctx: &Context, status: &str) {
        self.project.active_image_path = Some(path.clone());
        self.source_texture = None;
        self.source_texture_size = None;
        self.source_image_dimensions = None;
        if let Ok(mut cache) = self.render_cache.lock() {
            cache.clear_source();
        }
        self.status_message = status.to_string();
        self.kick_load_source_async(path, ctx);
        self.mark_dirty();
    }

    /// Charge et redimensionne l'image source en arrière-plan (avec secours synchrone si besoin).
    fn kick_load_source_async(&self, path: String, ctx: &Context) {
        if self.source_loading.swap(true, Ordering::Relaxed) {
            return;
        }
        let cache = Arc::clone(&self.render_cache);
        let result = Arc::clone(&self.source_load_result);
        let flag = Arc::clone(&self.source_loading);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let loaded = {
                if let Ok(mut guard) = cache.lock() {
                    guard.get_preview_base(&path, 1280).map(|(sw, sh, base)| {
                        SourceLoadResult {
                            path: path.clone(),
                            src_dims: (sw, sh),
                            preview_img: base.clone(),
                        }
                    })
                } else {
                    None
                }
            };
            if let Ok(mut out) = result.lock() {
                *out = loaded;
            }
            flag.store(false, Ordering::Relaxed);
            ctx_clone.request_repaint();
        });
    }

    /// Charge et met en cache GPU une texture de logo PNG (décodée une seule fois).
    fn get_or_load_logo_texture(&mut self, ctx: &Context, path: &str) -> Option<&TextureHandle> {
        if !self.logo_textures.contains_key(path) {
            let tex = {
                let mut cache = self.render_cache.lock().ok()?;
                cache.get_logo(path).map(|img| {
                    let (w, h) = img.dimensions();
                    let pixels: Vec<Color32> = img
                        .pixels()
                        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
                        .collect();
                    let color_img = ColorImage {
                        size: [w as usize, h as usize],
                        pixels,
                    };
                    ctx.load_texture(format!("logo_{}", path), color_img, TextureOptions::LINEAR)
                })
            };
            self.logo_textures.insert(path.to_string(), tex);
        }
        self.logo_textures.get(path).and_then(|o| o.as_ref())
    }

    /// Lance un rendu asynchrone rapide (débouncé) utilisant le cache mémoire.
    fn kick_render_async_with_px(&self, ctx: &Context, max_px: u32) {
        if self.comp_rendering.load(Ordering::Relaxed) {
            return;
        }
        if self.project.active_image_path.is_none() {
            return;
        }
        self.comp_rendering.store(true, Ordering::Relaxed);
        let project = self.project.clone();
        let cache = Arc::clone(&self.render_cache);
        let flag = Arc::clone(&self.comp_rendering);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            if let Ok(mut guard) = cache.lock() {
                let _ = renderer::render_live_preview_cached(&project, max_px, true, &mut guard);
            }
            flag.store(false, Ordering::Relaxed);
            ctx_clone.request_repaint();
        });
    }

    fn generate_preview(&mut self, ctx: &Context) {
        match export::preview_render(&self.project) {
            Some(img) => {
                let (w, h) = img.dimensions();
                let pixels: Vec<Color32> = img
                    .pixels()
                    .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
                    .collect();
                let color_img = ColorImage {
                    size: [w as usize, h as usize],
                    pixels,
                };
                self.preview_texture =
                    Some(ctx.load_texture("preview", color_img, TextureOptions::LINEAR));
                self.show_preview_modal = true;
                self.status_message = "Prévisualisation générée.".to_string();
            }
            None => {
                self.status_message = "Impossible de générer la prévisualisation.".to_string();
            }
        }
    }

    fn export_single_async(&mut self, ctx: &Context) {
        if self.export_running.load(Ordering::Relaxed) {
            return;
        }
        if self.project.active_image_path.is_none() {
            self.status_message = "Erreur export : Aucune image active".to_string();
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.export_result_rx = Some(rx);
        self.export_running.store(true, Ordering::Relaxed);
        self.status_message = "Export en cours…".to_string();

        let project = self.project.clone();
        let flag = Arc::clone(&self.export_running);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let res = export::export_single(&project);
            let _ = tx.send(res);
            flag.store(false, Ordering::Relaxed);
            ctx_clone.request_repaint();
        });
    }

    fn save_project_to(&mut self, path: &str) {
        match serde_json::to_string_pretty(&self.project) {
            Ok(json) => match std::fs::write(path, &json) {
                Ok(_) => {
                    self.project_path = Some(path.to_string());
                    self.status_message = format!("Projet sauvegardé : {}", path);
                }
                Err(e) => {
                    self.status_message = format!("Erreur sauvegarde : {}", e);
                }
            },
            Err(e) => {
                self.status_message = format!("Erreur sérialisation : {}", e);
            }
        }
    }

    fn load_project_from(&mut self, path: &str, ctx: &Context) {
        match std::fs::read_to_string(path) {
            Ok(json) => match serde_json::from_str::<Project>(&json) {
                Ok(proj) => {
                    self.project = proj;
                    self.project_path = Some(path.to_string());
                    self.selected_layer_id = None;
                    self.source_texture = None;
                    self.source_texture_size = None;
                    self.source_image_dimensions = None;
                    self.logo_textures.clear();
                    if let Ok(mut cache) = self.render_cache.lock() {
                        cache.clear_source();
                    }
                    if let Some(img_path) = self.project.active_image_path.clone() {
                        self.kick_load_source_async(img_path, ctx);
                    }
                    self.mark_dirty();
                    self.status_message = format!("Projet chargé : {}", path);
                }
                Err(e) => {
                    self.status_message = format!("Erreur lecture projet : {}", e);
                }
            },
            Err(e) => {
                self.status_message = format!("Impossible d'ouvrir le fichier : {}", e);
            }
        }
    }
}

// ── App ───────────────────────────────────────────────────────────────────────

struct AcImageStudioApp {
    state: AppState,
}

impl Default for AcImageStudioApp {
    fn default() -> Self {
        Self {
            state: AppState::default(),
        }
    }
}

impl eframe::App for AcImageStudioApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        // ── Récupération du chargement asynchrone de l'image source ──────────
        if let Ok(mut guard) = self.state.source_load_result.try_lock() {
            if let Some(res) = guard.take() {
                if self.state.project.active_image_path.as_deref() == Some(res.path.as_str()) {
                    let (w, h) = res.preview_img.dimensions();
                    let pixels: Vec<Color32> = res
                        .preview_img
                        .pixels()
                        .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
                        .collect();
                    let color_img = ColorImage {
                        size: [w as usize, h as usize],
                        pixels,
                    };
                    self.state.source_texture_size = Some([w as usize, h as usize]);
                    self.state.source_texture =
                        Some(ctx.load_texture("source_base", color_img, TextureOptions::LINEAR));
                    self.state.source_image_dimensions = Some(res.src_dims);
                    renderer::normalize_crop_for_ratio(
                        &mut self.state.project.crop,
                        res.src_dims.0,
                        res.src_dims.1,
                    );
                }
            }
        }

        // ── Récupération du résultat d'export asynchrone ─────────────────────
        if let Some(ref rx) = self.state.export_result_rx {
            if let Ok(res) = rx.try_recv() {
                match res {
                    Ok(result) => {
                        self.state.status_message = format!(
                            "Exporté : {} ({} ko, qualité {}, {} px)",
                            result.output_path.display(),
                            result.final_size_bytes / 1024,
                            result.final_quality,
                            result.final_resolution,
                        );
                    }
                    Err(e) => {
                        self.state.status_message = format!("Erreur export : {}", e);
                    }
                }
                self.state.export_result_rx = None;
            }
        }

        // ── Récupération de l'avancement du batch asynchrone ─────────────────
        let mut batch_finished = false;
        if let Some(ref rx) = self.state.batch_rx {
            while let Ok(msg) = rx.try_recv() {
                match msg {
                    BatchMsg::Started(idx) => {
                        if let Some(item) = self.state.batch_queue.get_mut(idx) {
                            item.status = BatchStatus::Processing;
                        }
                    }
                    BatchMsg::Done { index, size_bytes } => {
                        if let Some(item) = self.state.batch_queue.get_mut(index) {
                            item.status = BatchStatus::Done;
                            item.output_size_bytes = Some(size_bytes);
                        }
                    }
                    BatchMsg::Error { index, message } => {
                        if let Some(item) = self.state.batch_queue.get_mut(index) {
                            item.status = BatchStatus::Error(message);
                        }
                    }
                    BatchMsg::Finished => {
                        batch_finished = true;
                    }
                }
            }
        }
        if batch_finished {
            self.state.batch_running = false;
            self.state.batch_rx = None;
            let done_count = self
                .state
                .batch_queue
                .iter()
                .filter(|i| i.status == BatchStatus::Done)
                .count();
            let err_count = self
                .state
                .batch_queue
                .iter()
                .filter(|i| matches!(i.status, BatchStatus::Error(_)))
                .count();
            self.state.status_message = format!(
                "Batch terminé : {} exporté(s), {} erreur(s).",
                done_count, err_count
            );
        }

        let lang = self.state.project.language;

        // ── Menu ──────────────────────────────────────────────────────────────
        egui::TopBottomPanel::top("menu_bar").show(ctx, |ui| {
            egui::menu::bar(ui, |ui| {
                ui.menu_button(tr(lang, "Fichier", "File"), |ui| {
                    if ui.button(tr(lang, "🆕  Nouveau projet", "🆕  New project")).clicked() {
                        let current_lang = self.state.project.language;
                        self.state.project = Project::default();
                        self.state.project.language = current_lang;
                        self.state.project_path = None;
                        self.state.selected_layer_id = None;
                        self.state.source_texture = None;
                        self.state.source_texture_size = None;
                        self.state.source_image_dimensions = None;
                        self.state.logo_textures.clear();
                        if let Ok(mut cache) = self.state.render_cache.lock() {
                            cache.clear_source();
                        }
                        self.state.comp_dirty = false;
                        self.state.batch_queue.clear();
                        self.state.status_message =
                            tr(lang, "Nouveau projet créé.", "New project created.").to_string();
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button(tr(lang, "📂  Ouvrir projet…", "📂  Open project…")).clicked() {
                        if let Some(path) = rfd_open_file(
                            tr(lang, "Projets ACimage_publisher", "ACimage_publisher Projects"),
                            &["acproj", "json"],
                        ) {
                            self.state.load_project_from(&path, ctx);
                        }
                        ui.close_menu();
                    }
                    let save_label = if self.state.project_path.is_some() {
                        tr(lang, "💾  Sauvegarder", "💾  Save")
                    } else {
                        tr(lang, "💾  Sauvegarder…", "💾  Save…")
                    };
                    if ui.button(save_label).clicked() {
                        let path = if let Some(ref p) = self.state.project_path {
                            Some(p.clone())
                        } else {
                            rfd_save_file("acproj", lang)
                        };
                        if let Some(p) = path {
                            self.state.save_project_to(&p);
                        }
                        ui.close_menu();
                    }
                    if ui.button(tr(lang, "💾  Sauvegarder sous…", "💾  Save as…")).clicked() {
                        if let Some(path) = rfd_save_file("acproj", lang) {
                            self.state.save_project_to(&path);
                        }
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button(tr(lang, "🖼  Ouvrir image…", "🖼  Open image…")).clicked() {
                        if let Some(path) = rfd_open_file(
                            "Images",
                            &["png", "jpg", "jpeg", "webp", "heic", "heif"],
                        ) {
                            self.state.set_active_image(
                                path,
                                ctx,
                                tr(lang, "Image chargée.", "Image loaded."),
                            );
                        }
                        ui.close_menu();
                    }
                    if ui
                        .button(tr(lang, "➕  Ajouter à la file batch…", "➕  Add to batch queue…"))
                        .clicked()
                    {
                        for path in rfd_open_files(
                            "Images",
                            &["png", "jpg", "jpeg", "webp", "heic", "heif"],
                        ) {
                            self.state.batch_queue.push(BatchItem::new(path));
                        }
                        ui.close_menu();
                    }
                    ui.separator();
                    if ui.button(tr(lang, "Quitter", "Quit")).clicked() {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button(tr(lang, "?  À propos", "?  About")).clicked() {
                        self.state.show_about_modal = true;
                    }
                    ui.separator();
                    egui::ComboBox::from_id_source("ui_language")
                        .width(95.0)
                        .selected_text(self.state.project.language.label())
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_value(
                                    &mut self.state.project.language,
                                    Language::Fr,
                                    "Français",
                                )
                                .changed()
                            {
                                self.state.status_message = "Langue : Français".to_string();
                            }
                            if ui
                                .selectable_value(
                                    &mut self.state.project.language,
                                    Language::En,
                                    "English",
                                )
                                .changed()
                            {
                                self.state.status_message = "Language: English".to_string();
                            }
                        });
                });
            });
        });

        // ── Barre de statut ────────────────────────────────────────────────────
        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let busy = self.state.source_loading.load(Ordering::Relaxed)
                    || self.state.comp_rendering.load(Ordering::Relaxed)
                    || self.state.export_running.load(Ordering::Relaxed)
                    || self.state.batch_running;
                if busy {
                    ui.spinner();
                }
                ui.label(&self.state.status_message);
            });
        });

        // ── File batch ────────────────────────────────────────────────────────
        let hovering_files = ctx.input(|i| !i.raw.hovered_files.is_empty());
        let batch_panel_resp = egui::TopBottomPanel::bottom("batch_panel")
            .resizable(true)
            .min_height(130.0)
            .default_height(160.0)
            .show(ctx, |ui| {
                ui.heading(tr(lang, "File batch", "Batch Queue"));
                ui.add_space(4.0);

                // Zone de dépôt clairement matérialisée (même style et surbrillance que Logos / Image source)
                let prev_drop_rect = ctx
                    .data(|d| d.get_temp::<Rect>(egui::Id::new("batch_drop_rect")))
                    .unwrap_or(Rect::NOTHING);
                let drop_pos_now = real_pointer_pos(ctx);
                let hovering_over_batch = ui.rect_contains_pointer(prev_drop_rect)
                    || (hovering_files && drop_pos_now.map_or(false, |p| prev_drop_rect.contains(p)));
                let drop_fill = if hovering_over_batch {
                    Color32::from_rgb(36, 62, 92)
                } else {
                    Color32::from_rgb(28, 38, 52)
                };
                let drop_stroke = if hovering_over_batch {
                    Stroke::new(2.5_f32, Color32::from_rgb(100, 200, 255))
                } else {
                    Stroke::new(2.0_f32, Color32::from_rgb(95, 150, 220))
                };

                let batch_frame_resp = egui::Frame::none()
                    .fill(drop_fill)
                    .stroke(drop_stroke)
                    .rounding(8.0)
                    .inner_margin(egui::Margin::symmetric(12.0, 12.0))
                    .show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if self.state.batch_queue.is_empty() {
                            ui.vertical_centered(|ui| {
                                ui.add_space(8.0);
                                ui.colored_label(
                                    Color32::from_rgb(215, 232, 255),
                                    egui::RichText::new(tr(
                                        lang,
                                        "📥  Zone de dépôt batch : glisser-déposer des images ici (JPEG · PNG · WebP · HEIC)",
                                        "📥  Batch drop zone: drag and drop images here (JPEG · PNG · WebP · HEIC)",
                                    ))
                                    .size(14.0),
                                );
                                ui.add_space(2.0);
                                ui.colored_label(
                                    Color32::from_rgb(155, 180, 210),
                                    tr(
                                        lang,
                                        "ou utiliser Fichier > Ajouter à la file batch…",
                                        "or use File > Add to batch queue…",
                                    ),
                                );
                                ui.add_space(8.0);
                            });
                        } else {
                            ui.colored_label(
                                Color32::from_rgb(155, 185, 220),
                                egui::RichText::new(tr(
                                    lang,
                                    "📥  Déposez d'autres images ici pour les ajouter au batch",
                                    "📥  Drop more images here to add them to the batch",
                                ))
                                .small(),
                            );
                            ui.add_space(4.0);
                            egui::ScrollArea::horizontal().show(ui, |ui| {
                                let mut load_from_batch: Option<String> = None;
                                ui.horizontal(|ui| {
                                    for item in &self.state.batch_queue {
                                        let is_active = self
                                            .state
                                            .project
                                            .active_image_path
                                            .as_deref()
                                            == Some(item.source_path.as_str());
                                        let (label, color, status_tip) = match &item.status {
                                            BatchStatus::Pending => (
                                                format!("⏳ {}", item.filename()),
                                                Color32::from_gray(205),
                                                tr(lang, "En attente", "Pending").to_string(),
                                            ),
                                            BatchStatus::Processing => (
                                                format!("⚙ {}", item.filename()),
                                                Color32::YELLOW,
                                                tr(lang, "En cours…", "Processing…").to_string(),
                                            ),
                                            BatchStatus::Done => {
                                                let size_txt = item
                                                    .output_size_bytes
                                                    .map(|b| {
                                                        format!(
                                                            " ({} {})",
                                                            b / 1024,
                                                            tr(lang, "ko", "KB")
                                                        )
                                                    })
                                                    .unwrap_or_default();
                                                (
                                                    format!("✓ {}{}", item.filename(), size_txt),
                                                    Color32::GREEN,
                                                    format!(
                                                        "{}{}",
                                                        tr(lang, "Exporté", "Exported"),
                                                        size_txt
                                                    ),
                                                )
                                            }
                                            BatchStatus::Error(err) => (
                                                format!("✗ {}", item.filename()),
                                                Color32::RED,
                                                format!(
                                                    "{} : {}",
                                                    tr(lang, "Erreur", "Error"),
                                                    err
                                                ),
                                            ),
                                        };
                                        let tooltip = format!(
                                            "{}\n{}",
                                            status_tip,
                                            tr(
                                                lang,
                                                "Cliquer pour afficher comme image principale",
                                                "Click to display as main image",
                                            )
                                        );
                                        let resp = ui
                                            .selectable_label(
                                                is_active,
                                                egui::RichText::new(label).color(color),
                                            )
                                            .on_hover_text(tooltip);
                                        if resp.clicked() {
                                            load_from_batch = Some(item.source_path.clone());
                                        }
                                        ui.separator();
                                    }
                                });
                                if let Some(path) = load_from_batch {
                                    self.state.set_active_image(
                                        path,
                                        ctx,
                                        tr(
                                            lang,
                                            "Image du batch affichée.",
                                            "Batch image loaded as main image.",
                                        ),
                                    );
                                }
                            });
                        }
                    });
                ctx.data_mut(|d| {
                    d.insert_temp(
                        egui::Id::new("batch_drop_rect"),
                        batch_frame_resp.response.rect,
                    )
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let can_run = !self.state.batch_running
                        && self
                            .state
                            .batch_queue
                            .iter()
                            .any(|i| i.status == BatchStatus::Pending);
                    if ui
                        .add_enabled(
                            can_run,
                            egui::Button::new(tr(lang, "▶ Lancer le batch", "▶ Run batch")),
                        )
                        .clicked()
                    {
                        self.run_batch_async(ctx);
                    }
                    if ui
                        .add_enabled(
                            !self.state.batch_running,
                            egui::Button::new(tr(lang, "🗑 Vider", "🗑 Clear")),
                        )
                        .clicked()
                    {
                        self.state.batch_queue.clear();
                    }
                });
            });
        let batch_panel_rect = batch_panel_resp.response.rect;
        let drop_pos = real_pointer_pos(ctx);

        // ── 3 colonnes ────────────────────────────────────────────────────────
        let mut logo_zone_rect = Rect::NOTHING;
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.columns(3, |cols| {
                logo_zone_rect = self.draw_assets_panel(&mut cols[0], ctx);
                self.draw_comp_panel(&mut cols[1], ctx);
                self.draw_export_panel(&mut cols[2], ctx);
            });
        });

        // ── Modale preview ────────────────────────────────────────────────────
        if self.state.show_preview_modal {
            egui::Window::new(tr(lang, "Prévisualisation", "Preview"))
                .collapsible(false)
                .resizable(true)
                .default_size([720.0, 680.0])
                .show(ctx, |ui| {
                    if let Some(tex) = &self.state.preview_texture {
                        let size = tex.size_vec2();
                        let avail = ui.available_size();
                        let max_h = (avail.y - 44.0).max(50.0);
                        let scale = (avail.x / size.x).min(max_h / size.y).min(1.0);
                        ui.add(egui::Image::new(tex).fit_to_exact_size(size * scale));
                    } else {
                        ui.label(tr(
                            lang,
                            "Aucune prévisualisation disponible.",
                            "No preview available.",
                        ));
                    }
                    ui.separator();
                    if ui.button(tr(lang, "Fermer", "Close")).clicked() {
                        self.state.show_preview_modal = false;
                    }
                });
        }

        // ── Modale À propos ───────────────────────────────────────────────────
        if self.state.show_about_modal {
            egui::Window::new(tr(lang, "À propos", "About"))
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
                .show(ctx, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.heading("ACimage_publisher");
                        ui.add_space(4.0);
                        ui.label(format!(
                            "{} {}",
                            tr(lang, "Version", "Version"),
                            env!("CARGO_PKG_VERSION")
                        ));
                        ui.add_space(8.0);
                        ui.hyperlink_to(
                            "https://github.com/alexandrecilia",
                            "https://github.com/alexandrecilia",
                        );
                        ui.add_space(8.0);
                        ui.label("Vibecoded with Antigravity.");
                        ui.add_space(12.0);
                        if ui.button(tr(lang, "Fermer", "Close")).clicked() {
                            self.state.show_about_modal = false;
                        }
                    });
                });
        }

        // ── Drag & drop natif egui ───────────────────────────────────────────
        let mut dropped_logos: Vec<String> = Vec::new();
        let mut dropped_batch: Vec<String> = Vec::new();
        let mut dropped_source_list: Vec<String> = Vec::new();
        ctx.input(|i| {
            let over_logo = drop_pos.map_or(false, |p| logo_zone_rect.contains(p));
            let over_batch = drop_pos.map_or(false, |p| batch_panel_rect.contains(p));
            for file in &i.raw.dropped_files {
                if let Some(path) = &file.path {
                    let ext = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("")
                        .to_lowercase();
                    let path_str = path.to_string_lossy().to_string();
                    let is_img = matches!(
                        ext.as_str(),
                        "png" | "jpg" | "jpeg" | "webp" | "heic" | "heif"
                    );
                    if !is_img {
                        continue;
                    }
                    if over_logo && ext == "png" {
                        // Déposé sur la zone logo : toujours ajouté comme logo, même en 1er fichier.
                        dropped_logos.push(path_str);
                    } else if over_batch {
                        dropped_batch.push(path_str);
                    } else {
                        // Image source (accepte aussi PNG). Si lot : 1re en principale, suivantes en batch.
                        dropped_source_list.push(path_str);
                    }
                }
            }
        });
        if !dropped_source_list.is_empty() {
            let mut iter = dropped_source_list.into_iter();
            if let Some(first) = iter.next() {
                self.state.set_active_image(
                    first,
                    ctx,
                    tr(
                        lang,
                        "Image chargée par glisser-déposer.",
                        "Image loaded via drag and drop.",
                    ),
                );
            }
            let rest: Vec<String> = iter.collect();
            if !rest.is_empty() {
                let count = rest.len();
                for path in rest {
                    self.state.batch_queue.push(BatchItem::new(path));
                }
                self.state.status_message = format!(
                    "{} ({} {})",
                    tr(
                        lang,
                        "Image principale chargée",
                        "Main image loaded",
                    ),
                    count,
                    tr(
                        lang,
                        "ajoutée(s) au batch",
                        "added to batch",
                    )
                );
            }
        }
        if !dropped_batch.is_empty() {
            let count = dropped_batch.len();
            for path in dropped_batch {
                self.state.batch_queue.push(BatchItem::new(path));
            }
            self.state.status_message = format!(
                "{} {}",
                count,
                tr(
                    lang,
                    "image(s) ajoutée(s) à la file batch.",
                    "image(s) added to batch queue.",
                )
            );
        }
        for logo_path in dropped_logos {
            let layer = Layer::new_logo(logo_path);
            self.state.selected_layer_id = Some(layer.id);
            self.state.project.layers.insert(0, layer);
            self.state.mark_dirty();
        }

        // ── Rendu débouncé en arrière-plan (150 ms après le dernier changement)
        let rendering = self.state.comp_rendering.load(Ordering::Relaxed);
        if self.state.comp_dirty
            && !rendering
            && self.state.project.active_image_path.is_some()
            && self.state.last_dirty_time.elapsed() >= Duration::from_millis(150)
        {
            self.state.comp_dirty = false;
            self.state.kick_render_async_with_px(ctx, 512);
        } else if self.state.comp_dirty
            || rendering
            || hovering_files
            || self.state.source_loading.load(Ordering::Relaxed)
            || self.state.batch_running
            || self.state.export_running.load(Ordering::Relaxed)
        {
            ctx.request_repaint_after(Duration::from_millis(30));
        }
    }
}

impl AcImageStudioApp {
    // ── Colonne gauche : Assets ───────────────────────────────────────────────
    fn draw_assets_panel(&mut self, ui: &mut egui::Ui, ctx: &Context) -> Rect {
        let lang = self.state.project.language;
        ui.heading("Assets");
        ui.separator();

        let mut logo_zone_rect = Rect::NOTHING;
        ui.group(|ui| {
            ui.label(tr(lang, "Logos PNG", "PNG Logos"));
            ui.separator();
            let logo_zone = ui.allocate_response(
                egui::vec2(ui.available_width(), 72.0),
                egui::Sense::click(),
            );
            logo_zone_rect = logo_zone.rect;
            let pointer_in_zone = ctx.input(|i| !i.raw.hovered_files.is_empty())
                && real_pointer_pos(ctx).map_or(false, |p| logo_zone_rect.contains(p));
            let active = logo_zone.hovered() || pointer_in_zone;
            let zone_color = if active {
                Color32::from_rgb(36, 62, 92)
            } else {
                Color32::from_rgb(28, 38, 52)
            };
            let zone_stroke = if active {
                Stroke::new(2.5_f32, Color32::from_rgb(100, 200, 255))
            } else {
                Stroke::new(2.0_f32, Color32::from_rgb(95, 150, 220))
            };
            ui.painter().rect_filled(logo_zone.rect, 8.0, zone_color);
            ui.painter()
                .rect_stroke(logo_zone.rect, 8.0, zone_stroke);
            ui.painter().text(
                logo_zone.rect.center(),
                egui::Align2::CENTER_CENTER,
                tr(
                    lang,
                    "📁  Glisser-déposer un logo PNG ici\nou cliquer pour sélectionner",
                    "📁  Drag and drop a PNG logo here\nor click to select",
                ),
                egui::FontId::proportional(13.5),
                Color32::from_rgb(220, 235, 255),
            );
            if logo_zone.clicked() {
                if let Some(path) = rfd_open_file(tr(lang, "Logos PNG", "PNG Logos"), &["png"]) {
                    let layer = Layer::new_logo(path);
                    self.state.selected_layer_id = Some(layer.id);
                    self.state.project.layers.insert(0, layer);
                    self.state.mark_dirty();
                }
            }
            ui.add_space(4.0);
            if ui.button(tr(lang, "+ Ajouter logo…", "+ Add logo…")).clicked() {
                if let Some(path) = rfd_open_file(tr(lang, "Logos PNG", "PNG Logos"), &["png"]) {
                    let layer = Layer::new_logo(path);
                    self.state.selected_layer_id = Some(layer.id);
                    self.state.project.layers.insert(0, layer);
                    self.state.mark_dirty();
                }
            }
        });

        ui.add_space(8.0);
        if ui.button(tr(lang, "T  Ajouter texte", "T  Add text")).clicked() {
            let layer = Layer::new_text(tr(lang, "Mon texte", "My text").to_string());
            self.state.selected_layer_id = Some(layer.id);
            self.state.project.layers.insert(0, layer);
            self.state.mark_dirty();
        }

        ui.add_space(12.0);
        ui.label(tr(
            lang,
            "Calques (haut = prioritaire) :",
            "Layers (top = highest priority):",
        ));
        ui.separator();

        // Précharge les textures GPU de tous les logos pour afficher leurs miniatures immédiatement.
        let all_logo_paths: Vec<String> = self
            .state
            .project
            .layers
            .iter()
            .filter_map(|l| match &l.kind {
                model::LayerKind::Logo { path } => Some(path.clone()),
                _ => None,
            })
            .collect();
        for path in &all_logo_paths {
            let _ = self.state.get_or_load_logo_texture(ctx, path);
        }

        let selected = self.state.selected_layer_id;
        let mut to_remove: Option<usize> = None;
        let mut dirty = false;

        for (i, layer) in self.state.project.layers.iter_mut().enumerate() {
            ui.horizontal(|ui| {
                if ui.checkbox(&mut layer.visible, "").changed() {
                    dirty = true;
                }
                // Miniature du logo ou badge texte
                let (thumb_rect, _) =
                    ui.allocate_exact_size(Vec2::splat(28.0), egui::Sense::hover());
                ui.painter()
                    .rect_filled(thumb_rect, 3.0, Color32::from_gray(32));
                ui.painter().rect_stroke(
                    thumb_rect,
                    3.0,
                    Stroke::new(1.0_f32, Color32::from_gray(65)),
                );
                match &layer.kind {
                    model::LayerKind::Logo { path } => {
                        if let Some(Some(tex)) = self.state.logo_textures.get(path) {
                            let tsize = tex.size_vec2();
                            let inner = thumb_rect.shrink(2.0);
                            let aspect = tsize.x / tsize.y.max(1.0);
                            let (dw, dh) = if aspect > 1.0 {
                                (inner.width(), inner.width() / aspect)
                            } else {
                                (inner.height() * aspect, inner.height())
                            };
                            let draw_rect =
                                Rect::from_center_size(inner.center(), Vec2::new(dw, dh));
                            ui.painter().image(
                                tex.id(),
                                draw_rect,
                                Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                                Color32::WHITE,
                            );
                        }
                    }
                    model::LayerKind::Text { .. } => {
                        ui.painter().text(
                            thumb_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "T",
                            egui::FontId::proportional(14.0),
                            Color32::LIGHT_GRAY,
                        );
                    }
                }
                if ui
                    .selectable_label(selected == Some(layer.id), &layer.label)
                    .clicked()
                {
                    self.state.selected_layer_id = Some(layer.id);
                }
                if ui.small_button("🗑").clicked() {
                    to_remove = Some(i);
                }
            });

            if selected == Some(layer.id) {
                ui.indent(("layer_props", layer.id), |ui| {
                    ui.horizontal(|ui| {
                        ui.label(tr(lang, "Opacité", "Opacity"));
                        if ui
                            .add(egui::Slider::new(&mut layer.opacity, 0.0..=1.0).step_by(0.05))
                            .changed()
                        {
                            dirty = true;
                        }
                    });
                    if let model::LayerKind::Text {
                        content,
                        font_size_ratio,
                        color,
                    } = &mut layer.kind
                    {
                        ui.horizontal(|ui| {
                            ui.label(tr(lang, "Texte :", "Text:"));
                            if ui.text_edit_singleline(content).changed() {
                                layer.label = if content.is_empty() {
                                    tr(lang, "Texte", "Text").to_string()
                                } else {
                                    content.clone()
                                };
                                dirty = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(tr(lang, "Taille :", "Size:"));
                            if ui
                                .add(egui::Slider::new(font_size_ratio, 0.02..=0.3).step_by(0.01))
                                .changed()
                            {
                                dirty = true;
                            }
                        });
                        ui.horizontal(|ui| {
                            ui.label(tr(lang, "Couleur :", "Color:"));
                            let mut c32 = Color32::from_rgba_unmultiplied(
                                color[0], color[1], color[2], color[3],
                            );
                            if ui.color_edit_button_srgba(&mut c32).changed() {
                                color[0] = c32.r();
                                color[1] = c32.g();
                                color[2] = c32.b();
                                color[3] = c32.a();
                                dirty = true;
                            }
                        });
                    }
                });
            }
        }

        if let Some(idx) = to_remove {
            let removed = self.state.project.layers.remove(idx);
            if self.state.selected_layer_id == Some(removed.id) {
                self.state.selected_layer_id = None;
            }
            dirty = true;
        }
        if dirty {
            self.state.mark_dirty();
        }
        logo_zone_rect
    }

    // ── Colonne centrale : canvas interactif 60 FPS ───────────────────────────
    fn draw_comp_panel(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        ui.heading("Composition");
        ui.separator();

        if self.state.project.active_image_path.is_none() {
            let lang = self.state.project.language;
            let avail = ui.available_size();
            let zone_side = avail.x.min(avail.y - 40.0).max(120.0);
            let zone_size = egui::vec2(zone_side, zone_side);
            let (zone_rect, zone_resp) = ui.allocate_exact_size(zone_size, egui::Sense::click());
            let pointer_in_zone = ctx.input(|i| !i.raw.hovered_files.is_empty())
                && real_pointer_pos(ctx).map_or(false, |p| zone_rect.contains(p));
            let active = zone_resp.hovered() || pointer_in_zone;
            let bg = if active {
                Color32::from_rgb(36, 62, 92)
            } else {
                Color32::from_rgb(28, 38, 52)
            };
            let stroke = if active {
                Stroke::new(3.0_f32, Color32::from_rgb(100, 200, 255))
            } else {
                Stroke::new(2.5_f32, Color32::from_rgb(95, 150, 220))
            };
            ui.painter().rect_filled(zone_rect, 10.0, bg);
            ui.painter().rect_stroke(zone_rect, 10.0, stroke);
            ui.painter().text(
                zone_rect.center() - Vec2::new(0.0, 24.0),
                egui::Align2::CENTER_CENTER,
                "🖼",
                egui::FontId::proportional(42.0),
                Color32::from_rgb(175, 210, 255),
            );
            ui.painter().text(
                zone_rect.center() + Vec2::new(0.0, 22.0),
                egui::Align2::CENTER_CENTER,
                tr(
                    lang,
                    "Glisser-déposer une image source ici\nou cliquer pour ouvrir\n(JPEG · PNG · WebP · HEIC)",
                    "Drag and drop a source image here\nor click to open\n(JPEG · PNG · WebP · HEIC)",
                ),
                egui::FontId::proportional(14.5),
                Color32::from_rgb(220, 235, 255),
            );
            if zone_resp.clicked() {
                if let Some(path) = rfd_open_file(
                    "Images",
                    &["png", "jpg", "jpeg", "webp", "heic", "heif"],
                ) {
                    self.state
                        .set_active_image(path, ctx, tr(lang, "Image chargée.", "Image loaded."));
                }
            }
            return;
        }

        // Secours synchrone si l'image source n'est pas encore chargée et qu'aucun thread n'y travaille
        if self.state.source_texture.is_none() && !self.state.source_loading.load(Ordering::Relaxed)
        {
            if let Some(path) = self.state.project.active_image_path.clone() {
                if let Ok(mut cache) = self.state.render_cache.lock() {
                    if let Some((sw, sh, base)) = cache.get_preview_base(&path, 1280) {
                        let (w, h) = base.dimensions();
                        let pixels: Vec<Color32> = base
                            .pixels()
                            .map(|p| Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
                            .collect();
                        let color_img = ColorImage {
                            size: [w as usize, h as usize],
                            pixels,
                        };
                        self.state.source_texture_size = Some([w as usize, h as usize]);
                        self.state.source_texture =
                            Some(ctx.load_texture("source_base", color_img, TextureOptions::LINEAR));
                        self.state.source_image_dimensions = Some((sw, sh));
                        renderer::normalize_crop_for_ratio(&mut self.state.project.crop, sw, sh);
                    }
                }
            }
        }

        let avail = ui.available_size();
        let canvas_w = avail.x.max(100.0);
        let canvas_h = (avail.y - 110.0).max(100.0);
        let canvas_size = Vec2::new(canvas_w, canvas_h);

        let (canvas_rect, canvas_resp) =
            ui.allocate_exact_size(canvas_size, egui::Sense::click_and_drag());
        let painter = ui.painter_at(canvas_rect);

        // Fond neutre
        painter.rect_filled(canvas_rect, 0.0, Color32::from_gray(24));

        // 1) Image source entière (ratio conservé)
        let image_rect = if let Some(tex) = &self.state.source_texture {
            let tex_size = self.state.source_texture_size.unwrap_or([1, 1]);
            let mut image_w = canvas_rect.width();
            let mut image_h = canvas_rect.height();
            let aspect = tex_size[0] as f32 / tex_size[1].max(1) as f32;
            if aspect > image_w / image_h {
                image_h = image_w / aspect;
            } else {
                image_w = image_h * aspect;
            }
            let image_min = Pos2::new(
                canvas_rect.min.x + (canvas_rect.width() - image_w) / 2.0,
                canvas_rect.min.y + (canvas_rect.height() - image_h) / 2.0,
            );
            let rect = Rect::from_min_size(image_min, Vec2::new(image_w, image_h));
            let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
            painter.image(tex.id(), rect, uv, Color32::WHITE);
            rect
        } else {
            painter.text(
                canvas_rect.center(),
                egui::Align2::CENTER_CENTER,
                "Chargement…",
                egui::FontId::proportional(14.0),
                Color32::GRAY,
            );
            canvas_rect
        };

        // ── Helpers géométriques ──────────────────────────────────────────────
        const HANDLE_R: f32 = 6.0;

        let layer_screen_rect = |layer: &Layer| -> Rect {
            Rect::from_min_size(
                Pos2::new(
                    image_rect.min.x + layer.x * image_rect.width(),
                    image_rect.min.y + layer.y * image_rect.height(),
                ),
                Vec2::new(
                    layer.width * image_rect.width(),
                    layer.height * image_rect.height(),
                ),
            )
        };

        let crop_screen_rect = if self.state.project.crop.enabled {
            if let Some((src_w, src_h)) = self.state.source_image_dimensions {
                let (crop_x, crop_y, crop_w, crop_h) =
                    renderer::crop_rect(src_w, src_h, &self.state.project.crop);
                let norm_x = crop_x as f32 / src_w as f32;
                let norm_y = crop_y as f32 / src_h as f32;
                let norm_w = crop_w as f32 / src_w as f32;
                let norm_h = crop_h as f32 / src_h as f32;
                Some(Rect::from_min_size(
                    Pos2::new(
                        image_rect.min.x + norm_x * image_rect.width(),
                        image_rect.min.y + norm_y * image_rect.height(),
                    ),
                    Vec2::new(norm_w * image_rect.width(), norm_h * image_rect.height()),
                ))
            } else {
                None
            }
        } else {
            None
        };

        let corner_centers = |r: Rect| -> [(Pos2, DragHandle); 4] {
            [
                (r.left_top(), DragHandle::TopLeft),
                (r.right_top(), DragHandle::TopRight),
                (r.left_bottom(), DragHandle::BottomLeft),
                (r.right_bottom(), DragHandle::BottomRight),
            ]
        };

        // ── Interaction souris ────────────────────────────────────────────────
        let pointer_pos = canvas_resp.interact_pointer_pos();
        let is_dragging = canvas_resp.dragged();
        let drag_delta = canvas_resp.drag_delta();
        let just_pressed = canvas_resp.clicked() || canvas_resp.drag_started();
        let released = canvas_resp.drag_released();

        // Démarrage d'un drag : les calques plus haut dans la liste (indice 0) sont prioritaires (§5)
        if just_pressed && self.state.drag.is_none() && self.state.crop_drag.is_none() {
            if let Some(mp) = pointer_pos {
                let mut hit: Option<(Uuid, DragHandle)> = None;
                for layer in &self.state.project.layers {
                    if !layer.visible {
                        continue;
                    }
                    let lr = layer_screen_rect(layer);
                    let mut found_corner = false;
                    for (cp, dh) in corner_centers(lr) {
                        if mp.distance(cp) <= HANDLE_R + 4.0 {
                            hit = Some((layer.id, dh));
                            found_corner = true;
                            break;
                        }
                    }
                    if found_corner {
                        break;
                    }
                    if lr.contains(mp) {
                        hit = Some((layer.id, DragHandle::Body));
                        break;
                    }
                }

                if let Some((id, handle)) = hit {
                    self.state.selected_layer_id = Some(id);
                    self.state.drag = Some(DragState { layer_id: id, handle });
                } else if let Some(crop_rect) = crop_screen_rect {
                    let mut handle: Option<DragHandle> = None;
                    for (cp, h) in corner_centers(crop_rect) {
                        if mp.distance(cp) <= HANDLE_R + 5.0 {
                            handle = Some(h);
                            break;
                        }
                    }
                    if handle.is_some() || crop_rect.contains(mp) {
                        self.state.crop_drag = Some(CropDragState {
                            start_cursor: mp,
                            start_x: self.state.project.crop.x,
                            start_y: self.state.project.crop.y,
                            start_w: self.state.project.crop.width,
                            start_h: self.state.project.crop.height,
                            handle,
                        });
                    } else if canvas_resp.clicked() {
                        self.state.selected_layer_id = None;
                    }
                } else if canvas_resp.clicked() {
                    self.state.selected_layer_id = None;
                }
            }
        }

        // Mise à jour pendant le drag (temps réel 60 FPS)
        if is_dragging {
            if let Some(ref crop_drag) = self.state.crop_drag {
                if let Some(mp) = pointer_pos {
                    if let Some((src_w, src_h)) = self.state.source_image_dimensions {
                        let dx = (mp.x - crop_drag.start_cursor.x) / image_rect.width().max(1.0);
                        let dy = (mp.y - crop_drag.start_cursor.y) / image_rect.height().max(1.0);

                        match crop_drag.handle {
                            Some(handle) => {
                                const MIN_SIZE: f32 = 0.05;
                                let mut new_x = crop_drag.start_x;
                                let mut new_y = crop_drag.start_y;
                                let mut new_w = crop_drag.start_w;
                                let mut new_h = crop_drag.start_h;

                                match handle {
                                    DragHandle::TopLeft => {
                                        new_x = (crop_drag.start_x + dx)
                                            .clamp(0.0, crop_drag.start_x + crop_drag.start_w - MIN_SIZE);
                                        new_y = (crop_drag.start_y + dy)
                                            .clamp(0.0, crop_drag.start_y + crop_drag.start_h - MIN_SIZE);
                                        new_w = crop_drag.start_w - (new_x - crop_drag.start_x);
                                        new_h = crop_drag.start_h - (new_y - crop_drag.start_y);
                                    }
                                    DragHandle::TopRight => {
                                        new_y = (crop_drag.start_y + dy)
                                            .clamp(0.0, crop_drag.start_y + crop_drag.start_h - MIN_SIZE);
                                        new_w = (crop_drag.start_w + dx)
                                            .clamp(MIN_SIZE, 1.0 - crop_drag.start_x);
                                        new_h = crop_drag.start_h - (new_y - crop_drag.start_y);
                                    }
                                    DragHandle::BottomLeft => {
                                        new_x = (crop_drag.start_x + dx)
                                            .clamp(0.0, crop_drag.start_x + crop_drag.start_w - MIN_SIZE);
                                        new_w = crop_drag.start_w - (new_x - crop_drag.start_x);
                                        new_h = (crop_drag.start_h + dy)
                                            .clamp(MIN_SIZE, 1.0 - crop_drag.start_y);
                                    }
                                    DragHandle::BottomRight => {
                                        new_w = (crop_drag.start_w + dx)
                                            .clamp(MIN_SIZE, 1.0 - crop_drag.start_x);
                                        new_h = (crop_drag.start_h + dy)
                                            .clamp(MIN_SIZE, 1.0 - crop_drag.start_y);
                                    }
                                    DragHandle::Body => {}
                                }

                                // Conservation exacte du ratio prédéfini en pixels réels (§7)
                                if let Some(aspect) = self.state.project.crop.ratio.aspect() {
                                    let sw = src_w as f32;
                                    let sh = src_h as f32;
                                    let mut w_px = (new_w * sw).max(16.0);
                                    let mut h_px = w_px / aspect;

                                    let max_w_px = match handle {
                                        DragHandle::TopLeft | DragHandle::BottomLeft => {
                                            (crop_drag.start_x + crop_drag.start_w) * sw
                                        }
                                        _ => (1.0 - crop_drag.start_x) * sw,
                                    };
                                    let max_h_px = match handle {
                                        DragHandle::TopLeft | DragHandle::TopRight => {
                                            (crop_drag.start_y + crop_drag.start_h) * sh
                                        }
                                        _ => (1.0 - crop_drag.start_y) * sh,
                                    };

                                    if w_px > max_w_px {
                                        w_px = max_w_px;
                                        h_px = w_px / aspect;
                                    }
                                    if h_px > max_h_px {
                                        h_px = max_h_px;
                                        w_px = h_px * aspect;
                                    }

                                    new_w = (w_px / sw).clamp(MIN_SIZE, 1.0);
                                    new_h = (h_px / sh).clamp(MIN_SIZE, 1.0);

                                    if matches!(handle, DragHandle::TopLeft | DragHandle::BottomLeft) {
                                        new_x = (crop_drag.start_x + crop_drag.start_w - new_w)
                                            .clamp(0.0, 1.0 - new_w);
                                    }
                                    if matches!(handle, DragHandle::TopLeft | DragHandle::TopRight) {
                                        new_y = (crop_drag.start_y + crop_drag.start_h - new_h)
                                            .clamp(0.0, 1.0 - new_h);
                                    }
                                }

                                self.state.project.crop.x = new_x.clamp(0.0, 1.0 - new_w);
                                self.state.project.crop.y = new_y.clamp(0.0, 1.0 - new_h);
                                self.state.project.crop.width = new_w;
                                self.state.project.crop.height = new_h;
                                self.state.mark_dirty();
                            }
                            None => {
                                let (_cx, _cy, cw_px, ch_px) =
                                    renderer::crop_rect(src_w, src_h, &self.state.project.crop);
                                let norm_w = cw_px as f32 / src_w as f32;
                                let norm_h = ch_px as f32 / src_h as f32;
                                self.state.project.crop.x =
                                    (crop_drag.start_x + dx).clamp(0.0, (1.0 - norm_w).max(0.0));
                                self.state.project.crop.y =
                                    (crop_drag.start_y + dy).clamp(0.0, (1.0 - norm_h).max(0.0));
                                self.state.mark_dirty();
                            }
                        }
                    }
                }
            } else if let Some(ref ds) = self.state.drag {
                let dx = drag_delta.x / image_rect.width().max(1.0);
                let dy = drag_delta.y / image_rect.height().max(1.0);
                let id = ds.layer_id;
                let handle = ds.handle;
                let img_w = image_rect.width().max(1.0);
                let img_h = image_rect.height().max(1.0);
                let logo_aspect = self
                    .state
                    .project
                    .layers
                    .iter()
                    .find(|l| l.id == id)
                    .and_then(|l| match &l.kind {
                        model::LayerKind::Logo { path } => self
                            .state
                            .logo_textures
                            .get(path)
                            .and_then(|o| o.as_ref())
                            .map(|t| {
                                let s = t.size_vec2();
                                s.x / s.y.max(1.0)
                            }),
                        _ => None,
                    });

                if let Some(layer) = self.state.project.layers.iter_mut().find(|l| l.id == id) {
                    const MIN_SIZE: f32 = 0.02;
                    match handle {
                        DragHandle::Body => {
                            layer.x = (layer.x + dx).clamp(0.0, (1.0 - layer.width).max(0.0));
                            layer.y = (layer.y + dy).clamp(0.0, (1.0 - layer.height).max(0.0));
                        }
                        _ => {
                            if let Some(aspect) = logo_aspect {
                                // Redimensionnement verrouillé sur le ratio réel du logo
                                let old_x = layer.x;
                                let old_y = layer.y;
                                let old_w = layer.width;
                                let old_h = layer.height;
                                let (anchor_x, anchor_y, max_w_px, max_h_px) = match handle {
                                    DragHandle::BottomRight => (
                                        old_x,
                                        old_y,
                                        (1.0 - old_x) * img_w,
                                        (1.0 - old_y) * img_h,
                                    ),
                                    DragHandle::BottomLeft => (
                                        old_x + old_w,
                                        old_y,
                                        (old_x + old_w) * img_w,
                                        (1.0 - old_y) * img_h,
                                    ),
                                    DragHandle::TopRight => (
                                        old_x,
                                        old_y + old_h,
                                        (1.0 - old_x) * img_w,
                                        (old_y + old_h) * img_h,
                                    ),
                                    DragHandle::TopLeft => (
                                        old_x + old_w,
                                        old_y + old_h,
                                        (old_x + old_w) * img_w,
                                        (old_y + old_h) * img_h,
                                    ),
                                    DragHandle::Body => unreachable!(),
                                };

                                let dw_px = match handle {
                                    DragHandle::BottomRight | DragHandle::TopRight => drag_delta.x,
                                    DragHandle::BottomLeft | DragHandle::TopLeft => -drag_delta.x,
                                    DragHandle::Body => 0.0,
                                };
                                let dh_px = match handle {
                                    DragHandle::BottomRight | DragHandle::BottomLeft => drag_delta.y,
                                    DragHandle::TopRight | DragHandle::TopLeft => -drag_delta.y,
                                    DragHandle::Body => 0.0,
                                };

                                let cur_w_px = old_w * img_w;
                                let cur_h_px = old_h * img_h;
                                let mut new_w_px = if dw_px.abs() >= dh_px.abs() * aspect {
                                    cur_w_px + dw_px
                                } else {
                                    (cur_h_px + dh_px) * aspect
                                };

                                let min_w_px = (MIN_SIZE * img_w).max(MIN_SIZE * img_h * aspect);
                                let limit_w_px = max_w_px.min(max_h_px * aspect).max(1.0);
                                new_w_px = new_w_px.clamp(min_w_px.min(limit_w_px), limit_w_px);
                                let new_h_px = (new_w_px / aspect).max(1.0);

                                let new_w = (new_w_px / img_w).clamp(MIN_SIZE.min(1.0), 1.0);
                                let new_h = (new_h_px / img_h).clamp(MIN_SIZE.min(1.0), 1.0);

                                layer.width = new_w;
                                layer.height = new_h;
                                layer.x = match handle {
                                    DragHandle::BottomRight | DragHandle::TopRight => anchor_x,
                                    DragHandle::BottomLeft | DragHandle::TopLeft => {
                                        (anchor_x - new_w).max(0.0)
                                    }
                                    DragHandle::Body => layer.x,
                                };
                                layer.y = match handle {
                                    DragHandle::BottomRight | DragHandle::BottomLeft => anchor_y,
                                    DragHandle::TopRight | DragHandle::TopLeft => {
                                        (anchor_y - new_h).max(0.0)
                                    }
                                    DragHandle::Body => layer.y,
                                };
                            } else {
                                match handle {
                                    DragHandle::BottomRight => {
                                        layer.width =
                                            (layer.width + dx).clamp(MIN_SIZE, 1.0 - layer.x);
                                        layer.height =
                                            (layer.height + dy).clamp(MIN_SIZE, 1.0 - layer.y);
                                    }
                                    DragHandle::BottomLeft => {
                                        let new_w = (layer.width - dx)
                                            .clamp(MIN_SIZE, layer.x + layer.width);
                                        layer.x = layer.x + layer.width - new_w;
                                        layer.width = new_w;
                                        layer.height =
                                            (layer.height + dy).clamp(MIN_SIZE, 1.0 - layer.y);
                                    }
                                    DragHandle::TopRight => {
                                        layer.width =
                                            (layer.width + dx).clamp(MIN_SIZE, 1.0 - layer.x);
                                        let new_h = (layer.height - dy)
                                            .clamp(MIN_SIZE, layer.y + layer.height);
                                        layer.y = layer.y + layer.height - new_h;
                                        layer.height = new_h;
                                    }
                                    DragHandle::TopLeft => {
                                        let new_w = (layer.width - dx)
                                            .clamp(MIN_SIZE, layer.x + layer.width);
                                        layer.x = layer.x + layer.width - new_w;
                                        layer.width = new_w;
                                        let new_h = (layer.height - dy)
                                            .clamp(MIN_SIZE, layer.y + layer.height);
                                        layer.y = layer.y + layer.height - new_h;
                                        layer.height = new_h;
                                    }
                                    DragHandle::Body => {}
                                }
                            }
                        }
                    }
                    self.state.mark_dirty();
                }
            }
        }

        if released {
            self.state.drag = None;
            self.state.crop_drag = None;
        }

        // 2) Contour de crop blanc (AU-DESSUS de l'image, SOUS les calques — §3 & §7)
        if let Some(cr) = crop_screen_rect {
            painter.rect_stroke(cr, 0.0, Stroke::new(2.0, Color32::WHITE));
            for (cp, _) in corner_centers(cr) {
                painter.circle_filled(cp, HANDLE_R, Color32::WHITE);
                painter.circle_stroke(cp, HANDLE_R, Stroke::new(1.0, Color32::BLACK));
            }
        }

        // 3) Calques rendus en temps réel via cache GPU (haut de la liste = prioritaire — §5)
        let logo_paths: Vec<String> = self
            .state
            .project
            .layers
            .iter()
            .filter_map(|l| match &l.kind {
                model::LayerKind::Logo { path } if l.visible => Some(path.clone()),
                _ => None,
            })
            .collect();
        for path in &logo_paths {
            let _ = self.state.get_or_load_logo_texture(ctx, path);
        }

        // Ajuste automatiquement le cadre de chaque logo à son ratio réel
        // pour éviter tout espace vide autour du logo.
        if let Some((src_w, src_h)) = self.state.source_image_dimensions {
            let sw = src_w as f32;
            let sh = src_h as f32;
            for layer in &mut self.state.project.layers {
                if let model::LayerKind::Logo { path } = &layer.kind {
                    if let Some(Some(tex)) = self.state.logo_textures.get(path) {
                        let tsize = tex.size_vec2();
                        let logo_aspect = tsize.x / tsize.y.max(1.0);
                        let box_w_px = (layer.width * sw).max(1.0);
                        let box_h_px = (layer.height * sh).max(1.0);
                        let box_aspect = box_w_px / box_h_px;
                        if (logo_aspect - box_aspect).abs() > 0.005 {
                            let (fit_w_px, fit_h_px) = if logo_aspect > box_aspect {
                                (box_w_px, box_w_px / logo_aspect)
                            } else {
                                (box_h_px * logo_aspect, box_h_px)
                            };
                            layer.width = (fit_w_px / sw).clamp(0.02, 1.0);
                            layer.height = (fit_h_px / sh).clamp(0.02, 1.0);
                            layer.x = layer.x.clamp(0.0, (1.0 - layer.width).max(0.0));
                            layer.y = layer.y.clamp(0.0, (1.0 - layer.height).max(0.0));
                        }
                    }
                }
            }
        }

        for layer in self.state.project.layers.iter().rev() {
            if !layer.visible {
                continue;
            }
            let lr = layer_screen_rect(layer);
            match &layer.kind {
                model::LayerKind::Logo { path } => {
                    if let Some(Some(tex)) = self.state.logo_textures.get(path) {
                        let tsize = tex.size_vec2();
                        let orig_aspect = tsize.x / tsize.y.max(1.0);
                        let target_aspect = lr.width() / lr.height().max(1.0);
                        let draw_size = if orig_aspect > target_aspect {
                            Vec2::new(lr.width(), lr.width() / orig_aspect)
                        } else {
                            Vec2::new(lr.height() * orig_aspect, lr.height())
                        };
                        let draw_rect = Rect::from_min_size(lr.min, draw_size);
                        let alpha = (layer.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
                        painter.image(
                            tex.id(),
                            draw_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::from_rgba_unmultiplied(255, 255, 255, alpha),
                        );
                    }
                }
                model::LayerKind::Text {
                    content,
                    font_size_ratio,
                    color,
                } => {
                    let px_size = (*font_size_ratio * image_rect.height()).max(8.0);
                    let a = (color[3] as f32 / 255.0 * layer.opacity.clamp(0.0, 1.0) * 255.0)
                        .round() as u8;
                    let text_col = Color32::from_rgba_unmultiplied(color[0], color[1], color[2], a);
                    painter.text(
                        lr.min,
                        egui::Align2::LEFT_TOP,
                        content,
                        egui::FontId::proportional(px_size),
                        text_col,
                    );
                }
            }

            // Boîte de sélection et poignées jaunes
            let is_sel = self.state.selected_layer_id == Some(layer.id);
            let border_col = if is_sel {
                Color32::from_rgb(255, 200, 0)
            } else {
                Color32::from_rgba_unmultiplied(220, 220, 220, 90)
            };
            painter.rect_stroke(
                lr,
                0.0,
                Stroke::new(if is_sel { 2.0 } else { 1.0 }, border_col),
            );
            if is_sel {
                for (cp, _) in corner_centers(lr) {
                    painter.circle_filled(cp, HANDLE_R, Color32::from_rgb(255, 200, 0));
                    painter.circle_stroke(cp, HANDLE_R, Stroke::new(1.5, Color32::BLACK));
                }
            }
        }

        // 4) Curseur adapté au déplacement / redimensionnement (§6)
        if let Some(ref ds) = self.state.drag {
            let cursor = match ds.handle {
                DragHandle::Body => egui::CursorIcon::Grabbing,
                DragHandle::TopLeft | DragHandle::BottomRight => egui::CursorIcon::ResizeNwSe,
                DragHandle::TopRight | DragHandle::BottomLeft => egui::CursorIcon::ResizeNeSw,
            };
            ctx.set_cursor_icon(cursor);
        } else if let Some(ref cd) = self.state.crop_drag {
            let cursor = match cd.handle {
                Some(DragHandle::TopLeft) | Some(DragHandle::BottomRight) => {
                    egui::CursorIcon::ResizeNwSe
                }
                Some(DragHandle::TopRight) | Some(DragHandle::BottomLeft) => {
                    egui::CursorIcon::ResizeNeSw
                }
                _ => egui::CursorIcon::Grabbing,
            };
            ctx.set_cursor_icon(cursor);
        } else if let Some(mp) = ctx.input(|i| i.pointer.hover_pos()) {
            if canvas_rect.contains(mp) {
                let mut set_cursor = false;
                for layer in &self.state.project.layers {
                    if !layer.visible {
                        continue;
                    }
                    let lr = layer_screen_rect(layer);
                    for (cp, dh) in corner_centers(lr) {
                        if mp.distance(cp) <= HANDLE_R + 3.0 {
                            let icon = match dh {
                                DragHandle::TopLeft | DragHandle::BottomRight => {
                                    egui::CursorIcon::ResizeNwSe
                                }
                                DragHandle::TopRight | DragHandle::BottomLeft => {
                                    egui::CursorIcon::ResizeNeSw
                                }
                                DragHandle::Body => egui::CursorIcon::Grab,
                            };
                            ctx.set_cursor_icon(icon);
                            set_cursor = true;
                            break;
                        }
                    }
                    if set_cursor {
                        break;
                    }
                    if lr.contains(mp) {
                        ctx.set_cursor_icon(egui::CursorIcon::Grab);
                        set_cursor = true;
                        break;
                    }
                }
                if !set_cursor {
                    if let Some(cr) = crop_screen_rect {
                        for (cp, dh) in corner_centers(cr) {
                            if mp.distance(cp) <= HANDLE_R + 4.0 {
                                let icon = match dh {
                                    DragHandle::TopLeft | DragHandle::BottomRight => {
                                        egui::CursorIcon::ResizeNwSe
                                    }
                                    DragHandle::TopRight | DragHandle::BottomLeft => {
                                        egui::CursorIcon::ResizeNeSw
                                    }
                                    DragHandle::Body => egui::CursorIcon::Grab,
                                };
                                ctx.set_cursor_icon(icon);
                                set_cursor = true;
                                break;
                            }
                        }
                        if !set_cursor && cr.contains(mp) {
                            ctx.set_cursor_icon(egui::CursorIcon::Grab);
                            set_cursor = true;
                        }
                    }
                }
                if !set_cursor {
                    ctx.set_cursor_icon(egui::CursorIcon::Default);
                }
            }
        }

        // ── Contrôles de crop ─────────────────────────────────────────────────
        let lang = self.state.project.language;
        ui.add_space(8.0);
        ui.label("Crop");
        let mut crop_changed = false;
        let mut ratio_changed = false;

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Activer :", "Enable:"));
            if ui
                .checkbox(&mut self.state.project.crop.enabled, "")
                .changed()
            {
                crop_changed = true;
            }
        });

        if self.state.project.crop.enabled {
            ui.horizontal(|ui| {
                ui.label(tr(lang, "Ratio :", "Ratio:"));
                egui::ComboBox::from_id_source("crop_ratio")
                    .selected_text(self.state.project.crop.ratio.label_for(lang))
                    .show_ui(ui, |ui| {
                        for ratio in [
                            CropRatio::Free,
                            CropRatio::Square,
                            CropRatio::Ratio16_9,
                            CropRatio::Ratio4_3,
                        ] {
                            if ui
                                .selectable_value(
                                    &mut self.state.project.crop.ratio,
                                    ratio,
                                    ratio.label_for(lang),
                                )
                                .changed()
                            {
                                ratio_changed = true;
                                crop_changed = true;
                            }
                        }
                    });
            });

            ui.horizontal(|ui| {
                ui.label("X :");
                if ui
                    .add(egui::Slider::new(&mut self.state.project.crop.x, 0.0..=1.0).step_by(0.01))
                    .changed()
                {
                    crop_changed = true;
                }
                ui.label("Y :");
                if ui
                    .add(egui::Slider::new(&mut self.state.project.crop.y, 0.0..=1.0).step_by(0.01))
                    .changed()
                {
                    crop_changed = true;
                }
            });
            ui.horizontal(|ui| {
                ui.label(tr(lang, "L :", "W:"));
                if ui
                    .add(
                        egui::Slider::new(&mut self.state.project.crop.width, 0.05..=1.0)
                            .step_by(0.01),
                    )
                    .changed()
                {
                    crop_changed = true;
                }
                ui.label(tr(lang, "H :", "H:"));
                if ui
                    .add(
                        egui::Slider::new(&mut self.state.project.crop.height, 0.05..=1.0)
                            .step_by(0.01),
                    )
                    .changed()
                {
                    crop_changed = true;
                }
            });
        }

        if ratio_changed || crop_changed {
            if let Some((sw, sh)) = self.state.source_image_dimensions {
                renderer::normalize_crop_for_ratio(&mut self.state.project.crop, sw, sh);
            }
            self.state.mark_dirty();
        }
    }

    // ── Colonne droite : Export ───────────────────────────────────────────────
    fn draw_export_panel(&mut self, ui: &mut egui::Ui, ctx: &Context) {
        let lang = self.state.project.language;
        ui.heading("Export");
        ui.separator();

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Format :", "Format:"));
            egui::ComboBox::from_id_source("export_format")
                .selected_text(self.state.project.export.format.label())
                .show_ui(ui, |ui| {
                    ui.selectable_value(
                        &mut self.state.project.export.format,
                        ExportFormat::Jpeg,
                        "JPEG",
                    );
                    ui.selectable_value(
                        &mut self.state.project.export.format,
                        ExportFormat::Png,
                        "PNG",
                    );
                    ui.selectable_value(
                        &mut self.state.project.export.format,
                        ExportFormat::WebP,
                        "WebP",
                    );
                });
        });

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Qualité initiale :", "Initial quality:"));
            ui.add(egui::Slider::new(
                &mut self.state.project.export.initial_quality,
                10..=100,
            ));
        });

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Résolution max (px) :", "Max resolution (px):"));
            ui.add(
                egui::DragValue::new(&mut self.state.project.export.output_size_px)
                    .clamp_range(100..=4096),
            );
        });

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Poids max (ko) :", "Max size (KB):"));
            ui.add(
                egui::DragValue::new(&mut self.state.project.export.max_size_kb)
                    .clamp_range(0..=50000),
            );
            ui.label(tr(lang, "(0 = illimité)", "(0 = unlimited)"));
        });

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Suffixe :", "Suffix:"));
            ui.text_edit_singleline(&mut self.state.project.export.suffix);
        });

        ui.horizontal(|ui| {
            ui.label(tr(lang, "Dossier :", "Folder:"));
            ui.text_edit_singleline(&mut self.state.project.export.output_dir);
            if ui.button("…").clicked() {
                if let Some(dir) = rfd_open_dir() {
                    self.state.project.export.output_dir = dir;
                }
            }
        });

        ui.add_space(16.0);
        ui.separator();

        if ui
            .add_sized(
                [ui.available_width(), 36.0],
                egui::Button::new(tr(lang, "🔍  Prévisualiser", "🔍  Preview")),
            )
            .clicked()
        {
            self.state.generate_preview(ctx);
        }
        ui.add_space(8.0);
        let export_busy = self.state.export_running.load(Ordering::Relaxed);
        if ui
            .add_enabled(
                !export_busy,
                egui::Button::new(tr(lang, "💾  Exporter seule", "💾  Export single"))
                    .min_size(Vec2::new(ui.available_width(), 36.0)),
            )
            .clicked()
        {
            self.state.export_single_async(ctx);
        }
    }

    // ── Batch parallèle asynchrone (§11) ─────────────────────────────────────
    fn run_batch_async(&mut self, ctx: &Context) {
        use rayon::prelude::*;

        let lang = self.state.project.language;
        let jobs: Vec<(usize, String)> = self
            .state
            .batch_queue
            .iter()
            .enumerate()
            .filter(|(_, item)| item.status == BatchStatus::Pending)
            .map(|(i, item)| (i, item.source_path.clone()))
            .collect();

        if jobs.is_empty() {
            return;
        }

        let (tx, rx) = mpsc::channel();
        self.state.batch_rx = Some(rx);
        self.state.batch_running = true;
        self.state.status_message = format!(
            "{} ({} {})…",
            tr(lang, "Batch en cours", "Batch running"),
            jobs.len(),
            tr(lang, "image(s)", "image(s)")
        );

        let settings = self.state.project.export.clone();
        let layers = self.state.project.layers.clone();
        let crop = self.state.project.crop.clone();
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            jobs.into_par_iter().for_each(|(index, source_path)| {
                let _ = tx.send(BatchMsg::Started(index));
                ctx_clone.request_repaint();

                let proj = Project {
                    version: 1,
                    active_image_path: Some(source_path),
                    crop: crop.clone(),
                    layers: layers.clone(),
                    export: settings.clone(),
                    language: lang,
                };
                match export::export_single(&proj) {
                    Ok(r) => {
                        let _ = tx.send(BatchMsg::Done {
                            index,
                            size_bytes: r.final_size_bytes,
                        });
                    }
                    Err(e) => {
                        let _ = tx.send(BatchMsg::Error { index, message: e });
                    }
                }
                ctx_clone.request_repaint();
            });
            let _ = tx.send(BatchMsg::Finished);
            ctx_clone.request_repaint();
        });
    }
}

// ── Fonts ─────────────────────────────────────────────────────────────────────

fn setup_noto_sans_font(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "NotoSans".to_owned(),
        FontData::from_static(NOTO_SANS_BYTES),
    );
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "NotoSans".to_owned());
    ctx.set_fonts(fonts);
}

// ── File helpers ──────────────────────────────────────────────────────────────

fn rfd_open_file(filter_name: &str, filters: &[&str]) -> Option<String> {
    rfd::FileDialog::new()
        .add_filter(filter_name, filters)
        .pick_file()
        .map(|p| p.to_string_lossy().to_string())
}

fn rfd_open_files(filter_name: &str, filters: &[&str]) -> Vec<String> {
    rfd::FileDialog::new()
        .add_filter(filter_name, filters)
        .pick_files()
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect()
}

fn rfd_open_dir() -> Option<String> {
    rfd::FileDialog::new()
        .pick_folder()
        .map(|p| p.to_string_lossy().to_string())
}

fn rfd_save_file(ext: &str, lang: Language) -> Option<String> {
    rfd::FileDialog::new()
        .add_filter(
            tr(lang, "Projet ACimage_publisher", "ACimage_publisher Project"),
            &[ext],
        )
        .set_file_name(&format!("{}.{}", tr(lang, "projet", "project"), ext))
        .save_file()
        .map(|p| {
            let p = p.to_string_lossy().to_string();
            if p.ends_with(&format!(".{}", ext)) {
                p
            } else {
                format!("{}.{}", p, ext)
            }
        })
}

// ── Icône d'application (générée en RGBA 128×128 anti-aliasée) ────────────────

fn build_app_icon() -> egui::IconData {
    const S: usize = 128;
    let mut rgba = vec![0u8; S * S * 4];

    let blend = |dst: &mut [u8], r: f32, g: f32, b: f32, a: f32| {
        let a = a.clamp(0.0, 1.0);
        if a <= 0.0 {
            return;
        }
        let da = dst[3] as f32 / 255.0;
        let out_a = a + da * (1.0 - a);
        if out_a <= 0.0001 {
            return;
        }
        let dr = dst[0] as f32 / 255.0;
        let dg = dst[1] as f32 / 255.0;
        let db = dst[2] as f32 / 255.0;
        dst[0] = (((r * a + dr * da * (1.0 - a)) / out_a) * 255.0).round() as u8;
        dst[1] = (((g * a + dg * da * (1.0 - a)) / out_a) * 255.0).round() as u8;
        dst[2] = (((b * a + db * da * (1.0 - a)) / out_a) * 255.0).round() as u8;
        dst[3] = (out_a * 255.0).round() as u8;
    };

    let sd_round_rect = |px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, rad: f32| -> f32 {
        let dx = (px - cx).abs() - hw + rad;
        let dy = (py - cy).abs() - hh + rad;
        let outside = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
        let inside = dx.max(dy).min(0.0);
        outside + inside - rad
    };

    for y in 0..S {
        for x in 0..S {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let idx = (y * S + x) * 4;
            let pix = &mut rgba[idx..idx + 4];

            // Fond squircle bleu nuit dégradé
            let bg_d = sd_round_rect(px, py, 64.0, 64.0, 58.0, 58.0, 26.0);
            let bg_a = (0.5 - bg_d).clamp(0.0, 1.0);
            let t = py / S as f32;
            blend(pix, 0.08 + 0.06 * t, 0.14 + 0.09 * t, 0.25 + 0.12 * t, bg_a);

            // Carte arrière (calque cyan)
            let back_d = sd_round_rect(px, py, 72.0, 54.0, 32.0, 28.0, 7.0);
            blend(pix, 0.18, 0.62, 0.85, (0.5 - back_d).clamp(0.0, 1.0) * 0.85);

            // Carte avant (photo principale)
            let card_d = sd_round_rect(px, py, 56.0, 70.0, 36.0, 31.0, 8.0);
            let card_a = (0.5 - card_d).clamp(0.0, 1.0);
            if card_a > 0.0 {
                let ct = ((py - 39.0) / 62.0).clamp(0.0, 1.0);
                // Ciel dégradé bleu-sarcelle
                blend(pix, 0.20 + 0.14 * ct, 0.45 + 0.30 * ct, 0.78 + 0.12 * ct, card_a);

                // Intérieur montagnes blanches géométriques
                let inner_d = sd_round_rect(px, py, 56.0, 70.0, 33.0, 28.0, 6.0);
                let inner_a = (0.5 - inner_d).clamp(0.0, 1.0);
                if inner_a > 0.0 {
                    // Soleil
                    let sun_d = ((px - 73.0).powi(2) + (py - 56.0).powi(2)).sqrt() - 7.5;
                    blend(pix, 1.0, 0.86, 0.32, (0.5 - sun_d).clamp(0.0, 1.0) * inner_a);

                    // Montagne principale
                    let m1_h = 92.0 - (px - 44.0).abs() * 0.95;
                    let m1_a = ((py - m1_h).min(100.0 - py)).clamp(0.0, 1.0) * inner_a;
                    if py > m1_h - 1.0 && px >= 18.0 && px <= 76.0 {
                        blend(pix, 0.95, 0.98, 1.0, m1_a * 0.96);
                    }

                    // Seconde colline
                    let m2_h = 95.0 - (px - 69.0).abs() * 0.82;
                    let m2_a = ((py - m2_h).min(100.0 - py)).clamp(0.0, 1.0) * inner_a;
                    if py > m2_h - 1.0 && px >= 42.0 && px <= 92.0 {
                        blend(pix, 0.76, 0.90, 0.99, m2_a * 0.92);
                    }
                }
            }

            // Bordure blanche fine de la carte avant
            let border_d = card_d.abs() - 1.6;
            blend(pix, 1.0, 1.0, 1.0, (0.5 - border_d).clamp(0.0, 1.0) * 0.95);

            // Badge doré (watermark / crop accent) en haut à droite
            let badge_d = sd_round_rect(px, py, 92.0, 36.0, 13.0, 13.0, 6.0);
            blend(pix, 1.0, 0.78, 0.14, (0.5 - badge_d).clamp(0.0, 1.0));
            // Petit repère de crop blanc à l'intérieur du badge
            let crop_d = sd_round_rect(px, py, 92.0, 36.0, 6.5, 6.5, 1.5).abs() - 1.3;
            blend(pix, 0.12, 0.18, 0.28, (0.5 - crop_d).clamp(0.0, 1.0));
        }
    }

    egui::IconData {
        rgba,
        width: S as u32,
        height: S as u32,
    }
}

// ── main ──────────────────────────────────────────────────────────────────────

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ACimage_publisher")
            .with_inner_size([1400.0, 900.0])
            .with_min_inner_size([900.0, 600.0])
            .with_drag_and_drop(true)
            .with_icon(build_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "ACimage_publisher",
        options,
        Box::new(|cc| {
            setup_noto_sans_font(&cc.egui_ctx);
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Box::new(AcImageStudioApp::default())
        }),
    )
}
