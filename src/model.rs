use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Langue de l'interface utilisateur.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Language {
    Fr,
    En,
}

impl Default for Language {
    fn default() -> Self {
        Language::Fr
    }
}

impl Language {
    pub fn label(&self) -> &'static str {
        match self {
            Language::Fr => "Français",
            Language::En => "English",
        }
    }
}

/// Ratios de crop supportés.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum CropRatio {
    Square,  // 1:1
    Ratio16_9,  // 16:9
    Ratio4_3,   // 4:3
    Free,    // Libre (w/h défini par l'utilisateur)
}

impl CropRatio {
    pub fn label(&self) -> &'static str {
        match self {
            CropRatio::Square => "Carré (1:1)",
            CropRatio::Ratio16_9 => "16:9",
            CropRatio::Ratio4_3 => "4:3",
            CropRatio::Free => "Libre",
        }
    }

    pub fn label_for(&self, lang: Language) -> &'static str {
        match (self, lang) {
            (CropRatio::Square, Language::Fr) => "Carré (1:1)",
            (CropRatio::Square, Language::En) => "Square (1:1)",
            (CropRatio::Ratio16_9, _) => "16:9",
            (CropRatio::Ratio4_3, _) => "4:3",
            (CropRatio::Free, Language::Fr) => "Libre",
            (CropRatio::Free, Language::En) => "Free",
        }
    }

    pub fn aspect(&self) -> Option<f32> {
        match self {
            CropRatio::Square => Some(1.0),
            CropRatio::Ratio16_9 => Some(16.0 / 9.0),
            CropRatio::Ratio4_3 => Some(4.0 / 3.0),
            CropRatio::Free => None,
        }
    }
}

/// Paramètres du crop carré appliqué à l'image source.
/// `enabled` = true pour activer le crop, false = exporter l'image complète.
/// `x`, `y` sont les coordonnées du coin supérieur gauche du crop (0.0–1.0) dans l'image source.
/// `ratio` définit le type de crop (carré, 16:9, 4:3, libre).
/// Pour le ratio libre, `width` et `height` en ratios (0.0–1.0) définissent la zone.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CropSettings {
    pub enabled: bool,
    pub ratio: CropRatio,
    /// Ratio horizontal du coin supérieur gauche (0.0–1.0)
    pub x: f32,
    /// Ratio vertical du coin supérieur gauche (0.0–1.0)
    pub y: f32,
    /// Pour ratio libre : largeur en ratio (0.0–1.0)
    pub width: f32,
    /// Pour ratio libre : hauteur en ratio (0.0–1.0)
    pub height: f32,
}

impl Default for CropSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            ratio: CropRatio::Square,
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
        }
    }
}

/// Variante d'un calque : logo PNG ou texte.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum LayerKind {
    /// Logo : chemin vers le PNG source.
    Logo { path: String },
    /// Texte : contenu et taille relative.
    Text {
        content: String,
        /// Taille de la police en ratio de la hauteur de la zone de crop (0.0–1.0)
        font_size_ratio: f32,
        color: [u8; 4],
    },
}

/// Calque de composition.
/// Toutes les coordonnées sont en ratios normalisés (0.0–1.0)
/// relatifs à la zone de crop carré final.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layer {
    pub id: Uuid,
    pub kind: LayerKind,
    /// Position X du coin supérieur gauche (0.0–1.0)
    pub x: f32,
    /// Position Y du coin supérieur gauche (0.0–1.0)
    pub y: f32,
    /// Largeur en ratio (0.0–1.0)
    pub width: f32,
    /// Hauteur en ratio (0.0–1.0)
    pub height: f32,
    /// Opacité globale (0.0–1.0)
    pub opacity: f32,
    pub visible: bool,
    pub label: String,
}

impl Layer {
    pub fn new_logo(path: String) -> Self {
        let name = std::path::Path::new(&path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Logo")
            .to_string();
        Self {
            id: Uuid::new_v4(),
            kind: LayerKind::Logo { path },
            x: 0.1,
            y: 0.1,
            width: 0.3,
            height: 0.3,
            opacity: 1.0,
            visible: true,
            label: name,
        }
    }

    pub fn new_text(content: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            kind: LayerKind::Text {
                content: content.clone(),
                font_size_ratio: 0.08,
                color: [255, 255, 255, 255],
            },
            x: 0.1,
            y: 0.8,
            width: 0.8,
            height: 0.1,
            opacity: 1.0,
            visible: true,
            label: content,
        }
    }
}

/// Format d'export cible.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExportFormat {
    Jpeg,
    Png,
    WebP,
}

impl ExportFormat {
    pub fn extension(&self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "jpg",
            ExportFormat::Png => "png",
            ExportFormat::WebP => "webp",
        }
    }

    pub fn label(&self) -> &'static str {
        match self {
            ExportFormat::Jpeg => "JPEG",
            ExportFormat::Png => "PNG",
            ExportFormat::WebP => "WebP",
        }
    }
}

/// Paramètres d'export.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportSettings {
    pub format: ExportFormat,
    /// Suffixe ajouté au nom de fichier (ex: "_web")
    pub suffix: String,
    /// Dossier de destination
    pub output_dir: String,
    /// Poids maximum en kilo-octets (0 = pas de limite)
    pub max_size_kb: u32,
    /// Résolution de sortie en pixels (côté du carré)
    pub output_size_px: u32,
    /// Qualité initiale JPEG/WebP (1–100)
    pub initial_quality: u8,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            format: ExportFormat::Jpeg,
            suffix: "_web".to_string(),
            output_dir: String::new(),
            max_size_kb: 200,
            output_size_px: 1080,
            initial_quality: 90,
        }
    }
}

/// État d'un item dans la file d'attente batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchStatus {
    Pending,
    Processing,
    Done,
    Error(String),
}

/// Item de la file de traitement par lot.
#[derive(Debug, Clone)]
pub struct BatchItem {
    pub id: Uuid,
    pub source_path: String,
    pub status: BatchStatus,
    /// Taille finale en octets après export (remplie une fois terminé)
    pub output_size_bytes: Option<u64>,
}

impl BatchItem {
    pub fn new(path: String) -> Self {
        Self {
            id: Uuid::new_v4(),
            source_path: path,
            status: BatchStatus::Pending,
            output_size_bytes: None,
        }
    }

    pub fn filename(&self) -> &str {
        std::path::Path::new(&self.source_path)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(&self.source_path)
    }
}

/// Projet global : image active + calques + réglages.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub version: u32,
    /// Chemin vers l'image source active
    pub active_image_path: Option<String>,
    pub crop: CropSettings,
    pub layers: Vec<Layer>,
    pub export: ExportSettings,
    #[serde(default)]
    pub language: Language,
}

impl Default for Project {
    fn default() -> Self {
        Self {
            version: 1,
            active_image_path: None,
            crop: CropSettings::default(),
            layers: Vec::new(),
            export: ExportSettings::default(),
            language: Language::Fr,
        }
    }
}
