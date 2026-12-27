# ACimage_publisher

I created **ACimage_publisher** to make it faster and easier to prepare and publish my images on **Cults3D**.

Built in Rust with `egui`/`eframe`, it lets you crop with preset ratios, place logo and text watermarks in real time, strip all metadata, optimize file size, and batch export your photos cleanly.

## Features

- **Input formats**: JPEG, PNG, WebP, and **HEIC/HEIF** *(Windows via built-in WIC/WinRT codec — requires Microsoft's "HEIF Image Extensions" installed on Windows)*.
- **Output formats**: JPEG, PNG, WebP.
- **Full metadata stripping**: removes EXIF, GPS, XMP, IPTC, ICC profiles, comments, and PNG metadata chunks from every exported image.
- **Real-time composition**:
  - Smooth GPU-cached drag & resize for PNG logo and text watermarks (`NotoSans`).
  - Logo aspect ratio lock and layer thumbnails in the Assets panel.
  - Non-destructive crop overlay (Free, 1:1, 16:9, 4:3) drawn beneath layers.
- **Drag & drop everywhere**:
  - Drop a PNG onto the **Logos PNG** zone to add a logo (even as the first file).
  - Drop one or more images onto the **Composition** zone (first becomes main image, others go to the batch queue).
  - Drop images onto the **Batch Queue** zone to append them, and click any item to preview it as the main image.
- **Batch export**: parallel processing with `rayon`, live progress, per-file size/error display.
- **Compression budget**: optional max file size (KB) with automatic quality/resolution adjustment while preserving aspect ratio.
- **Projects**: save/load `.acproj` JSON files (image, crop, layers, export settings, UI language).
- **Bilingual UI**: French / English switcher in the top menu bar.

## Build (Windows)

```bash
cargo build --release
```

The executable is generated at `target/release/ACimage_publisher.exe` with the embedded application icon.

---

*Vibecoded with Antigravity.*
