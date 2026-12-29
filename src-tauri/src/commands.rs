//! Tauri command handlers — port of electron/commands/*.ts.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::thread;

use base64::Engine;
use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;

use crate::events;
use crate::orientation;
use crate::passes;
use crate::resolution;
use crate::strips;
use crate::paths::{exec_path, is_translocated, models_path};
use crate::state::AppState;
use crate::upscale::{
    batch_args, double_first_pass_args, double_second_pass_args, single_image_args, spawn_stream,
    BatchArgs, DoubleFirstArgs, DoubleSecondArgs, SingleArgs,
};

// ── Payload types (mirror common/types/types.d.ts) ──────────────────────────

/// Deserialize a JSON string-or-null as a plain String (null → "").
fn deser_opt_str<'de, D: serde::Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let opt: Option<String> = serde::Deserialize::deserialize(d)?;
    Ok(opt.unwrap_or_default())
}

/// Deserialize a JSON number-or-null as i64 (null → 0). The renderer's
/// tileSize atom is `number | null` and defaults to null.
fn deser_opt_i64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<i64, D::Error> {
    let opt: Option<i64> = serde::Deserialize::deserialize(d)?;
    Ok(opt.unwrap_or(0))
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageUpscaylPayload {
    pub image_path: String,
    pub output_path: String,
    pub scale: String,
    pub model: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub gpu_id: String,
    pub save_image_as: String,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub compression: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub custom_width: String,
    #[serde(default)]
    pub use_custom_width: bool,
    #[serde(default, deserialize_with = "deser_opt_i64")]
    pub tile_size: i64,
    #[serde(default)]
    pub tta_mode: bool,
    #[serde(default)]
    pub copy_metadata: bool,
    #[serde(default)]
    pub output_dpi: Option<u32>,
    /// Number of vertical strips to cut the finished image into (None/0/1 =
    /// no cutting). Wall jobs are hung in strips even on a roll printer.
    #[serde(default)]
    pub strip_count: Option<u32>,
    /// Material shared between two adjacent strips, in centimetres.
    #[serde(default)]
    pub strip_overlap_cm: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DoubleUpscaylPayload {
    pub image_path: String,
    pub output_path: String,
    pub scale: String,
    pub model: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub gpu_id: String,
    pub save_image_as: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub compression: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub custom_width: String,
    #[serde(default)]
    pub use_custom_width: bool,
    #[serde(default, deserialize_with = "deser_opt_i64")]
    pub tile_size: i64,
    #[serde(default)]
    pub tta_mode: bool,
    #[serde(default)]
    pub copy_metadata: bool,
    #[serde(default)]
    pub output_dpi: Option<u32>,
    /// Number of vertical strips to cut the finished image into (None/0/1 =
    /// no cutting). Wall jobs are hung in strips even on a roll printer.
    #[serde(default)]
    pub strip_count: Option<u32>,
    /// Material shared between two adjacent strips, in centimetres.
    #[serde(default)]
    pub strip_overlap_cm: Option<f64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchUpscaylPayload {
    pub batch_folder_path: String,
    pub output_path: String,
    pub model: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub gpu_id: String,
    pub save_image_as: String,
    pub scale: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub compression: String,
    #[serde(default, deserialize_with = "deser_opt_str")]
    pub custom_width: String,
    #[serde(default)]
    pub use_custom_width: bool,
    #[serde(default, deserialize_with = "deser_opt_i64")]
    pub tile_size: i64,
    #[serde(default)]
    pub tta_mode: bool,
    #[serde(default)]
    pub copy_metadata: bool,
    #[serde(default)]
    pub output_dpi: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardFile {
    pub name: String,
    pub path: String,
    pub extension: String,
    #[serde(default)]
    pub encoded_buffer: String,
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn sep() -> char {
    std::path::MAIN_SEPARATOR
}

/// Models we ship ourselves, which always live in the bundled models folder.
///
/// This list went stale once already: it still named two models months after
/// they were replaced, so the model we actually ship was being looked up in
/// the user's custom-models folder instead of our own.
const BUNDLED_MODELS: &[&str] = &["4xLSDIRCompactC3"];

fn is_default_model(model: &str) -> bool {
    BUNDLED_MODELS.contains(&model)
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Equivalent of decodeURIComponent for file paths.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn filename_from_path(p: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let s = if p.contains('/') { '/' } else { '\\' };
    p.rsplit(s).next().unwrap_or(p).to_string()
}

fn directory_from_path(p: &str) -> String {
    let s = if p.contains('/') { '/' } else { '\\' };
    let mut parts: Vec<&str> = p.split(s).collect();
    parts.pop();
    parts.join(&s.to_string())
}

fn file_stem(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

fn notify(app: &AppHandle, title: &str, body: &str) {
    let off = app.state::<AppState>().notifications_off.load(Ordering::Relaxed);
    if off {
        return;
    }
    let _ = app.notification().builder().title(title).body(body).show();
}

fn resolve_models_path(app: &AppHandle, state: &AppState, model: &str) -> String {
    if is_default_model(model) {
        return models_path(app).to_string_lossy().to_string();
    }
    if let Ok(guard) = state.custom_models_path.lock() {
        if let Some(p) = guard.as_ref() {
            return p.clone();
        }
    }
    models_path(app).to_string_lossy().to_string()
}

/// Confirms one intermediate pass of a chain landed on disk.
fn pass_wrote(app: &AppHandle, out_path: &str, pass: usize, total: usize) -> bool {
    match std::fs::metadata(out_path) {
        Ok(m) if m.len() > 0 => true,
        _ => {
            let _ = app.emit(
                events::UPSCAYL_ERROR,
                format!(
                    "La passe {pass} sur {total} n'a produit aucune image. \
                     L'agrandissement est interrompu ici."
                ),
            );
            false
        }
    }
}

/// Runs a chain of x4 inference passes, each resized down to its planned
/// width so the last one lands exactly on the target. Intermediates are
/// temporary PNGs (lossless, so repeated passes don't stack JPEG artefacts)
/// and are always cleaned up. Returns true if the run failed or was stopped.
#[allow(clippy::too_many_arguments)]
fn run_pass_chain(
    app: &AppHandle,
    st: &AppState,
    bin: &Path,
    plan: &[u32],
    first_input: &str,
    final_out: &str,
    models: &str,
    model: &str,
    gpu_id: &str,
    save_image_as: &str,
    compression: &str,
    tile_size: i64,
    tta_mode: bool,
    progress_event: &str,
) -> bool {
    let total = plan.len();
    let mut current_input = first_input.to_string();
    let mut temps: Vec<String> = Vec::new();
    let mut failed = false;

    for (idx, width) in plan.iter().enumerate() {
        if st.stopped.load(Ordering::Relaxed) {
            failed = true;
            break;
        }
        let is_last = idx + 1 == total;

        // Let the UI show overall progress instead of restarting at 0%.
        let _ = app.emit(
            events::UPSCAYL_PASS,
            serde_json::json!({ "current": idx + 1, "total": total }),
        );

        let (out_path, format) = if is_last {
            (final_out.to_string(), save_image_as)
        } else {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let mut p = std::env::temp_dir();
            p.push(format!("symps_pass{}_{}.png", idx + 1, nanos));
            let p = p.to_string_lossy().to_string();
            temps.push(p.clone());
            (p, "png")
        };

        let args = crate::upscale::chain_pass_args(&crate::upscale::ChainPassArgs {
            in_file: &current_input,
            out_file: &out_path,
            models_path: models,
            model,
            gpu_id,
            save_image_as: format,
            width: *width,
            // Only compress the final output; intermediates stay lossless.
            compression: if is_last { compression } else { "" },
            tile_size,
            tta_mode,
        });

        if spawn_stream(app, st, bin, &args, progress_event).failed {
            failed = true;
            break;
        }
        // Check each pass instead of only the last one. A chain whose second
        // pass wrote nothing used to carry on feeding the next pass a file
        // that was not there, and the whole job failed at the end with the
        // last pass named as the culprit.
        if !is_last && !pass_wrote(app, &out_path, idx + 1, total) {
            failed = true;
            break;
        }
        current_input = out_path;
    }

    for t in &temps {
        let _ = fs::remove_file(t);
    }
    failed
}

/// Cuts a finished output into vertical strips, when the user asked for it.
///
/// Never fails the job: the full-size file is already written and usable, so a
/// cutting problem is reported as a warning instead of losing the upscale.
fn cut_into_strips(
    app: &AppHandle,
    out_file: &str,
    save_image_as: &str,
    strip_count: Option<u32>,
    strip_overlap_cm: Option<f64>,
    output_dpi: Option<u32>,
) {
    let count = match strip_count {
        Some(c) if c > 1 => c,
        _ => return,
    };
    let path = Path::new(out_file);
    let Some(parent) = path.parent() else { return };
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "image".to_string());
    let dir = parent.join(format!("{stem}_bandes"));

    // The overlap is entered in centimetres. Turning it into pixels needs the
    // print resolution; in factor mode none was chosen, so assume the house
    // standard — it is only ever used for this conversion.
    let dpi = output_dpi.unwrap_or(300) as f64;
    let overlap = (strip_overlap_cm.unwrap_or(0.0).max(0.0) / 2.54 * dpi).round();
    let overlap = overlap.clamp(0.0, u32::MAX as f64) as u32;

    match strips::cut(
        path,
        &dir,
        &stem,
        save_image_as,
        count,
        overlap,
        output_dpi,
    ) {
        Ok((folder, produced)) => {
            let _ = app.emit(
                events::UPSCAYL_STRIPS,
                serde_json::json!({
                    "folder": folder.to_string_lossy(),
                    "count": produced,
                }),
            );
        }
        Err(e) => {
            let _ = app.emit(
                events::UPSCAYL_WARNING,
                format!(
                    "Découpe en bandes impossible : {e}. L'image complète a bien été enregistrée."
                ),
            );
        }
    }
}

/// Reports what the app resolved before a run, and stops early with a message
/// a person can act on when the environment is the problem.
///
/// Returns true if the job must not start. Everything it emits lands in the
/// Logs panel, so a failure report carries the paths instead of only the
/// binary's own complaint about a path it does not explain.
fn preflight(app: &AppHandle, st: &AppState, bin: &Path, models: &str, model: &str) -> bool {
    let _ = app.emit(
        events::UPSCAYL_PROGRESS,
        format!(
            "PATHS: bin={} (exists={}) models={} (exists={})\n",
            bin.display(),
            bin.exists(),
            models,
            Path::new(models).exists()
        ),
    );

    if is_translocated(app) {
        let _ = app.emit(
            events::UPSCAYL_ERROR,
            "macOS exécute l'application depuis une copie temporaire et \
             protégée, ce qui l'empêche d'accéder à ses propres fichiers. \
             Fermez l'application, glissez « Symp's Upscale » dans le dossier \
             Applications, puis relancez-la depuis là.",
        );
        return true;
    }

    if !bin.exists() {
        let _ = app.emit(
            events::UPSCAYL_ERROR,
            format!(
                "Le moteur d'agrandissement est introuvable à l'emplacement \
                 attendu : {}. L'installation est probablement incomplète.",
                bin.display()
            ),
        );
        return true;
    }

    if !Path::new(models).exists() {
        let _ = app.emit(
            events::UPSCAYL_ERROR,
            format!("Le dossier de modèles est introuvable : {models}."),
        );
        return true;
    }

    // The engine's own message for a missing model is misleading: when the
    // file is unreadable it retries with its executable directory glued to
    // the front, and reports that doubled path instead of the real one.
    let param = Path::new(models).join(format!("{model}.param"));
    if !param.exists() {
        let _ = app.emit(
            events::UPSCAYL_ERROR,
            format!(
                "Le modèle « {model} » est introuvable. Ouvrez les Paramètres \
                 et resélectionnez un modèle. (Fichier attendu : {})",
                param.display()
            ),
        );
        return true;
    }

    // The engine runs its inference on the GPU through Vulkan, which it links
    // at load time. Without the runtime, which comes with the graphics driver
    // and is not ours to ship, the process is killed before its first line of
    // code: no output, no file, nothing to go on. Say it here instead.
    if crate::upscale::vulkan_runtime().is_none() {
        let _ = app.emit(
            events::UPSCAYL_ERROR,
            "Cette machine n'a pas de moteur graphique Vulkan (vulkan-1.dll \
             est introuvable). L'agrandissement se fait sur la carte graphique \
             et ne peut pas démarrer sans lui. Installez ou mettez à jour le \
             pilote de la carte graphique (Intel, AMD ou NVIDIA) depuis le \
             site du fabricant, puis relancez Symp's Upscale.",
        );
        return true;
    }

    // Everything above exists; check that it actually loads. One spawn, and
    // only until the first success of the session.
    let known_good = st
        .engine_loads
        .lock()
        .map(|g| *g == Some(true))
        .unwrap_or(false);
    if !known_good {
        let probe = crate::upscale::probe_engine(bin);
        let _ = app.emit(
            events::UPSCAYL_PROGRESS,
            format!(
                "ENGINE: ran={} code={:?} output={} octets\n",
                probe.ran,
                probe.code,
                probe.output.len()
            ),
        );

        if !probe.ran {
            let _ = app.emit(
                events::UPSCAYL_ERROR,
                format!(
                    "Le moteur d'agrandissement n'a pas pu être lancé : {}. \
                     Un antivirus bloque peut-être le fichier {}.",
                    probe.error.unwrap_or_default(),
                    bin.display()
                ),
            );
            return true;
        }

        // Only refuse on a certainty: the executable printed nothing and
        // exited with a status that names the reason. Anything else is left
        // to the run itself, which reports its own errors.
        let loader_failure = !probe.loaded()
            && probe
                .code
                .map(|c| crate::upscale::describe_exit_code(c).is_some())
                .unwrap_or(false);
        if loader_failure {
            let detail = probe
                .code
                .and_then(crate::upscale::describe_exit_code)
                .unwrap_or("le système n'a pas pu le charger");
            let _ = app.emit(
                events::UPSCAYL_ERROR,
                format!("Le moteur d'agrandissement ne démarre pas sur cette machine : {detail}"),
            );
            return true;
        }

        if probe.loaded() {
            if let Ok(mut g) = st.engine_loads.lock() {
                *g = Some(true);
            }
        }
    }

    false
}

/// Windows blocks unknown programs from writing to Downloads, Documents,
/// Pictures and Desktop through Controlled Folder Access, and reports nothing
/// but "access denied". An unsigned build that was just downloaded is exactly
/// what it targets, so the bare error needs saying out loud.
fn protected_folder_hint(dest: &str) -> String {
    let lower = dest.to_lowercase();
    let protected = [
        "downloads",
        "documents",
        "pictures",
        "desktop",
        "téléchargements",
        "images",
        "bureau",
    ]
    .iter()
    .any(|d| lower.contains(d));
    if protected {
        " Windows protège peut-être ce dossier : Sécurité Windows, \
         Protection contre les rançongiciels, Accès contrôlé aux dossiers. \
         Autorisez Symp's Upscale, ou enregistrez dans un autre dossier."
            .to_string()
    } else {
        String::new()
    }
}

/// A directory the engine can write into whose path holds no non-ASCII
/// character, or None when the destination needs no help.
///
/// The Windows build of upscayl-bin reports success and writes nothing when
/// asked to produce a file under a path containing an accented character: a
/// run into `C:\Users\Loïc Symp's\Downloads` exits 0, prints "Upscayled
/// Successfully", and leaves the folder empty. The same binary's Linux build
/// handles that path, and an accent, an apostrophe and a space, without
/// trouble, so this is specific to its Windows path handling and not
/// something a caller can argue with.
///
/// `C:\Users\Public` is writable by a standard account and, unlike both the
/// profile directory and TEMP, never carries the account name.
fn ascii_staging_dir(dest: &str) -> Option<std::path::PathBuf> {
    if dest.is_ascii() {
        return None;
    }
    #[cfg(target_os = "windows")]
    {
        let base = std::env::var("PUBLIC").unwrap_or_else(|_| "C:\\Users\\Public".to_string());
        let dir = std::path::PathBuf::from(base).join("SympsUpscale");
        if !dir.to_string_lossy().is_ascii() {
            return None;
        }
        if std::fs::create_dir_all(&dir).is_err() {
            return None;
        }
        Some(dir)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// A unique file name inside `dir`, keeping `ext`.
fn staged_path(dir: &std::path::Path, ext: &str) -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    dir.join(format!("staged_{nanos}.{ext}"))
        .to_string_lossy()
        .to_string()
}

/// Moves a staged result onto its real destination, across volumes if needed.
fn adopt_staged(app: &AppHandle, staged: &str, dest: &str) -> bool {
    if let Some(parent) = Path::new(dest).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    // rename is atomic but fails across volumes; copy then is the fallback.
    if std::fs::rename(staged, dest).is_ok() {
        return true;
    }
    match std::fs::copy(staged, dest) {
        Ok(_) => {
            let _ = std::fs::remove_file(staged);
            true
        }
        Err(e) => {
            let _ = app.emit(
                events::UPSCAYL_ERROR,
                format!(
                    "Impossible de déplacer le résultat vers {dest} : {e}.{}",
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        protected_folder_hint(dest)
                    } else {
                        String::new()
                    }
                ),
            );
            false
        }
    }
}

/// Confirms the engine actually produced the file we are about to announce.
///
/// The engine prints "Upscayled Successfully" and exits 0 even when the file
/// did not land where `-o` asked, which leaves the interface pointing at
/// nothing and blaming its own preview. Reporting the directory's real
/// contents turns that into something answerable.
fn verify_output(app: &AppHandle, out_file: &str, hint: &str) -> bool {
    let path = Path::new(out_file);
    match std::fs::metadata(path) {
        Ok(m) if m.len() > 0 => {
            let _ = app.emit(
                events::UPSCAYL_PROGRESS,
                format!("OUTPUT: {} ({} octets)\n", out_file, m.len()),
            );
            true
        }
        other => {
            let why = match other {
                Ok(_) => "le fichier est vide".to_string(),
                Err(e) => e.to_string(),
            };
            // What IS in the folder, so a wrong name shows up immediately.
            let listing = path
                .parent()
                .and_then(|d| std::fs::read_dir(d).ok())
                .map(|rd| {
                    let mut names: Vec<String> = rd
                        .filter_map(|e| e.ok())
                        .map(|e| e.file_name().to_string_lossy().to_string())
                        .filter(|n| n.contains("_upscaled_"))
                        .collect();
                    names.sort();
                    names.truncate(5);
                    names.join(", ")
                })
                .unwrap_or_default();
            let _ = app.emit(
                events::UPSCAYL_ERROR,
                format!(
                    "Le moteur a signalé une réussite mais le fichier est \
                     introuvable : {out_file} ({why}). Fichiers « _upscaled_ » \
                     présents dans le dossier : {}.{}",
                    if listing.is_empty() { "aucun".to_string() } else { listing },
                    if hint.is_empty() { protected_folder_hint(out_file) } else { hint.to_string() }
                ),
            );
            false
        }
    }
}

// ── Upscale commands ────────────────────────────────────────────────────────

#[tauri::command]
pub fn upscale_image(app: AppHandle, payload: ImageUpscaylPayload) {
    thread::spawn(move || {
        let state = app.state::<AppState>();
        let st: &AppState = state.inner();
        st.stopped.store(false, Ordering::Relaxed);
        st.clear_children();

        let custom_width = if payload.use_custom_width {
            payload.custom_width.clone()
        } else {
            String::new()
        };
        let image_path = percent_decode(&payload.image_path);
        let input_dir = directory_from_path(&image_path);
        let output_dir = percent_decode(&payload.output_path);
        let file_name_with_ext = filename_from_path(&image_path);
        let file_name = file_stem(&file_name_with_ext);
        // Name the file after what the user chose, not after our internals.
        // The model used to be appended; with one model it said nothing, and
        // it made every name 18 characters longer for no one's benefit.
        let scale_or_width = if !custom_width.is_empty() {
            format!("{custom_width}px")
        } else {
            format!("{}x", payload.scale)
        };
        let out_file = format!(
            "{output_dir}{}{file_name}_upscaled_{scale_or_width}.{}",
            sep(),
            payload.save_image_as
        );

        if Path::new(&out_file).exists() && !payload.overwrite {
            let _ = app.emit(events::UPSCAYL_DONE, out_file);
            return;
        }

        let bin = exec_path(&app);
        let models = resolve_models_path(&app, st, &payload.model);
        if preflight(&app, st, &bin, &models, &payload.model) {
            return;
        }

        // Bake EXIF orientation into a temp copy so the output isn't rotated.
        let decoded_input_dir = percent_decode(&input_dir);
        let decoded_file = percent_decode(&file_name_with_ext);
        let full_input = format!("{decoded_input_dir}{}{decoded_file}", sep());
        let oriented = orientation::normalized_input(&full_input);
        let (arg_input_dir, arg_file) = match &oriented {
            Some(tmp) => (
                directory_from_path(&tmp.to_string_lossy()),
                filename_from_path(&tmp.to_string_lossy()),
            ),
            None => (decoded_input_dir.clone(), decoded_file.clone()),
        };

        // Reaching a target width bigger than one x4 pass needs a chain of
        // passes: the binary caps `-s` at 4 and its `-w` only resizes with a
        // classic filter, so a single pass would be x4 of real detail plus
        // plain interpolation on top.
        let full_input = format!("{arg_input_dir}{}{arg_file}", sep());
        let src_dims = image::image_dimensions(&full_input).ok();

        let target_width: Option<u32> = if !custom_width.is_empty() {
            // Print mode: the width is the target.
            custom_width.parse::<u32>().ok().filter(|w| *w > 0)
        } else {
            // Factor mode: only factors beyond one pass need chaining. 2x/3x/4x
            // are handled natively by `-s`; 6x and 8x are not (the binary
            // silently falls back to x4), so derive a width and chain.
            payload
                .scale
                .parse::<u32>()
                .ok()
                .filter(|s| *s > 4)
                .and_then(|s| src_dims.map(|(w, _)| w.saturating_mul(s)))
        };

        let pass_plan: Vec<u32> = match (target_width, src_dims) {
            (Some(target), Some((src_w, _))) => passes::plan(src_w, target),
            _ => Vec::new(),
        };

        // The engine cannot write under a non-ASCII path on Windows, so give
        // it an ASCII one and move the result into place ourselves.
        let staging = ascii_staging_dir(&out_file);
        let engine_out = match &staging {
            Some(dir) => staged_path(dir, &payload.save_image_as),
            None => out_file.clone(),
        };
        if staging.is_some() {
            let _ = app.emit(
                events::UPSCAYL_PROGRESS,
                format!("STAGING: {engine_out}\n"),
            );
        }

        let mut silent_hint = String::new();
        let failed = if pass_plan.len() > 1 {
            run_pass_chain(
                &app,
                st,
                &bin,
                &pass_plan,
                &full_input,
                &engine_out,
                &models,
                &payload.model,
                &payload.gpu_id,
                &payload.save_image_as,
                &payload.compression,
                payload.tile_size,
                payload.tta_mode,
                events::UPSCAYL_PROGRESS,
            )
        } else {
            let args = single_image_args(&SingleArgs {
                input_dir: &arg_input_dir,
                file_name_with_ext: &arg_file,
                out_file: &engine_out,
                models_path: &models,
                model: &payload.model,
                scale: &payload.scale,
                gpu_id: &payload.gpu_id,
                save_image_as: &payload.save_image_as,
                custom_width: &custom_width,
                compression: &payload.compression,
                tile_size: payload.tile_size,
                tta_mode: payload.tta_mode,
            });
            let outcome = spawn_stream(&app, st, &bin, &args, events::UPSCAYL_PROGRESS);
            silent_hint = outcome.silent_hint();
            outcome.failed
        };
        // Clean up the temporary orientation-normalized input, if any.
        if let Some(tmp) = &oriented {
            let _ = fs::remove_file(tmp);
        }
        if (failed || st.stopped.load(Ordering::Relaxed)) && staging.is_some() {
            let _ = fs::remove_file(&engine_out);
        }
        if !failed && !st.stopped.load(Ordering::Relaxed) {
            if staging.is_some() && !adopt_staged(&app, &engine_out, &out_file) {
                return;
            }
            // Stamp the print resolution so the file opens at its intended
            // physical size instead of defaulting to 72 DPI.
            if let Some(dpi) = payload.output_dpi {
                resolution::write_dpi(&out_file, dpi);
            }
            if !verify_output(&app, &out_file, &silent_hint) {
                return;
            }
            let _ = app.emit(events::UPSCAYL_DONE, out_file.clone());
            // After the preview is live: cutting a wall-sized file takes a
            // while and the full image is already usable without it.
            cut_into_strips(
                &app,
                &out_file,
                &payload.save_image_as,
                payload.strip_count,
                payload.strip_overlap_cm,
                payload.output_dpi,
            );
            notify(&app, "Symp's Upscale", "Image agrandie avec succès.");
        }
    });
}

#[tauri::command]
pub fn double_upscale_image(app: AppHandle, payload: DoubleUpscaylPayload) {
    thread::spawn(move || {
        let state = app.state::<AppState>();
        let st: &AppState = state.inner();
        st.stopped.store(false, Ordering::Relaxed);
        st.clear_children();

        let custom_width = if payload.use_custom_width {
            payload.custom_width.clone()
        } else {
            String::new()
        };
        let image_path = percent_decode(&payload.image_path);
        let input_dir = directory_from_path(&image_path);
        let output_dir = percent_decode(&payload.output_path);
        let full_file_name = filename_from_path(&image_path);
        let file_name = file_stem(&full_file_name);

        let scale_or_width = if !custom_width.is_empty() {
            format!("{custom_width}px")
        } else {
            format!("{}x", payload.scale)
        };
        let out_file = format!(
            "{output_dir}{}{file_name}_upscaled_{scale_or_width}.{}",
            sep(),
            payload.save_image_as
        );

        let bin = exec_path(&app);
        let models = resolve_models_path(&app, st, &payload.model);
        if preflight(&app, st, &bin, &models, &payload.model) {
            return;
        }

        // Bake EXIF orientation into a temp copy so the output isn't rotated.
        let decoded_file = percent_decode(&full_file_name);
        let full_input = format!("{input_dir}{}{decoded_file}", sep());
        let oriented = orientation::normalized_input(&full_input);
        let (arg_input_dir, arg_file) = match &oriented {
            Some(tmp) => (
                directory_from_path(&tmp.to_string_lossy()),
                filename_from_path(&tmp.to_string_lossy()),
            ),
            None => (input_dir.clone(), decoded_file.clone()),
        };

        // FIRST PASS
        let args1 = double_first_pass_args(&DoubleFirstArgs {
            input_dir: &arg_input_dir,
            full_file_name: &arg_file,
            out_file: &out_file,
            models_path: &models,
            model: &payload.model,
            scale: &payload.scale,
            gpu_id: &payload.gpu_id,
            save_image_as: &payload.save_image_as,
            custom_width: &custom_width,
            tile_size: payload.tile_size,
        });
        // Double upscale is two runs of the binary, each counting 0->100%.
        // Announce them so the bar spans the whole job instead of filling
        // up twice.
        let _ = app.emit(
            events::UPSCAYL_PASS,
            serde_json::json!({ "current": 1, "total": 2 }),
        );
        let failed1 = spawn_stream(&app, st, &bin, &args1, events::DOUBLE_UPSCAYL_PROGRESS).failed;
        // Clean up the temporary orientation-normalized input, if any.
        if let Some(tmp) = &oriented {
            let _ = fs::remove_file(tmp);
        }
        if failed1 || st.stopped.load(Ordering::Relaxed) {
            return;
        }

        // SECOND PASS
        let args2 = double_second_pass_args(&DoubleSecondArgs {
            out_file: &out_file,
            models_path: &models,
            model: &payload.model,
            scale: &payload.scale,
            gpu_id: &payload.gpu_id,
            save_image_as: &payload.save_image_as,
            custom_width: &custom_width,
            compression: &payload.compression,
            tile_size: payload.tile_size,
            tta_mode: payload.tta_mode,
        });
        let _ = app.emit(
            events::UPSCAYL_PASS,
            serde_json::json!({ "current": 2, "total": 2 }),
        );
        let failed2 = spawn_stream(&app, st, &bin, &args2, events::DOUBLE_UPSCAYL_PROGRESS).failed;
        if !failed2 && !st.stopped.load(Ordering::Relaxed) {
            // Stamp the print resolution so the file opens at its intended
            // physical size instead of defaulting to 72 DPI.
            if let Some(dpi) = payload.output_dpi {
                resolution::write_dpi(&out_file, dpi);
            }
            if !verify_output(&app, &out_file, "") {
                return;
            }
            let _ = app.emit(events::DOUBLE_UPSCAYL_DONE, out_file.clone());
            cut_into_strips(
                &app,
                &out_file,
                &payload.save_image_as,
                payload.strip_count,
                payload.strip_overlap_cm,
                payload.output_dpi,
            );
            notify(&app, "Symp's Upscale", "Image agrandie avec succès.");
        }
    });
}

#[tauri::command]
pub fn batch_upscale_image(app: AppHandle, payload: BatchUpscaylPayload) {
    thread::spawn(move || {
        let state = app.state::<AppState>();
        let st: &AppState = state.inner();
        st.stopped.store(false, Ordering::Relaxed);
        st.clear_children();

        let custom_width = if payload.use_custom_width {
            payload.custom_width.clone()
        } else {
            String::new()
        };
        let input_dir = percent_decode(&payload.batch_folder_path);
        let mut output_folder = percent_decode(&payload.output_path);
        let model_label = payload
            .model
            .strip_prefix("upscayl-")
            .unwrap_or(&payload.model)
            .to_string();
        let size_part = if !custom_width.is_empty() {
            format!("{custom_width}px")
        } else {
            format!("{}x", payload.scale)
        };
        let folder_name = format!(
            "upscaled_{}_{model_label}_{size_part}",
            payload.save_image_as
        );
        output_folder = format!("{output_folder}{}{folder_name}", sep());

        if !Path::new(&output_folder).exists() {
            let _ = fs::create_dir_all(&output_folder);
        }

        let bin = exec_path(&app);
        let models = resolve_models_path(&app, st, &payload.model);
        if preflight(&app, st, &bin, &models, &payload.model) {
            return;
        }
        let args = batch_args(&BatchArgs {
            input_dir: &input_dir,
            output_dir: &output_folder,
            models_path: &models,
            model: &payload.model,
            scale: &payload.scale,
            gpu_id: &payload.gpu_id,
            save_image_as: &payload.save_image_as,
            custom_width: &custom_width,
            compression: &payload.compression,
            tile_size: payload.tile_size,
            tta_mode: payload.tta_mode,
        });

        let failed = spawn_stream(&app, st, &bin, &args, events::FOLDER_UPSCAYL_PROGRESS).failed;
        if !failed && !st.stopped.load(Ordering::Relaxed) {
            // Same check as a single image, counted over the folder: a batch
            // that produced nothing must not be announced as finished.
            let produced = fs::read_dir(&output_folder)
                .map(|rd| rd.filter_map(|e| e.ok()).count())
                .unwrap_or(0);
            if produced == 0 {
                let _ = app.emit(
                    events::UPSCAYL_ERROR,
                    format!(
                        "Le moteur a signalé une réussite mais aucune image \
                         n'a été écrite dans {output_folder}.{}",
                        protected_folder_hint(&output_folder)
                    ),
                );
                return;
            }
            let _ = app.emit(
                events::FOLDER_UPSCAYL_PROGRESS,
                format!("OUTPUT: {produced} image(s) dans {output_folder}\n"),
            );
            // Stamp every result so the whole batch opens at the right size.
            if let Some(dpi) = payload.output_dpi {
                resolution::write_dpi_in_dir(&output_folder, dpi);
            }
            let _ = app.emit(events::FOLDER_UPSCAYL_DONE, output_folder);
            notify(&app, "Symp's Upscale", "Images agrandies avec succès.");
        }
    });
}

#[tauri::command]
pub fn stop_upscale(state: State<'_, AppState>) {
    state.stopped.store(true, Ordering::Relaxed);
    if let Ok(children) = state.children.lock() {
        for child in children.iter() {
            if let Ok(mut c) = child.lock() {
                let _ = c.kill();
            }
        }
    }
}

// ── Dialogs ─────────────────────────────────────────────────────────────────

const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "jfif", "webp"];

#[tauri::command]
pub async fn select_file(app: AppHandle) -> Option<String> {
    let mut dialog = app.dialog().file().add_filter("Images", IMAGE_EXTS);
    if let Some(dir) = app.state::<AppState>().saved_image_path.lock().ok().and_then(|g| g.clone()) {
        dialog = dialog.set_directory(dir);
    }
    let picked = dialog.blocking_pick_file();

    let path = picked.and_then(|f| f.into_path().ok())?;
    let path_str = path.to_string_lossy().to_string();

    let lower = path_str.to_lowercase();
    let valid = IMAGE_EXTS.iter().any(|e| lower.ends_with(&format!(".{e}")));
    if !valid {
        app.dialog()
            .message("The selected file is not a valid image. Make sure you select a '.png', '.jpg', or '.webp' file.")
            .title("Invalid File")
            .kind(MessageDialogKind::Error)
            .blocking_show();
        return None;
    }

    if let Ok(mut g) = app.state::<AppState>().saved_image_path.lock() {
        *g = Some(directory_from_path(&path_str));
    }
    Some(path_str)
}

#[tauri::command]
pub async fn select_folder(app: AppHandle) -> Option<String> {
    let mut dialog = app.dialog().file();
    if let Some(dir) = app.state::<AppState>().saved_batch_path.lock().ok().and_then(|g| g.clone()) {
        dialog = dialog.set_directory(dir);
    }
    let picked = dialog.blocking_pick_folder();
    let path = picked.and_then(|f| f.into_path().ok())?;
    let path_str = path.to_string_lossy().to_string();
    if let Ok(mut g) = app.state::<AppState>().saved_batch_path.lock() {
        *g = Some(path_str.clone());
    }
    Some(path_str)
}

#[tauri::command]
pub async fn select_custom_models_folder(app: AppHandle) -> Option<String> {
    let picked = app.dialog().file().blocking_pick_folder();
    let path = picked.and_then(|f| f.into_path().ok())?;
    let path_str = path.to_string_lossy().to_string();

    let ends_models = path_str.ends_with(&format!("{}models", sep()))
        || path_str.ends_with(&format!("{}models{}", sep(), sep()));
    if !ends_models {
        app.dialog()
            .message("Please make sure that the folder name is 'models' and nothing else.")
            .title("Invalid Folder")
            .kind(MessageDialogKind::Error)
            .blocking_show();
        return None;
    }

    if let Ok(mut g) = app.state::<AppState>().custom_models_path.lock() {
        *g = Some(path_str.clone());
    }
    emit_models_list(&app, &path_str);
    Some(path_str)
}

// ── Models ──────────────────────────────────────────────────────────────────

fn emit_models_list(app: &AppHandle, folder: &str) {
    let mut models: Vec<String> = Vec::new();
    if let Ok(entries) = fs::read_dir(folder) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            let lower = name.to_lowercase();
            if lower.ends_with(".param") || lower.ends_with(".bin") {
                let stem = file_stem(&name);
                if !models.contains(&stem) {
                    models.push(stem);
                }
            }
        }
    }
    let _ = app.emit(events::CUSTOM_MODEL_FILES_LIST, models);
}

#[tauri::command]
pub fn get_custom_models_list(app: AppHandle, state: State<'_, AppState>, payload: Option<String>) {
    if let Some(folder) = payload {
        if let Ok(mut g) = state.custom_models_path.lock() {
            *g = Some(folder.clone());
        }
        emit_models_list(&app, &folder);
    }
}

// ── Misc ────────────────────────────────────────────────────────────────────

#[tauri::command]
pub fn open_folder(app: AppHandle, payload: String) {
    use tauri_plugin_opener::OpenerExt;
    let _ = app.opener().open_path(payload, None::<&str>);
}

#[tauri::command]
pub fn paste_image(app: AppHandle, payload: ClipboardFile) {
    if payload.name.is_empty() || payload.encoded_buffer.is_empty() {
        return;
    }
    if !IMAGE_EXTS.contains(&payload.extension.to_lowercase().as_str()) {
        let _ = app.emit(events::PASTE_IMAGE_SAVE_ERROR, "Unsupported Image Format");
        return;
    }
    let target = format!("{}{}{}", payload.path, sep(), payload.name);
    match base64::engine::general_purpose::STANDARD.decode(&payload.encoded_buffer) {
        Ok(bytes) => match fs::write(&target, bytes) {
            Ok(_) => {
                let _ = app.emit(events::PASTE_IMAGE_SAVE_SUCCESS, target);
            }
            Err(e) => {
                let _ = app.emit(events::PASTE_IMAGE_SAVE_ERROR, e.to_string());
            }
        },
        Err(e) => {
            let _ = app.emit(events::PASTE_IMAGE_SAVE_ERROR, e.to_string());
        }
    }
}

#[tauri::command]
pub fn get_file_size(path: String) -> Option<u64> {
    fs::metadata(path).ok().map(|m| m.len())
}

#[tauri::command]
pub fn get_app_version(app: AppHandle) -> String {
    format!("{} FOSS", app.package_info().version)
}

#[tauri::command]
pub fn get_gpu_info() -> serde_json::Value {
    serde_json::Value::Null
}

#[tauri::command]
pub fn get_system_info() -> serde_json::Value {
    use sysinfo::System;
    let sys = System::new_all();
    let cpus = sys.cpus();
    let model = cpus
        .first()
        .map(|c| c.brand().trim().to_string())
        .unwrap_or_default();

    let platform = if cfg!(target_os = "windows") {
        "win"
    } else if cfg!(target_os = "macos") {
        "mac"
    } else {
        "linux"
    };

    serde_json::json!({
        "platform": platform,
        "release": System::os_version().unwrap_or_default(),
        "arch": std::env::consts::ARCH,
        "model": model,
        "cpuCount": cpus.len(),
    })
}

#[tauri::command]
pub fn set_notifications_off(state: State<'_, AppState>, value: bool) {
    state.notifications_off.store(value, Ordering::Relaxed);
}

/// A report on whether the engine can run on this machine, as text meant to
/// be read by the person in front of it and pasted into a message.
///
/// This exists because of how long the opposite took. An upscale that failed
/// silently on a Windows machine cost several rounds of guessing at a distance
/// — the path, the folder protection, the file name — when one look at what
/// the engine actually does on that machine would have answered it.
#[tauri::command]
pub fn engine_diagnostics(app: AppHandle, state: State<'_, AppState>) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };

    line(format!(
        "Symp's Upscale {} — {} {} {}",
        app.package_info().version,
        std::env::consts::OS,
        sysinfo::System::os_version().unwrap_or_default(),
        std::env::consts::ARCH
    ));

    let bin = exec_path(&app);
    let size = fs::metadata(&bin).map(|m| m.len()).unwrap_or(0);
    line(format!("Moteur : {}", bin.display()));
    line(format!(
        "  présent : {}{}",
        if bin.exists() { "oui" } else { "NON" },
        if size > 0 {
            format!(" ({size} octets)")
        } else {
            String::new()
        }
    ));

    // The library the engine links at load time, and the one real cause of a
    // process that dies before printing anything.
    match crate::upscale::vulkan_runtime() {
        Some(p) => line(format!("Vulkan : {}", p.display())),
        None => line(
            "Vulkan : INTROUVABLE — installez ou mettez à jour le pilote de la \
             carte graphique, l'agrandissement ne peut pas fonctionner sans lui"
                .to_string(),
        ),
    }

    #[cfg(target_os = "windows")]
    if let Some(dir) = bin.parent() {
        let vcomp = dir.join("vcomp140.dll");
        line(format!(
            "vcomp140.dll : {}",
            if vcomp.exists() { "présent" } else { "MANQUANT" }
        ));
    }

    let models = models_path(&app);
    let installed: Vec<String> = fs::read_dir(&models)
        .map(|rd| {
            let mut v: Vec<String> = rd
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .filter(|n| n.ends_with(".param"))
                .map(|n| n.trim_end_matches(".param").to_string())
                .collect();
            v.sort();
            v
        })
        .unwrap_or_default();
    line(format!("Modèles : {}", models.display()));
    line(format!(
        "  trouvés : {}",
        if installed.is_empty() {
            "AUCUN".to_string()
        } else {
            installed.join(", ")
        }
    ));

    // The decisive test: start the engine and see whether it speaks.
    let probe = crate::upscale::probe_engine(&bin);
    line(format!(
        "Démarrage du moteur : {}",
        if probe.loaded() {
            "OK".to_string()
        } else if !probe.ran {
            format!(
                "ÉCHEC du lancement ({})",
                probe.error.clone().unwrap_or_default()
            )
        } else {
            let detail = probe
                .code
                .and_then(crate::upscale::describe_exit_code)
                .unwrap_or("le moteur n'a rien affiché");
            format!(
                "ÉCHEC (code {:?}) — {detail}",
                probe.code.unwrap_or_default()
            )
        }
    ));
    if probe.loaded() {
        if let Ok(mut g) = state.engine_loads.lock() {
            *g = Some(true);
        }
        if let Some(first) = probe.output.lines().find(|l| !l.trim().is_empty()) {
            line(format!("  réponse : {}", first.trim()));
        }
    }

    // Where the user's own files would be written, since a destination the
    // app cannot write to looks exactly like an engine that does nothing.
    let writable = app
        .path()
        .picture_dir()
        .ok()
        .map(|d| {
            let probe_file = d.join(".symps_write_test");
            let ok = fs::write(&probe_file, b"ok").is_ok();
            let _ = fs::remove_file(&probe_file);
            (d, ok)
        });
    if let Some((dir, ok)) = writable {
        line(format!(
            "Écriture dans {} : {}{}",
            dir.display(),
            if ok { "OK" } else { "REFUSÉE" },
            if ok {
                String::new()
            } else {
                protected_folder_hint(&dir.to_string_lossy())
            }
        ));
    }

    out
}
