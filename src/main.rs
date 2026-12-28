//! Easy Video Compressor — clone de tinyvid en Rust/qtrs (Qt6).
//!
//! Deux fonctions :
//!  - Ré-encoder une vidéo vers une TAILLE CIBLE (débit ajusté automatiquement),
//!    avec choix de la RÉSOLUTION et des FPS, et éventuellement la DÉCOUPE
//!    (passages à conserver) définie dans l'onglet Couper.
//!  - Couper des scènes via un lecteur vidéo embarqué (Qt Multimedia,
//!    micro-bridge cxx) et une sélection de passages à conserver.
//!
//! Interface 100 % qtrs (Qt6 Widgets). Le travail lourd (ffmpeg) tourne dans
//! un thread séparé ; l'UI est mise à jour par une pompe QTimer (200 ms).
//! Le lecteur utilise un micro-bridge cxx (`qtbridge`) car qtrs 0.5.9
//! n'expose pas Qt Multimedia.

mod ffmpeg;
mod qtbridge;

use qtrs::prelude::*;
use qtrs::ffi;
use cxx::let_cxx_string;
use qtbridge::qtbridge::{
    embed_video_widget, install_close_guard, install_drop_filter, player_create, player_duration,
    player_is_playing, player_open, player_pause, player_play, player_position, player_seek,
    player_set_volume, player_stop, segment_bar_create, segment_bar_set, segment_bar_set_position,
    video_widget_create,
};
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// --- Guard de fermeture (voir EvcCloseGuard dans evc_bridge.h) ---
// Ponts entre le filtre d'événements C++ et les Arc de l'état. Une seule
// instance d'application par processus ; les callbacks ne sont appelés que
// depuis le thread UI (Qt l'impose). `static` + Mutex/RwLock (Sync requis
// pour un static) : écrits une fois au démarrage, lus depuis le thread UI.
static GUARD_BUSY: Mutex<Option<Arc<Mutex<bool>>>> = Mutex::new(None);
static GUARD_CANCEL: Mutex<Option<Arc<Mutex<bool>>>> = Mutex::new(None);
/// Chemin du fichier déposé (glisser-déposer) : lu par la pompe UI.
static DROPPED_PATH: Mutex<Option<String>> = Mutex::new(None);

/// Installe les Arc du guard (appelé une fois, thread UI, avant app.exec()).
/// SAFETY : doit être appelé avant que le filtre C++ ne soit installé.
unsafe fn init_guard(busy: Arc<Mutex<bool>>, cancel: Arc<Mutex<bool>>) {
    if let Ok(mut b) = GUARD_BUSY.lock() {
        *b = Some(busy);
    }
    if let Ok(mut c) = GUARD_CANCEL.lock() {
        *c = Some(cancel);
    }
}

unsafe extern "C" fn guard_busy() -> bool {
    // SAFETY : appelé uniquement depuis le thread UI (filtre d'événements Qt).
    GUARD_BUSY
        .lock()
        .ok()
        .and_then(|b| b.clone())
        .map(|b| b.lock().map(|g| *g).unwrap_or(false))
        .unwrap_or(false)
}

unsafe extern "C" fn guard_cancel() {
    // SAFETY : idem guard_busy.
    if let Ok(c) = GUARD_CANCEL.lock() {
        if let Some(c) = c.as_ref() {
            if let Ok(mut g) = c.lock() {
                *g = true;
            }
        }
    }
}

/// Callback du filtre de drop : stocke le chemin pour la pompe UI.
unsafe extern "C" fn drop_cb(path_ptr: usize) {
    if path_ptr == 0 {
        return;
    }
    // Le pointeur C (UTF-8, NUL-terminé) n'est valide que pendant l'appel.
    let mut buf = Vec::new();
    let mut p = path_ptr as *const u8;
    unsafe {
        while *p != 0 {
            buf.push(*p);
            p = p.add(1);
        }
    }
    if let Ok(s) = String::from_utf8(buf) {
        // SAFETY : appelé depuis le thread UI (filtre d'événements Qt) ;
        // DROPPED_PATH est pris par la pompe (même thread).
        if let Ok(mut d) = DROPPED_PATH.lock() {
            *d = Some(s);
        }
    }
}

/// Applique un fichier (déposé ou choisi via « Ouvrir… ») : remplit les
/// champs, lance la sonde. Thread UI uniquement.
fn apply_file(state: &Rc<AppState>, path: String) {
    if let Some(ptr) = *state.input_edit_ptr.borrow() {
        unsafe {
            let_cxx_string!(c = path.clone());
            ffi::QLineEdit_setText(ptr, &c);
        }
    }
    // Dossier de sortie par défaut : celui du fichier d'origine.
    let parent = Path::new(&path)
        .parent()
        .unwrap_or(Path::new("."))
        .to_string_lossy()
        .to_string();
    if let Some(ptr) = *state.out_dir_edit_ptr.borrow() {
        unsafe {
            let_cxx_string!(c = parent.clone());
            ffi::QLineEdit_setText(ptr, &c);
        }
    }
    *state.out_dir.borrow_mut() = parent;
    *state.input_path.borrow_mut() = path.clone();
    let _ = state.cmd_tx.send(WorkerCmd::OpenFile(path));
    state.set_status("Analyse…");
}

use ffmpeg::{Probe, Segment};

// ============================================================
// Messages worker -> UI
// ============================================================

enum WorkerMsg {
    /// Fichier sonde avec succès.
    Probed(Probe),
    /// Étape de progression : (fraction 0..1, texte).
    Progress(f64, String),
    /// Tâche terminée : (succès, message).
    Done(bool, String),
    /// Erreur (texte). Réservé : le worker signale les échecs via `Done`.
    #[allow(dead_code)]
    Error(String),
}

/// Instant de démarrage d'une tâche ffmpeg (pour elapsed/ETA dans l'UI).
/// Thread UI uniquement (écrit par la pompe, lu par les workers via clone).
#[derive(Clone)]
struct TaskClock {
    start: Instant,
}

impl TaskClock {
    fn now() -> Self {
        TaskClock {
            start: Instant::now(),
        }
    }
    /// Temps écoulé depuis le début de la tâche.
    fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }
}

/// Estime le temps restant à partir de la fraction de durée déjà traitée.
///
/// ffmpeg émet ses rapports à intervalles irréguliers : une dérivée
/// instantanée entre deux rapports fait donc bondir l'ETA. On lisse la
/// vitesse (moyenne exponentielle, constante de temps ~6 s) et on arrondit
/// le résultat affiché, pour un compteur qui ne « saute » plus.
struct EtaTracker {
    prev_frac: f64,
    prev_at: Instant,
    speed: Option<f64>, // fraction de la durée traitée par seconde
}

impl EtaTracker {
    fn new() -> Self {
        Self {
            prev_frac: 0.0,
            prev_at: Instant::now(),
            speed: None,
        }
    }

    /// Met à jour l'estimation ; renvoie l'ETA en secondes (None tant que la
    /// vitesse n'est pas connue).
    fn observe(&mut self, frac: f64) -> Option<f64> {
        let now = Instant::now();
        let dt = now.duration_since(self.prev_at).as_secs_f64();
        self.prev_at = now;
        self.step(frac, dt)
    }

    /// Cœur du calcul, séparé de l'horloge pour être testable.
    fn step(&mut self, frac: f64, dt: f64) -> Option<f64> {
        let df = frac - self.prev_frac;
        if dt >= 0.05 {
            if df > 0.0 {
                let inst = df / dt;
                let tau = 6.0;
                let alpha = 1.0 - (-dt / tau).exp();
                self.speed = Some(match self.speed {
                    Some(s) => s + alpha * (inst - s),
                    None => inst,
                });
            }
            self.prev_frac = frac;
        }
        let speed = self.speed?;
        if speed <= 0.0 || frac <= 0.0 {
            return None;
        }
        Some((1.0 - frac) / speed)
    }
}

/// Arrondit l'ETA affichée : précise quand elle est courte, grossière quand
/// elle est longue — c'est ce qui évite le clignotement du chiffre.
fn quantize_eta(secs: f64) -> f64 {
    if secs < 10.0 {
        secs
    } else if secs < 60.0 {
        (secs / 5.0).round() * 5.0
    } else if secs < 600.0 {
        (secs / 30.0).round() * 30.0
    } else {
        (secs / 60.0).round() * 60.0
    }
}

/// Paramètres d'encodage, construits par l'UI au clic (tout est possessif :
/// le worker n'a jamais accès aux RefCell de l'UI —Send garanti).
#[derive(Clone)]
struct EncodeParams {
    input: String,
    output: String,
    /// Taille cible, convertie en Mo (l'unité choisie est déjà appliquée).
    target_mb: Option<f64>,
    /// Taille cible telle que saisie, pour l'affichage (« 1.5 Go »).
    target_text: String,
    use_target: bool,
    use_res: bool,
    use_fps: bool,
    res_w: Option<u32>,
    res_h: Option<u32>,
    fps: Option<u32>,
    keep_ratio: bool,
    audio_kbps: u32,
    preset: String,
    /// Étiquette du moteur d'encodage (« CPU (libx264) », « VAAPI (…) »…).
    gpu: String,
    /// Passages à conserver (onglet Couper) à n'encoder QUE ceux-ci.
    /// Vide = encoder la vidéo entière.
    segments: Vec<Segment>,
}

/// Paramètres de découpe, idem.
#[derive(Clone)]
struct CutParams {
    input: String,
    output: String,
    segments: Vec<Segment>,
    use_res: bool,
    use_fps: bool,
    res_w: Option<u32>,
    res_h: Option<u32>,
    fps: Option<u32>,
    keep_ratio: bool,
    audio_kbps: u32,
    gpu: String,
}

/// Commandes envoyées au worker (découplage UI/threads — règle 30 :
/// ne jamais spawnner ni toucher l'UI depuis un callback Qt).
enum WorkerCmd {
    OpenFile(String),
    Encode(EncodeParams),
    Cut(CutParams),
    Cancel,
}

// ============================================================
// État de l'application (thread UI uniquement)
// ============================================================

struct AppState {
    // --- Fichier ---
    input_path: RefCell<String>,
    /// Dossier de sortie choisi par l'UI (vide = dossier du fichier source).
    out_dir: RefCell<String>,
    probe: RefCell<Option<Probe>>,
    // --- Options (cases à cocher) ---
    use_target: RefCell<bool>,
    use_res: RefCell<bool>,
    use_fps: RefCell<bool>,
    use_ratio: RefCell<bool>,
    /// Moteur d'encodage choisi (« CPU (libx264) », « VAAPI (…) »…).
    gpu: RefCell<String>,
    /// Case « Découpe » de l'onglet Compresser : n'encoder que les passages
    /// à conserver définis dans l'onglet Couper.
    use_cut: RefCell<bool>,
    /// Dimensions source (pour la hauteur dynamique du ratio).
    src_dims: RefCell<Option<(u32, u32)>>,
    /// Dernière valeur du champ largeur vue par la pompe (détection de changement).
    last_width: RefCell<String>,
    // --- Onglet Couper ---
    cut_segments: RefCell<Vec<Segment>>,
    // --- Lecteur embarqué (thread UI uniquement) ---
    /// Poignée opaque du QMediaPlayer (0 = pas de lecteur).
    player: RefCell<usize>,
    /// Durée du média chargé (ms), mise à jour par la pompe.
    player_dur_ms: RefCell<i64>,
    /// Garde anti-boucle : vrai pendant la mise à jour programmatique du
    /// slider de position (setValue émet valueChanged).
    slider_sync: RefCell<bool>,
    /// Dernier état « en lecture » connu (pour ne retenter le texte du
    /// bouton que quand le state change).
    last_playing: RefCell<bool>,
    /// Barre des segments à conserver (poignée C++ opaque, 0 = absente).
    seg_bar_ptr: RefCell<usize>,
    /// Signature des segments + durée déjà envoyés à la barre (évite les
    /// redessins inutiles à chaque pompage).
    seg_bar_sig: RefCell<String>,
    // --- Partagé avec le worker (Send) ---
    busy: Arc<Mutex<bool>>,
    cancel: Arc<Mutex<bool>>,
    // --- Canaux ---
    tx: Sender<WorkerMsg>,
    rx: Receiver<WorkerMsg>,
    cmd_tx: Sender<WorkerCmd>,
    // --- Wrappers Rust conservés vivants ---
    seg_list_ptr: RefCell<Option<*mut ffi::QListWidget>>,
    // --- Pointeurs C++ (renseignés par build_ui) ---
    status_ptr: RefCell<Option<*mut ffi::QLabel>>,
    progress_ptr: RefCell<Option<*mut ffi::QProgressBar>>,
    input_edit_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    out_dir_edit_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    target_edit_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    /// Unité de la taille cible : « Mo » ou « Go ».
    target_unit_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    res_w_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    res_h_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    fps_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    audio_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    preset_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    /// Menu déroulant des préréglages de résolution (4K, 1080p, …).
    res_preset_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    /// Menu déroulant du moteur d'encodage (CPU/VAAPI/NVENC/QSV).
    gpu_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    /// Case « Forcer la résolution » (cochée programmatiquement par un préréglage).
    cb_res_ptr: RefCell<Option<*mut ffi::QCheckBox>>,
    /// Case « Découpe » de l'onglet Compresser.
    cb_cut_ptr: RefCell<Option<*mut ffi::QCheckBox>>,
    /// Case « Atteindre une taille de fichier cible » (auto-cochée à la saisie).
    cb_target_ptr: RefCell<Option<*mut ffi::QCheckBox>>,
    /// Case « Forcer les images/seconde (FPS) » (auto-cochée à la saisie).
    cb_fps_ptr: RefCell<Option<*mut ffi::QCheckBox>>,
    /// Menu déroulant du format de sortie (« Original », « MP4 »…).
    format_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    /// Dernières valeurs vues par la pompe pour les champs de saisie.
    /// Sert à détecter les SAISIS UTILISATEUR (auto-coche des cases) sans
    /// réagir aux remplissages programmatiques (sonde, préréglages), qui
    /// resynchronisent ces traceurs via `sync_field_trace`.
    last_target_text: RefCell<String>,
    last_res_w_text: RefCell<String>,
    last_res_h_text: RefCell<String>,
    last_fps_text: RefCell<String>,
    start_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    end_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    seek_slider_ptr: RefCell<Option<*mut ffi::QSlider>>,
    time_label_ptr: RefCell<Option<*mut ffi::QLabel>>,
    play_btn_ptr: RefCell<Option<*mut ffi::QPushButton>>,
}

impl AppState {
    fn new(tx: Sender<WorkerMsg>, rx: Receiver<WorkerMsg>, cmd_tx: Sender<WorkerCmd>) -> Rc<AppState> {
        Rc::new(AppState {
            input_path: RefCell::new(String::new()),
            out_dir: RefCell::new(String::new()),
            probe: RefCell::new(None),
            use_target: RefCell::new(false),
            use_res: RefCell::new(false),
            use_fps: RefCell::new(false),
            use_ratio: RefCell::new(true),
            gpu: RefCell::new("CPU (libx264)".to_string()),
            use_cut: RefCell::new(false),
            src_dims: RefCell::new(None),
            last_width: RefCell::new(String::new()),
            cut_segments: RefCell::new(Vec::new()),
            player: RefCell::new(0),
            player_dur_ms: RefCell::new(0),
            slider_sync: RefCell::new(false),
            last_playing: RefCell::new(false),
            seg_bar_ptr: RefCell::new(0),
            seg_bar_sig: RefCell::new(String::new()),
            busy: Arc::new(Mutex::new(false)),
            cancel: Arc::new(Mutex::new(false)),
            tx,
            rx,
            cmd_tx,
            seg_list_ptr: RefCell::new(None),
            status_ptr: RefCell::new(None),
            progress_ptr: RefCell::new(None),
            input_edit_ptr: RefCell::new(None),
            out_dir_edit_ptr: RefCell::new(None),
            target_edit_ptr: RefCell::new(None),
            target_unit_ptr: RefCell::new(None),
            res_w_ptr: RefCell::new(None),
            res_h_ptr: RefCell::new(None),
            fps_ptr: RefCell::new(None),
            audio_ptr: RefCell::new(None),
            preset_ptr: RefCell::new(None),
            res_preset_ptr: RefCell::new(None),
            gpu_ptr: RefCell::new(None),
            cb_res_ptr: RefCell::new(None),
            cb_cut_ptr: RefCell::new(None),
            cb_target_ptr: RefCell::new(None),
            cb_fps_ptr: RefCell::new(None),
            format_ptr: RefCell::new(None),
            last_target_text: RefCell::new(String::new()),
            last_res_w_text: RefCell::new(String::new()),
            last_res_h_text: RefCell::new(String::new()),
            last_fps_text: RefCell::new(String::new()),
            start_ptr: RefCell::new(None),
            end_ptr: RefCell::new(None),
            seek_slider_ptr: RefCell::new(None),
            time_label_ptr: RefCell::new(None),
            play_btn_ptr: RefCell::new(None),
        })
    }

    fn set_status(&self, msg: &str) {
        if let Some(ptr) = *self.status_ptr.borrow() {
            unsafe {
                let_cxx_string!(c = msg);
                ffi::QLabel_setText(ptr, &c);
            }
        }
    }

    fn set_status_owned(&self, msg: String) {
        self.set_status(&msg);
    }

    fn set_progress(&self, frac: f64) {
        if let Some(ptr) = *self.progress_ptr.borrow() {
            let v = (frac.clamp(0.0, 1.0) * 100.0) as i32;
            unsafe {
                ffi::QProgressBar_setValue(ptr, v);
            }
        }
    }

    /// Recharge la liste des passages à conserver (thread UI).
    fn refresh_seg_list(&self) {
        let segs = self.cut_segments.borrow().clone();
        let labels: Vec<String> = segs
            .iter()
            .map(|s| {
                format!(
                    "{} → {}  ({} s)",
                    ffmpeg::format_duration(s.start),
                    ffmpeg::format_duration(s.end),
                    ffmpeg::format_duration(s.duration())
                )
            })
            .collect();
        if let Some(ptr) = *self.seg_list_ptr.borrow() {
            unsafe {
                ffi::QListWidget_clear(ptr);
                for l in &labels {
                    let_cxx_string!(c = l.clone());
                    ffi::QListWidget_addItem(ptr, &c);
                }
            }
        }
        // Sync la case « Découpe » de l'onglet Compresser : activée seulement
        // s'il existe des passages ; décochée si la liste devient vide.
        if let Some(ptr) = *self.cb_cut_ptr.borrow() {
            unsafe {
                ffi::QWidget_setEnabled(ffi::toQWidget_QCheckBox(ptr), !segs.is_empty());
                if segs.is_empty() {
                    ffi::QCheckBox_setChecked(ptr, false);
                }
            }
        }
    }
}

// ============================================================
// Helpers
// ============================================================

/// Formate une quantité saisie : entier si possible, sinon deux décimales
/// (ex. 700 → « 700 », 1.5 → « 1.50 »).
fn format_quantity(v: f64) -> String {
    if (v - v.round()).abs() < 0.001 {
        format!("{:.0}", v)
    } else {
        format!("{:.2}", v)
    }
}

/// Convertit une taille saisie vers l'unité interne (Mo).
/// 1 Go = 1000 Mo, cohérent avec le calcul du débit en octets décimaux.
fn target_to_mb(value: f64, unit: &str) -> f64 {
    if unit == "Go" {
        value * 1000.0
    } else {
        value
    }
}

fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => s.parse::<f64>().ok(),
        2 => {
            let m: f64 = parts[0].parse().ok()?;
            let sec: f64 = parts[1].parse().ok()?;
            Some(m * 60.0 + sec)
        }
        3 => {
            let h: f64 = parts[0].parse().ok()?;
            let m: f64 = parts[1].parse().ok()?;
            let sec: f64 = parts[2].parse().ok()?;
            Some(h * 3600.0 + m * 60.0 + sec)
        }
        _ => None,
    }
}

/// Extensions de conteneur proposées pour la sortie. « Original » n'est pas
/// une extension : c'est l'extension du fichier source. webm impose VP9+Opus
/// (encodage logiciel, cf. build_encode_cmd_with_bitrate).
const OUT_EXTS: [&str; 6] = ["mp4", "mkv", "mov", "avi", "ts", "webm"];

/// Extension du fichier de sortie selon le format choisi dans l'UI.
///
/// « Original » (défaut) : conserve l'extension du fichier source ; si elle
/// est absente ou inconnue (wmv, flv…), repli sur « mp4 ».
/// Sinon, l'extension correspond au format choisi (« MP4 » → « mp4 »).
/// Fonction pure (testable).
fn output_ext_for(format: &str, input: &str) -> String {
    if format == "Original" || format.is_empty() {
        let ext = Path::new(input)
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if OUT_EXTS.contains(&ext.as_str()) {
            ext
        } else {
            "mp4".to_string()
        }
    } else {
        format.to_lowercase()
    }
}

/// Une saisie de champ valide-t-elle le cochage automatique de la case du
/// paramètre ? Taille cible : décimal positif (virgule acceptée comme
/// séparateur). Résolution / FPS : entier positif. Fonction pure (testable).
fn entry_is_valid(text: &str, integer: bool) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return false;
    }
    if integer {
        t.parse::<u32>().map(|v| v > 0).unwrap_or(false)
    } else {
        t.replace(',', ".")
            .parse::<f64>()
            .map(|v| v > 0.0)
            .unwrap_or(false)
    }
}

/// Chemin du fichier de sortie.
///
/// `out_dir` vide (défaut) → dossier du fichier d'origine ; sinon le dossier
/// choisi. Le nom est `<stem>-<suffixe>.<ext>` (ex. `video-compresser.mp4`).
fn output_path_for(input: &str, out_dir: &str, suffix: &str, ext: &str) -> String {
    let p = std::path::Path::new(input);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let dir = if out_dir.trim().is_empty() {
        p.parent().unwrap_or(std::path::Path::new(".")).to_path_buf()
    } else {
        std::path::PathBuf::from(out_dir.trim())
    };
    dir.join(format!("{}-{}.{}", stem, suffix, ext))
        .to_string_lossy()
        .to_string()
}

/// Lit un champ texte via FFI (règle 29 : jamais de wrapper Rust depuis
/// un autre contexte que le thread UI ; ici on est sur le thread UI, mais
/// la lecture FFI est la voie sûre et uniforme).
unsafe fn read_line(ptr_opt: Option<*mut ffi::QLineEdit>) -> String {
    match ptr_opt {
        Some(p) => ffi::QLineEdit_text(p),
        None => String::new(),
    }
}

/// Recalcule la hauteur depuis la largeur quand « Conserver le ratio » est
/// actif : hauteur = largeur × (hauteur source / largeur source), arrondie
/// puis ajustée au pair (requis par h264). No-op si le ratio est désactivé,
/// si les dimensions source sont inconnues ou si la largeur est invalide.
fn update_height_from_width(state: &Rc<AppState>) {
    if !*state.use_ratio.borrow() {
        return;
    }
    let Some((sw, sh)) = *state.src_dims.borrow() else {
        return;
    };
    if sw == 0 {
        return;
    }
    let w_s = unsafe { read_line(*state.res_w_ptr.borrow()) };
    let Ok(w) = w_s.trim().parse::<u32>() else {
        return;
    };
    if w == 0 {
        return;
    }
    let mut h = ((w as f64) * (sh as f64) / (sw as f64)).round() as u32;
    if h % 2 != 0 {
        h += 1;
    }
    if let Some(p) = *state.res_h_ptr.borrow() {
        unsafe {
            let_cxx_string!(c = h.to_string());
            ffi::QLineEdit_setText(p, &c);
        }
        // Écriture programmatique : resynchronise le traceur de la hauteur
        // pour que la pompe ne l'interprète pas comme une saisie utilisateur.
        *state.last_res_h_text.borrow_mut() = h.to_string();
    }
}

/// Resynchronise les traceurs de champs avec leur contenu actuel après un
/// remplissage programmatique (sonde, préréglage) : la pompe ne doit pas
/// interpréter ces écritures comme une saisie utilisateur et cocher les
/// cases à leur place.
fn sync_field_trace(state: &Rc<AppState>) {
    *state.last_target_text.borrow_mut() = unsafe { read_line(*state.target_edit_ptr.borrow()) };
    *state.last_res_w_text.borrow_mut() = unsafe { read_line(*state.res_w_ptr.borrow()) };
    *state.last_res_h_text.borrow_mut() = unsafe { read_line(*state.res_h_ptr.borrow()) };
    *state.last_fps_text.borrow_mut() = unsafe { read_line(*state.fps_ptr.borrow()) };
}

/// Coche automatiquement la case du paramètre quand une valeur valide est
/// saisie dans son champ (taille cible, résolution, FPS).
///
/// Déclenché uniquement au CHANGEMENT de la valeur (comparaison avec la
/// dernière vue par la pompe) : une case décochée manuellement reste décochée
/// tant que le champ n'est pas modifié à nouveau. Les remplissages
/// programmatiques resynchronisent les traceurs via `sync_field_trace` pour
/// ne pas déclencher de coche parasite.
fn auto_check_options(state: &Rc<AppState>) {
    // Taille cible → case « Atteindre une taille de fichier cible ».
    let t = unsafe { read_line(*state.target_edit_ptr.borrow()) };
    if t != *state.last_target_text.borrow() {
        *state.last_target_text.borrow_mut() = t.clone();
        if entry_is_valid(&t, false) {
            if let Some(p) = *state.cb_target_ptr.borrow() {
                unsafe {
                    ffi::QCheckBox_setChecked(p, true);
                }
            }
        }
    }
    // Résolution (largeur ou hauteur) → case « Forcer la résolution ».
    let w = unsafe { read_line(*state.res_w_ptr.borrow()) };
    let h = unsafe { read_line(*state.res_h_ptr.borrow()) };
    let w_changed = w != *state.last_res_w_text.borrow();
    let h_changed = h != *state.last_res_h_text.borrow();
    if (w_changed && entry_is_valid(&w, true)) || (h_changed && entry_is_valid(&h, true)) {
        if let Some(p) = *state.cb_res_ptr.borrow() {
            unsafe {
                ffi::QCheckBox_setChecked(p, true);
            }
        }
    }
    *state.last_res_w_text.borrow_mut() = w;
    *state.last_res_h_text.borrow_mut() = h;
    // FPS → case « Forcer les FPS ».
    let f = unsafe { read_line(*state.fps_ptr.borrow()) };
    if f != *state.last_fps_text.borrow() {
        *state.last_fps_text.borrow_mut() = f.clone();
        if entry_is_valid(&f, true) {
            if let Some(p) = *state.cb_fps_ptr.borrow() {
                unsafe {
                    ffi::QCheckBox_setChecked(p, true);
                }
            }
        }
    }
}

// ============================================================
// Worker : ré-encodage (onglet Compresser)
// ============================================================

fn run_encode(p: EncodeParams, tx: Sender<WorkerMsg>, busy: Arc<Mutex<bool>>, cancel: Arc<Mutex<bool>>) {
    std::thread::spawn(move || {
        *busy.lock().unwrap() = true;
        *cancel.lock().unwrap() = false;
        let _ = tx.send(WorkerMsg::Progress(0.0, "Analyse de la vidéo…".to_string()));

        let probe = match Probe::probe(&p.input) {
            Some(pr) => pr,
            None => {
                *busy.lock().unwrap() = false;
                let _ = tx.send(WorkerMsg::Done(false, "Fichier illisible ou sans piste vidéo.".to_string()));
                return;
            }
        };
        let duration = probe.duration_s;
        if duration <= 0.0 {
            *busy.lock().unwrap() = false;
            let _ = tx.send(WorkerMsg::Done(false, "Durée vidéo invalide.".to_string()));
            return;
        }

        // Découpe demandée : la durée utile est la somme des segments —
        // c'est elle qui sert au calcul du débit cible et à la progression.
        let cutting = !p.segments.is_empty();
        let eff_duration = if cutting {
            p.segments.iter().map(|s| s.duration()).sum::<f64>()
        } else {
            duration
        };
        if eff_duration <= 0.0 {
            *busy.lock().unwrap() = false;
            let _ = tx.send(WorkerMsg::Done(false, "Les passages à conserver ne définissent aucune durée valide.".to_string()));
            return;
        }
        let has_audio = !probe.audio_codec.is_empty();

        // Taille cible : l'audio est réservé en premier. S'il ne tient pas
        // dans le budget (cible petite / durée longue), on le réduit au
        // maximum possible — sinon le débit vidéo tombait à 0, interprété
        // comme « pas de cible » → qualité libre → fichier bien plus gros
        // que la cible (bug « 20 Mo demandés → 199 Mo produits »).
        let mut eff_audio_kbps = p.audio_kbps;
        let video_bitrate = if p.use_target {
            match p.target_mb.filter(|mb| *mb > 0.0) {
                Some(mb) => {
                    let target_bytes = (mb * 1_000_000.0) as u64;
                    if has_audio {
                        eff_audio_kbps =
                            ffmpeg::audio_kbps_for_target(target_bytes, eff_duration, p.audio_kbps);
                        if eff_audio_kbps == 0 {
                            // Inatteignable même au plancher audio.
                            *busy.lock().unwrap() = false;
                            let _ = tx.send(WorkerMsg::Done(
                                false,
                                format!(
                                    "Cible {} inatteignable pour {} : l'audio dépasserait le budget. Augmentez la cible ou réduisez la durée (découpe).",
                                    p.target_text,
                                    ffmpeg::format_duration(eff_duration)
                                ),
                            ));
                            return;
                        }
                    } else {
                        eff_audio_kbps = 0;
                    }
                    ffmpeg::target_video_bitrate(target_bytes, eff_duration, eff_audio_kbps)
                }
                // Case cochée mais champ vide : débit libre, comme avant.
                None => 0,
            }
        } else {
            0
        };

        let opts = ffmpeg::EncodeOptions {
            input: p.input.clone(),
            output: p.output.clone(),
            resolution: if p.use_res { p.res_w.zip(p.res_h) } else { None },
            keep_ratio: p.keep_ratio,
            fps: if p.use_fps { p.fps } else { None },
            audio_kbps: eff_audio_kbps,
            preset: p.preset.clone(),
            gpu: ffmpeg::GpuBackend::from_label(&p.gpu),
        };

        if video_bitrate > 0 {
            let audio_note = if eff_audio_kbps < p.audio_kbps {
                format!(", audio réduit à {} kb/s", eff_audio_kbps)
            } else {
                String::new()
            };
            let _ = tx.send(WorkerMsg::Progress(
                0.0,
                format!(
                    "Débit vidéo calculé : {} (cible {}{})",
                    ffmpeg::format_bitrate(video_bitrate),
                    p.target_text,
                    audio_note
                ),
            ));
        }

        let mut cmd = if cutting {
            ffmpeg::build_cut_encode_cmd_with_bitrate(&opts, video_bitrate, &p.segments, has_audio)
        } else {
            ffmpeg::build_encode_cmd_with_bitrate(&opts, video_bitrate)
        };
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                *busy.lock().unwrap() = false;
                let _ = tx.send(WorkerMsg::Done(false, format!("Impossible de lancer ffmpeg : {}", e)));
                return;
            }
        };

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let clock = TaskClock::now();
            let mut eta_tracker = EtaTracker::new();
            for line in reader.lines() {
                if *cancel.lock().unwrap() {
                    let _ = child.kill();
                    let _ = child.wait();
                    *busy.lock().unwrap() = false;
                    let _ = tx.send(WorkerMsg::Done(false, "Annulé par l'utilisateur.".to_string()));
                    return;
                }
                match line {
                    Ok(l) => {
                        if let Some(v) = l.strip_prefix("out_time_ms=") {
                            if let Ok(us) = v.parse::<f64>() {
                                let frac = (us / 1_000_000.0) / eff_duration;
                                let frac = frac.clamp(0.0, 0.99);
                                let eta = eta_tracker.observe(frac);
                                let label = if cutting { "Découpe + encodage" } else { "Encodage" };
                                let mut status = format!(
                                    "{}… {:.0}% — {} écoulées",
                                    label,
                                    frac * 100.0,
                                    ffmpeg::format_duration(clock.elapsed().as_secs_f64()),
                                );
                                if frac > 0.02 {
                                    if let Some(eta) = eta {
                                        status.push_str(&format!(
                                            ", ~{} restantes",
                                            ffmpeg::format_duration(quantize_eta(eta)),
                                        ));
                                    }
                                }
                                let _ = tx.send(WorkerMsg::Progress(frac, status));
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let status = child.wait();
        *busy.lock().unwrap() = false;
        match status {
            Ok(s) if s.success() => {
                let _ = tx.send(WorkerMsg::Progress(1.0, "Terminé.".to_string()));
                let _ = tx.send(WorkerMsg::Done(true, format!("Fichier créé : {}", p.output)));
            }
            _ => {
                let _ = tx.send(WorkerMsg::Done(false, "Échec de l'encodage (voir le journal ffmpeg).".to_string()));
            }
        }
    });
}

// ============================================================
// Worker : découpe (onglet Couper)
// ============================================================

/// Découpe SANS réencodage (`-c copy`) : renvoie `Some(msg)` quand l'opération
/// a abouti (ou a été annulée — sans repli), `None` quand le mode lossless ne
/// s'applique pas ou a échoué ; l'appelant retombe alors sur le ré-encodage.
///
/// S'applique uniquement quand aucune conversion n'est demandée (pas de
/// résolution ni de FPS imposés) et que les codecs de la source tiennent dans
/// le conteneur de sortie. Segment unique : `-ss/-t` sur l'entrée. Plusieurs
/// segments : un fichier intermédiaire par segment, puis assemblage via le
/// démuxeur concat (`-c copy`) — le concat demuxer avec `inpoint`/`outpoint`
/// étant imprécis (cf. build_cut_filter).
fn try_lossless_cut(
    p: &CutParams,
    tx: &Sender<WorkerMsg>,
    busy: &Arc<Mutex<bool>>,
    cancel: &Arc<Mutex<bool>>,
) -> Option<WorkerMsg> {
    let _ = busy;
    // Aucune conversion demandée → la copie des flux est possible.
    if p.use_res || p.use_fps {
        return None;
    }
    let ext = Path::new(&p.output)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let probe = match Probe::probe(&p.input) {
        Some(pr) => pr,
        None => return None,
    };
    let has_audio = !probe.audio_codec.is_empty();
    // Codecs incompatibles avec le conteneur de sortie (ex. h264 → webm) :
    // pas de `-c copy`, l'appelant ré-encodera.
    if !ffmpeg::video_codec_fits(&probe.video_codec, &ext) {
        return None;
    }
    if has_audio && !ffmpeg::audio_codec_fits(&probe.audio_codec, &ext) {
        return None;
    }
    let segs: Vec<Segment> = {
        let mut v = p.segments.clone();
        v.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
        v.retain(|s| s.duration() > 0.0);
        v
    };
    if segs.is_empty() {
        return None;
    }
    let total: f64 = segs.iter().map(|s| s.duration()).sum();
    if total <= 0.0 {
        return None;
    }

    // Exécution d'un ffmpeg `-c copy` : progression + annulation.
    let run_copy = |args: &[&str], base: f64, span: f64| -> Result<(), String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1"]);
        cmd.args(args);
        let mut child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("Impossible de lancer ffmpeg : {e}"))?;
        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                if *cancel.lock().unwrap() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Annulé par l'utilisateur.".to_string());
                }
                let Ok(l) = line else { break };
                if let Some(v) = l.strip_prefix("out_time_us=") {
                    if let Ok(us) = v.parse::<f64>() {
                        let frac = (us / 1_000_000.0 / total.max(0.001)).clamp(0.0, 0.99);
                        let _ = tx.send(WorkerMsg::Progress(
                            base + span * frac,
                            format!("Découpe sans réencodage… {:.0}%", (base + span * frac) * 100.0),
                        ));
                    }
                }
            }
        }
        match child.wait() {
            Ok(s) if s.success() => Ok(()),
            Ok(_) => Err("Échec de la copie des flux (ffmpeg).".to_string()),
            Err(e) => Err(format!("Impossible de lancer ffmpeg : {e}")),
        }
    };

    let out_s = p.output.clone();
    let in_s = p.input.clone();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let tmp_dir = std::env::temp_dir();

    // Arguments de copie d'un segment : `-ss` avant `-i` (recherche rapide à
    // la keyframe la plus proche), flux vidéo + audio uniquement (les
    // sous-titres/pistes de données cassent certains conteneurs).
    let seg_args = |seg: &Segment, out: &str| -> Vec<String> {
        vec![
            "-ss".to_string(),
            format!("{:.3}", seg.start),
            "-i".to_string(),
            in_s.clone(),
            "-t".to_string(),
            format!("{:.3}", seg.duration()),
            "-map".to_string(),
            "0:v:0".to_string(),
            "-map".to_string(),
            "0:a:0?".to_string(),
            "-c".to_string(),
            "copy".to_string(),
            "-avoid_negative_ts".to_string(),
            "make_zero".to_string(),
            out.to_string(),
        ]
    };

    let result = if segs.len() == 1 {
        let args = seg_args(&segs[0], &out_s);
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        run_copy(&refs, 0.0, 0.9)
    } else {
        // Un fichier intermédiaire par segment, puis assemblage concat.
        let mut tmps: Vec<std::path::PathBuf> = Vec::new();
        let mut ok = true;
        let n = segs.len() as f64;
        for (i, seg) in segs.iter().enumerate() {
            let tmp = tmp_dir.join(format!("evc_lossless_{stamp}_{i}.{ext}"));
            let args = seg_args(seg, &tmp.to_string_lossy());
            let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
            let base = (i as f64) / n * 0.85;
            let span = 0.85 / n;
            if let Err(e) = run_copy(&refs, base, span) {
                tmps.push(tmp);
                // Annulation : remonter sans repli sur le ré-encodage.
                if e.contains("Annulé") {
                    for t in &tmps {
                        let _ = std::fs::remove_file(t);
                    }
                    return Some(WorkerMsg::Done(false, e));
                }
                ok = false;
                break;
            }
            tmps.push(tmp);
        }
        if !ok {
            for t in &tmps {
                let _ = std::fs::remove_file(t);
            }
            return None;
        }
        // Liste du démuxeur concat (chemins absolus, apostrophes échappées).
        let list_path = tmp_dir.join(format!("evc_lossless_{stamp}.txt"));
        let mut list = String::new();
        for t in &tmps {
            list.push_str(&format!("file '{}'\n", t.to_string_lossy().replace('\'', r"'\''")));
        }
        if std::fs::write(&list_path, list).is_err() {
            for t in &tmps {
                let _ = std::fs::remove_file(t);
            }
            return None;
        }
        let args: Vec<String> = vec![
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            list_path.to_string_lossy().to_string(),
            "-c".into(),
            "copy".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            out_s.clone(),
        ];
        let refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let r = run_copy(&refs, 0.85, 0.14);
        for t in &tmps {
            let _ = std::fs::remove_file(t);
        }
        let _ = std::fs::remove_file(&list_path);
        r
    };

    match result {
        Ok(()) => {
            // Vérification : la sortie doit exister et se sonder (un ffmpeg
            // qui « réussit » peut produire un fichier illisible).
            match Probe::probe(&out_s) {
                Some(_) => Some(WorkerMsg::Done(
                    true,
                    format!("Fichier créé : {out_s} (découpe sans réencodage)"),
                )),
                None => {
                    let _ = std::fs::remove_file(&out_s);
                    None
                }
            }
        }
        Err(e) => {
            if e.contains("Annulé") {
                Some(WorkerMsg::Done(false, e))
            } else {
                let _ = std::fs::remove_file(&out_s);
                None
            }
        }
    }
}

fn run_cut(p: CutParams, tx: Sender<WorkerMsg>, busy: Arc<Mutex<bool>>, cancel: Arc<Mutex<bool>>) {
    std::thread::spawn(move || {
        *busy.lock().unwrap() = true;
        *cancel.lock().unwrap() = false;

        if p.segments.is_empty() {
            *busy.lock().unwrap() = false;
            let _ = tx.send(WorkerMsg::Done(false, "Aucun segment à conserver. Ajoutez au moins un passage.".to_string()));
            return;
        }

        // Découpe lossless (sans réencodage) : dès que les codecs de la
        // source tiennent dans le conteneur de sortie et qu'aucune conversion
        // n'est demandée. En cas d'échec, repli sur le ré-encodage ci-dessous.
        if let Some(msg) = try_lossless_cut(&p, &tx, &busy, &cancel) {
            *busy.lock().unwrap() = false;
            let _ = tx.send(msg);
            return;
        }

        // Sonde la source : détermine si elle a une piste audio (nécessaire
        // pour construire le filtre trim/atrim correctement).
        let has_audio = match Probe::probe(&p.input) {
            Some(pr) => !pr.audio_codec.is_empty(),
            None => {
                *busy.lock().unwrap() = false;
                let _ = tx.send(WorkerMsg::Done(false, "Fichier source illisible.".to_string()));
                return;
            }
        };

        let resolution = if p.use_res { p.res_w.zip(p.res_h) } else { None };
        let fps = if p.use_fps { p.fps } else { None };
        let gpu = ffmpeg::GpuBackend::from_label(&p.gpu);
        let cf = ffmpeg::build_cut_filter(&p.segments, has_audio, resolution, p.keep_ratio, fps, gpu);

        let total_dur: f64 = p.segments.iter().map(|s| s.duration()).sum();

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1"]);
        // VAAPI : décodage ET sortie décodeur sur le GPU (avant l'entrée).
        if gpu == ffmpeg::GpuBackend::Vaapi {
            cmd.args(["-hwaccel", "vaapi", "-hwaccel_output_format", "vaapi"]);
        }
        // IMPORTANT : `-i` AVANT `-filter_complex`/`-map`. Placer `-map` avant
        // l'entrée fait parser les options à l'entrée (erreur « Invalid argument »).
        cmd.arg("-i");
        cmd.arg(&p.input);
        cmd.args(["-filter_complex", &cf.filter_complex]);
        cmd.args(["-map", &cf.video_label]);
        if let Some(ref al) = cf.audio_label {
            cmd.args(["-map", al]);
        }
        // Encodeur selon le moteur choisi ; `-preset` n'existe que pour libx264.
        cmd.args(gpu.encoder_args(0));
        if gpu == ffmpeg::GpuBackend::Cpu {
            cmd.args(["-preset", "medium"]);
        }
        if has_audio {
            cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", p.audio_kbps)]);
        }
        cmd.arg(&p.output);
        cmd.stdout(Stdio::piped());
        cmd.stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                *busy.lock().unwrap() = false;
                let _ = tx.send(WorkerMsg::Done(false, format!("Impossible de lancer ffmpeg : {}", e)));
                return;
            }
        };

        if let Some(stdout) = child.stdout.take() {
            let reader = BufReader::new(stdout);
            let clock = TaskClock::now();
            let mut eta_tracker = EtaTracker::new();
            for line in reader.lines() {
                if *cancel.lock().unwrap() {
                    let _ = child.kill();
                    let _ = child.wait();
                    *busy.lock().unwrap() = false;
                    let _ = tx.send(WorkerMsg::Done(false, "Annulé par l'utilisateur.".to_string()));
                    return;
                }
                match line {
                    Ok(l) => {
                        if let Some(v) = l.strip_prefix("out_time_ms=") {
                            if let Ok(us) = v.parse::<f64>() {
                                let frac = (us / 1_000_000.0) / total_dur.max(0.001);
                                let frac = frac.clamp(0.0, 0.99);
                                let eta = eta_tracker.observe(frac);
                                let mut status = format!(
                                    "Découpe… {:.0}% — {} écoulées",
                                    frac * 100.0,
                                    ffmpeg::format_duration(clock.elapsed().as_secs_f64()),
                                );
                                if frac > 0.02 {
                                    if let Some(eta) = eta {
                                        status.push_str(&format!(
                                            ", ~{} restantes",
                                            ffmpeg::format_duration(quantize_eta(eta)),
                                        ));
                                    }
                                }
                                let _ = tx.send(WorkerMsg::Progress(frac, status));
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }

        let status = child.wait();
        *busy.lock().unwrap() = false;
        match status {
            Ok(s) if s.success() => {
                let _ = tx.send(WorkerMsg::Progress(1.0, "Terminé.".to_string()));
                let _ = tx.send(WorkerMsg::Done(true, format!("Fichier créé : {}", p.output)));
            }
            _ => {
                let _ = tx.send(WorkerMsg::Done(false, "Échec de la découpe (voir le journal ffmpeg).".to_string()));
            }
        }
    });
}

// ============================================================
// Construction de l'interface
// ============================================================
//
// NOTE qtrs : un QLayout ne peut pas être « ajouté » à un autre layout
// (pas d'addLayout). Chaque rangée horizontale est donc un Widget conteneur
// dont le HBoxLayout est créé avec `with_parent` (Qt attache automatiquement
// le layout au widget), puis le conteneur est ajouté au VBox du groupe.

fn row_container() -> Widget {
    Widget::new().build()
}

/// Bouton de navigation entre les marqueurs de segments (précédent/suivant)
/// pour l'onglet Couper. L'infobulle passe par la FFI : qtrs n'expose
/// `set_tooltip` que sur `Widget`, pas sur `PushButton`.
fn make_nav_button(state: &Rc<AppState>, label: &str, tip: &str, dir: i32) -> PushButton {
    let st = Rc::downgrade(state);
    let btn = PushButton::new(label)
        .on_clicked(move || {
            let Some(st) = st.upgrade() else { return };
            jump_to_marker(&st, dir);
        })
        .build();
    unsafe {
        let_cxx_string!(c = tip);
        ffi::QWidget_setToolTip(btn.widget_ptr(), &c);
    }
    btn
}

/// Saute le lecteur au marqueur précédent (`dir == -1`) ou suivant
/// (`dir == 1`) — début ou fin d'un segment — en bouclant au-delà des bornes.
/// Les marqueurs viennent des « Passages à conserver » de l'onglet Couper ;
/// tolérance de 50 ms pour ignorer un marqueur déjà atteint.
fn jump_to_marker(state: &Rc<AppState>, dir: i32) {
    let h = *state.player.borrow();
    if h == 0 {
        state.set_status("Lecteur indisponible.");
        return;
    }
    let segs = state.cut_segments.borrow().clone();
    if segs.is_empty() {
        state.set_status("Aucun passage à conserver.");
        return;
    }
    let pos = player_position(h);
    // Tous les marqueurs (début + fin de chaque segment), triés et dédupliqués.
    let mut marks: Vec<(i64, bool)> = Vec::new();
    for s in segs.iter() {
        marks.push(((s.start * 1000.0) as i64, true));
        marks.push(((s.end * 1000.0) as i64, false));
    }
    marks.sort_unstable();
    marks.dedup();
    let target = if dir > 0 {
        marks
            .iter()
            .find(|&&(m, _)| m > pos + 50)
            .copied()
            .or_else(|| marks.first().copied())
    } else {
        marks
            .iter()
            .rev()
            .find(|&&(m, _)| m < pos - 50)
            .copied()
            .or_else(|| marks.last().copied())
    };
    match target {
        Some((ms, is_start)) => {
            player_seek(h, ms);
            let t = ffmpeg::format_duration(ms as f64 / 1000.0);
            state.set_status(&format!(
                "Marqueur {} à {}.",
                if is_start { "de début" } else { "de fin" },
                t
            ));
        }
        None => state.set_status("Aucun marqueur."),
    }
}

fn build_ui(state: Rc<AppState>) -> Widget {
    let mut window = Widget::new()
        .title(format!(
            "Easy Video Compressor {} — ré-encodage & découpe",
            env!("CARGO_PKG_VERSION")
        ))
        .size(900, 700)
        .build();

    let mut root = VBoxLayout::with_parent(&window);
    root.set_spacing(8);

    // --- Rangée fichier ---
    let file_row_w = row_container();
    let mut file_row = HBoxLayout::with_parent(&file_row_w);
    file_row.set_spacing(6);

    let input_label = Label::new("Fichier :").build();
    let input_edit = LineEdit::new("").build();
    let input_edit_ptr = input_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.input_edit_ptr.borrow_mut() = Some(input_edit_ptr);

    let btn_open = PushButton::new("Ouvrir…")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let path = FileDialog::open_file(
                    None,
                    "Choisir une vidéo",
                    "",
                    "Vidéos (*.mp4 *.mkv *.avi *.mov *.webm *.m4v *.ts *.flv *.wmv);;Tous les fichiers (*)",
                );
                let Some(p) = path else { return };
                if let Some(ptr) = *st.input_edit_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = p.clone());
                        ffi::QLineEdit_setText(ptr, &c);
                    }
                }
                *st.input_path.borrow_mut() = p.clone();
                // Dossier de sortie par défaut : celui du fichier d'origine.
                let parent = std::path::Path::new(&p)
                    .parent()
                    .unwrap_or(std::path::Path::new("."))
                    .to_string_lossy()
                    .to_string();
                if let Some(ptr) = *st.out_dir_edit_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = parent.clone());
                        ffi::QLineEdit_setText(ptr, &c);
                    }
                }
                *st.out_dir.borrow_mut() = parent;
                let _ = st.cmd_tx.send(WorkerCmd::OpenFile(p));
                st.set_status("Analyse…");
            }
        })
        .build();

    file_row.add(input_label);
    file_row.add(input_edit);
    file_row.add(btn_open);
    file_row.add_spacer(Spacer::horizontal_expanding());
    root.add(file_row_w);

    // --- Rangée dossier de sortie ---
    let out_row_w = row_container();
    let mut out_row = HBoxLayout::with_parent(&out_row_w);
    out_row.set_spacing(6);
    let out_label = Label::new("Dossier sortie :").build();
    let out_edit = LineEdit::new("").build();
    let out_edit_ptr = out_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.out_dir_edit_ptr.borrow_mut() = Some(out_edit_ptr);
    let btn_out = PushButton::new("Parcourir…")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let start = st.out_dir.borrow().clone();
                let Some(dir) = FileDialog::select_directory(None, "Choisir le dossier de sortie", &start) else { return };
                if let Some(ptr) = *st.out_dir_edit_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = dir.clone());
                        ffi::QLineEdit_setText(ptr, &c);
                    }
                }
                *st.out_dir.borrow_mut() = dir;
                st.set_status("Dossier de sortie mis à jour.");
            }
        })
        .build();
    out_row.add(out_label);
    out_row.add(out_edit);
    out_row.add(btn_out);
    // Format de sortie : « Original » (défaut) conserve l'extension du fichier
    // source ; les autres choix imposent le conteneur (h264+aac compatible).
    let fmt_label = Label::new("Format :").build();
    let fmt_combo = ComboBox::new()
        .items(&["Original", "MP4", "MKV", "MOV", "AVI", "TS", "WebM"])
        .build();
    *state.format_ptr.borrow_mut() = Some(fmt_combo.widget_ptr() as *mut ffi::QComboBox);
    out_row.add(fmt_label);
    out_row.add(fmt_combo);
    out_row.add_spacer(Spacer::horizontal_expanding());
    root.add(out_row_w);

    // --- Onglets ---
    let mut tabs = TabWidget::new().build();

    // ===== Onglet 1 : Compresser =====
    let page1 = Widget::new().build();
    let mut g1 = VBoxLayout::with_parent(&page1);
    g1.set_spacing(8);

    // -- Groupe taille cible --
    let grp_target = GroupBox::new("Taille cible").build();
    let mut gt = VBoxLayout::with_parent(&grp_target);
    gt.set_spacing(4);
    let cb_target = CheckBox::new("Atteindre une taille de fichier cible")
        .on_toggled({
            let st = Rc::downgrade(&state);
            move |checked| {
                if let Some(st) = st.upgrade() {
                    *st.use_target.borrow_mut() = checked;
                }
            }
        })
        .build();
    *state.cb_target_ptr.borrow_mut() = Some(cb_target.widget_ptr() as *mut ffi::QCheckBox);
    let target_row_w = row_container();
    let mut target_row = HBoxLayout::with_parent(&target_row_w);
    target_row.set_spacing(6);
    let target_label = Label::new("Taille cible :").build();
    let target_edit = LineEdit::new("").build();
    let target_unit = ComboBox::new().items(&["Mo", "Go"]).build();
    let target_edit_ptr = target_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.target_edit_ptr.borrow_mut() = Some(target_edit_ptr);
    *state.target_unit_ptr.borrow_mut() = Some(target_unit.widget_ptr() as *mut ffi::QComboBox);
    target_row.add(target_label);
    target_row.add(target_edit);
    target_row.add(target_unit);
    target_row.add_spacer(Spacer::horizontal_expanding());
    gt.add(cb_target);
    gt.add(target_row_w);

    // -- Groupe résolution --
    let grp_res = GroupBox::new("Résolution").build();
    let mut gr = VBoxLayout::with_parent(&grp_res);
    gr.set_spacing(4);
    let cb_res = CheckBox::new("Forcer la résolution")
        .on_toggled({
            let st = Rc::downgrade(&state);
            move |checked| {
                if let Some(st) = st.upgrade() {
                    *st.use_res.borrow_mut() = checked;
                }
            }
        })
        .build();
    *state.cb_res_ptr.borrow_mut() = Some(cb_res.widget_ptr() as *mut ffi::QCheckBox);
    // Préréglages de résolution : la largeur est imposée ; avec le ratio actif,
    // la hauteur est recalculée dynamiquement (pompe), sinon le préréglage
    // remplit aussi la hauteur.
    let preset_res_row_w = row_container();
    let mut preset_res_row = HBoxLayout::with_parent(&preset_res_row_w);
    preset_res_row.set_spacing(6);
    let preset_res_label = Label::new("Préréglage :").build();
    let res_preset_combo = ComboBox::new()
        .items(&[
            "—",
            "4K (3840×2160)",
            "1080p (1920×1080)",
            "720p (1280×720)",
            "480p (854×480)",
        ])
        .on_current_text_changed({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let sel = unsafe {
                    match *st.res_preset_ptr.borrow() {
                        Some(p) => ffi::QComboBox_currentText(p),
                        None => String::new(),
                    }
                };
                let dims: Option<(u32, u32)> = match sel.as_str() {
                    s if s.starts_with("4K") => Some((3840, 2160)),
                    s if s.starts_with("1080p") => Some((1920, 1080)),
                    s if s.starts_with("720p") => Some((1280, 720)),
                    s if s.starts_with("480p") => Some((854, 480)),
                    _ => None,
                };
                let Some((w, h)) = dims else { return };
                unsafe {
                    if let Some(p) = *st.res_w_ptr.borrow() {
                        let_cxx_string!(c = w.to_string());
                        ffi::QLineEdit_setText(p, &c);
                    }
                }
                *st.last_width.borrow_mut() = w.to_string();
                if *st.use_ratio.borrow() {
                    // La hauteur suit la largeur (ratio source).
                    update_height_from_width(&st);
                } else if let Some(p) = *st.res_h_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = h.to_string());
                        ffi::QLineEdit_setText(p, &c);
                    }
                }
                // Un préréglage implique de forcer la résolution.
                if let Some(p) = *st.cb_res_ptr.borrow() {
                    unsafe {
                        ffi::QCheckBox_setChecked(p, true);
                    }
                }
                // Remplissage programmatique : resynchronise les traceurs.
                sync_field_trace(&st);
                st.set_status_owned(format!("Préréglage {}×{} appliqué.", w, h));
            }
        })
        .build();
    *state.res_preset_ptr.borrow_mut() = Some(res_preset_combo.widget_ptr() as *mut ffi::QComboBox);
    preset_res_row.add(preset_res_label);
    preset_res_row.add(res_preset_combo);
    preset_res_row.add_spacer(Spacer::horizontal_expanding());
    let res_row_w = row_container();
    let mut res_row = HBoxLayout::with_parent(&res_row_w);
    res_row.set_spacing(6);
    let res_label = Label::new("Largeur :").build();
    let res_w_edit = LineEdit::new("").build();
    let res_w_ptr = res_w_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.res_w_ptr.borrow_mut() = Some(res_w_ptr);
    let res_label2 = Label::new("Hauteur :").build();
    let res_h_edit = LineEdit::new("").build();
    let res_h_ptr = res_h_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.res_h_ptr.borrow_mut() = Some(res_h_ptr);
    res_row.add(res_label);
    res_row.add(res_w_edit);
    res_row.add(res_label2);
    res_row.add(res_h_edit);
    res_row.add_spacer(Spacer::horizontal_expanding());
    gr.add(cb_res);
    gr.add(preset_res_row_w);
    gr.add(res_row_w);
    // Conserver le ratio : seule la largeur est imposée, la hauteur suit le
    // ratio source (arrondie au pair, mise à jour dynamiquement). Coché par
    // défaut ; le champ hauteur est alors verrouillé.
    let cb_ratio = CheckBox::new("Conserver le ratio d'origine (hauteur déduite)")
        .checked(true)
        .on_toggled({
            let st = Rc::downgrade(&state);
            move |checked| {
                let Some(st) = st.upgrade() else { return };
                *st.use_ratio.borrow_mut() = checked;
                if let Some(p) = *st.res_h_ptr.borrow() {
                    unsafe {
                        ffi::QLineEdit_setReadOnly(p, checked);
                    }
                }
                if checked {
                    update_height_from_width(&st);
                }
            }
        })
        .build();
    gr.add(cb_ratio);
    // Ratio cochée par défaut → hauteur verrouillée dès le départ.
    unsafe {
        ffi::QLineEdit_setReadOnly(res_h_ptr, true);
    }

    // -- Groupe FPS --
    let grp_fps = GroupBox::new("Images/seconde (FPS)").build();
    let mut gf = VBoxLayout::with_parent(&grp_fps);
    gf.set_spacing(4);
    let cb_fps = CheckBox::new("Forcer les FPS")
        .on_toggled({
            let st = Rc::downgrade(&state);
            move |checked| {
                if let Some(st) = st.upgrade() {
                    *st.use_fps.borrow_mut() = checked;
                }
            }
        })
        .build();
    *state.cb_fps_ptr.borrow_mut() = Some(cb_fps.widget_ptr() as *mut ffi::QCheckBox);
    let fps_row_w = row_container();
    let mut fps_row = HBoxLayout::with_parent(&fps_row_w);
    fps_row.set_spacing(6);
    let fps_label = Label::new("FPS :").build();
    let fps_edit = LineEdit::new("").build();
    let fps_ptr = fps_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.fps_ptr.borrow_mut() = Some(fps_ptr);
    fps_row.add(fps_label);
    fps_row.add(fps_edit);
    fps_row.add_spacer(Spacer::horizontal_expanding());
    gf.add(cb_fps);
    gf.add(fps_row_w);

    // -- Groupe découpe (onglet Couper) --
    // Ré-encode en ne conservant QUE les passages à conserver définis dans
    // l'onglet Couper (trim/atrim/concat + encodage, en une seule passe).
    let grp_cut = GroupBox::new("Découpe").build();
    let mut gc = VBoxLayout::with_parent(&grp_cut);
    gc.set_spacing(4);
    let cb_cut = CheckBox::new("Ne ré-encoder que les passages à conserver (définis dans l'onglet Couper)")
        .on_toggled({
            let st = Rc::downgrade(&state);
            move |checked| {
                if let Some(st) = st.upgrade() {
                    *st.use_cut.borrow_mut() = checked;
                }
            }
        })
        .build();
    let cb_cut_ptr = cb_cut.widget_ptr() as *mut ffi::QCheckBox;
    *state.cb_cut_ptr.borrow_mut() = Some(cb_cut_ptr);
    // Désactivée tant qu'aucun passage n'existe (sync par refresh_seg_list).
    unsafe {
        ffi::QWidget_setEnabled(ffi::toQWidget_QCheckBox(cb_cut_ptr), false);
    }
    gc.add(cb_cut);

    // -- Groupe audio & qualité --
    // « && » : Qt interprète « & » comme accélérateur clavier ; échappé, il
    // s'affiche littéralement.
    let grp_audio = GroupBox::new("Audio && qualité").build();
    let mut ga = VBoxLayout::with_parent(&grp_audio);
    ga.set_spacing(4);
    let audio_row_w = row_container();
    let mut audio_row = HBoxLayout::with_parent(&audio_row_w);
    audio_row.set_spacing(6);
    let audio_label = Label::new("Débit audio (kb/s) :").build();
    let audio_edit = LineEdit::new("128").build();
    let audio_ptr = audio_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.audio_ptr.borrow_mut() = Some(audio_ptr);
    let preset_label = Label::new("Préréglage :").build();
    let preset_combo = ComboBox::new()
        .items(&[
            "ultrafast", "superfast", "veryfast", "faster", "fast", "medium", "slow", "slower", "veryslow",
        ])
        .build();
    let preset_ptr = preset_combo.widget_ptr() as *mut ffi::QComboBox;
    *state.preset_ptr.borrow_mut() = Some(preset_ptr);
    // « medium » par défaut (index 5 de la liste).
    preset_combo.set_current_index(5);
    audio_row.add(audio_label);
    audio_row.add(audio_edit);
    audio_row.add(preset_label);
    audio_row.add(preset_combo);
    audio_row.add_spacer(Spacer::horizontal_expanding());
    ga.add(audio_row_w);
    // Rangée moteur d'encodage (GPU).
    let gpu_row_w = row_container();
    let mut gpu_row = HBoxLayout::with_parent(&gpu_row_w);
    gpu_row.set_spacing(6);
    let gpu_label = Label::new("Moteur d'encodage :").build();
    let gpu_combo = ComboBox::new()
        .items(&[
            "CPU (libx264)",
            "VAAPI (AMD/Intel)",
            "NVENC (NVIDIA)",
            "QSV (Intel)",
        ])
        .on_current_text_changed({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let sel = unsafe {
                    match *st.gpu_ptr.borrow() {
                        Some(p) => ffi::QComboBox_currentText(p),
                        None => "CPU (libx264)".to_string(),
                    }
                };
                *st.gpu.borrow_mut() = sel;
            }
        })
        .build();
    *state.gpu_ptr.borrow_mut() = Some(gpu_combo.widget_ptr() as *mut ffi::QComboBox);
    gpu_row.add(gpu_label);
    gpu_row.add(gpu_combo);
    gpu_row.add_spacer(Spacer::horizontal_expanding());
    ga.add(gpu_row_w);

    // -- Boutons d'action --
    let action_row_w = row_container();
    let mut action_row = HBoxLayout::with_parent(&action_row_w);
    action_row.set_spacing(8);
    let btn_encode = PushButton::new("▶ Ré-encoder")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                if *st.busy.lock().unwrap() {
                    st.set_status("Une opération est déjà en cours.");
                    return;
                }
                if st.input_path.borrow().is_empty() {
                    st.set_status("Ouvrez d'abord une vidéo.");
                    return;
                }
                // Découpe : n'inclure que les passages à conserver de
                // l'onglet Couper (case « Découpe » cochée) ?
                let segments = if *st.use_cut.borrow() {
                    let segs = st.cut_segments.borrow().clone();
                    if segs.is_empty() {
                        st.set_status("Aucun passage à conserver : ajoutez-en dans l'onglet Couper, ou décochez « Découpe ».");
                        return;
                    }
                    let mut segs = segs;
                    segs.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
                    segs
                } else {
                    Vec::new()
                };
                // Lit les champs via FFI (règle 29).
                let (target_s, res_w_s, res_h_s, fps_s, audio_s, preset_s, out_dir_s) = unsafe {
                    (
                        read_line(*st.target_edit_ptr.borrow()),
                        read_line(*st.res_w_ptr.borrow()),
                        read_line(*st.res_h_ptr.borrow()),
                        read_line(*st.fps_ptr.borrow()),
                        read_line(*st.audio_ptr.borrow()),
                        match *st.preset_ptr.borrow() {
                            Some(p) => ffi::QComboBox_currentText(p),
                            None => "medium".to_string(),
                        },
                        read_line(*st.out_dir_edit_ptr.borrow()),
                    )
                };
                let input = st.input_path.borrow().clone();
                // Format de sortie : « Original » (défaut) → extension de la
                // source ; sinon le conteneur choisi (MP4, MKV…).
                let fmt = unsafe {
                    match *st.format_ptr.borrow() {
                        Some(p) => ffi::QComboBox_currentText(p),
                        None => "Original".to_string(),
                    }
                };
                let out_ext = output_ext_for(&fmt, &input);
                let unit = unsafe {
                    match *st.target_unit_ptr.borrow() {
                        Some(p) => ffi::QComboBox_currentText(p),
                        None => "Mo".to_string(),
                    }
                };
                // 1 Go = 1000 Mo (le débit cible se calcule en octets décimaux).
                let value: Option<f64> = target_s.trim().replace(',', ".").parse().ok();
                let target_mb = value.map(|v| target_to_mb(v, &unit));
                let target_text = match value {
                    Some(v) => format!("{} {}", format_quantity(v), unit),
                    None => String::new(),
                };
                let p = EncodeParams {
                    output: output_path_for(&input, &out_dir_s, "compresser", &out_ext),
                    input,
                    target_mb,
                    target_text,
                    use_target: *st.use_target.borrow(),
                    use_res: *st.use_res.borrow(),
                    use_fps: *st.use_fps.borrow(),
                    res_w: res_w_s.trim().parse().ok(),
                    res_h: res_h_s.trim().parse().ok(),
                    fps: fps_s.trim().parse().ok(),
                    keep_ratio: *st.use_ratio.borrow(),
                    audio_kbps: audio_s.trim().parse().unwrap_or(128),
                    preset: preset_s,
                    gpu: st.gpu.borrow().clone(),
                    segments,
                };
                let _ = st.cmd_tx.send(WorkerCmd::Encode(p));
                st.set_progress(0.0);
                st.set_status("Démarrage de l'encodage…");
            }
        })
        .build();
    let btn_cancel = PushButton::new("■ Annuler")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                if let Some(st) = st.upgrade() {
                    let _ = st.cmd_tx.send(WorkerCmd::Cancel);
                    st.set_status("Annulation demandée…");
                }
            }
        })
        .build();
    action_row.add(btn_encode);
    action_row.add(btn_cancel);
    action_row.add_spacer(Spacer::horizontal_expanding());

    g1.add(grp_target);
    g1.add(grp_res);
    g1.add(grp_fps);
    g1.add(grp_cut);
    g1.add(grp_audio);
    g1.add(action_row_w);
    g1.add_spacer(Spacer::vertical_expanding());

    // ===== Onglet 2 : Couper =====
    let page2 = Widget::new().build();
    let mut g2 = VBoxLayout::with_parent(&page2);
    g2.set_spacing(8);

    // -- Lecteur vidéo embarqué --
    let player_grp = GroupBox::new("Lecteur vidéo").build();
    let mut gp = VBoxLayout::with_parent(&player_grp);
    gp.set_spacing(4);

    // Zone vidéo : un QVideoWidget créé via le bridge cxx, embarqué dans un
    // widget conteneur qtrs (qtrs n'expose pas Qt Multimedia).
    let video_container = Widget::new().build();
    let vw_ptr = video_widget_create();
    embed_video_widget(video_container.widget_ptr() as usize, vw_ptr);
    *state.player.borrow_mut() = player_create(vw_ptr);

    gp.add(video_container);

    // Barre des segments à conserver : bandeau vert au-dessus du slider de
    // position (widget C++ via le bridge — qtrs ne sait pas dessiner).
    let seg_bar_w = Widget::new().build();
    let seg_bar = segment_bar_create(seg_bar_w.widget_ptr() as usize);
    *state.seg_bar_ptr.borrow_mut() = seg_bar;
    gp.add(seg_bar_w);

    // Rangée de contrôles : lecture/pause, stop, slider de position, temps.
    let ctrl_row_w = row_container();
    let mut ctrl_row = HBoxLayout::with_parent(&ctrl_row_w);
    ctrl_row.set_spacing(6);
    let btn_play = PushButton::new("▶ Lecture")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let h = *st.player.borrow();
                if h == 0 {
                    st.set_status("Lecteur indisponible.");
                    return;
                }
                if player_is_playing(h) == 1 {
                    player_pause(h);
                } else {
                    player_play(h);
                }
            }
        })
        .build();
    let play_btn_ptr = btn_play.widget_ptr() as *mut ffi::QPushButton;
    *state.play_btn_ptr.borrow_mut() = Some(play_btn_ptr);
    let btn_stop = PushButton::new("⏹ Stop")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let h = *st.player.borrow();
                if h == 0 {
                    return;
                }
                player_stop(h);
                player_seek(h, 0);
            }
        })
        .build();
    // Slider de position 0..1000 (millièmes de la durée). Le glisser émet
    // valueChanged ; la pompe met aussi la valeur à jour programmatiquement
    // (garde `slider_sync` pour ne pas reboucler sur un seek).
    let seek_slider = Slider::horizontal()
        .range(0, 1000)
        .on_value_changed({
            let st = Rc::downgrade(&state);
            move |v| {
                let Some(st) = st.upgrade() else { return };
                if *st.slider_sync.borrow() {
                    return;
                }
                let h = *st.player.borrow();
                let dur = *st.player_dur_ms.borrow();
                if h == 0 || dur <= 0 {
                    return;
                }
                player_seek(h, (v as i64) * dur / 1000);
            }
        })
        .build();
    let seek_ptr = seek_slider.widget_ptr() as *mut ffi::QSlider;
    *state.seek_slider_ptr.borrow_mut() = Some(seek_ptr);
    let time_label = Label::new("00:00 / 00:00").build();
    let time_label_ptr = time_label.widget_ptr() as *mut ffi::QLabel;
    *state.time_label_ptr.borrow_mut() = Some(time_label_ptr);
    ctrl_row.add(btn_play);
    ctrl_row.add(btn_stop);
    ctrl_row.add(seek_slider);
    ctrl_row.add(time_label);
    // Barre de position responsive : elle absorbe l'espace disponible
    // (SizePolicy::Expanding = 7 : Grow|Shrink|Expand en Qt6) et pousse
    // l'affichage du temps à droite (plus de spacer en fin de rangée).
    unsafe {
        ffi::QWidget_setSizePolicy(seek_ptr as *mut ffi::QWidget, 7, 5);
    }
    gp.add(ctrl_row_w);

    // Navigation entre marqueurs : saut au point précédent/suivant (début
    // ou fin d'un segment), avec bouclage. Le volume est placé à côté de
    // ces 2 boutons, raccourci à 30 % de sa largeur naturelle (378 px → 113 px).
    let nav_row_w = row_container();
    let mut nav_row = HBoxLayout::with_parent(&nav_row_w);
    nav_row.set_spacing(6);
    let nb0 = make_nav_button(
        &state,
        "⏮ Précédent",
        "Aller au marqueur précédent (début ou fin de segment)",
        -1,
    );
    nav_row.add(nb0);
    let nb1 = make_nav_button(&state, "Suivant ⏭", "Aller au marqueur suivant (début ou fin de segment)", 1);
    nav_row.add(nb1);
    let vol_label = Label::new("Volume :").build();
    let vol_slider = Slider::horizontal()
        .range(0, 100)
        .on_value_changed({
            let st = Rc::downgrade(&state);
            move |v| {
                let Some(st) = st.upgrade() else { return };
                let h = *st.player.borrow();
                if h != 0 {
                    player_set_volume(h, v as f64 / 100.0);
                }
            }
        })
        .build();
    vol_slider.set_value(100);
    unsafe {
        ffi::QWidget_setFixedWidth(vol_slider.widget_ptr() as *mut ffi::QWidget, 113);
    }
    nav_row.add(vol_label);
    nav_row.add(vol_slider);
    nav_row.add_spacer(Spacer::horizontal_expanding());
    gp.add(nav_row_w);

    // -- Passages à conserver --
    let sel_grp = GroupBox::new("Passages à conserver").build();
    let mut gs = VBoxLayout::with_parent(&sel_grp);
    gs.set_spacing(4);
    let mark_row_w = row_container();
    let mut mark_row = HBoxLayout::with_parent(&mark_row_w);
    mark_row.set_spacing(6);
    let start_label = Label::new("Début (ss) :").build();
    let start_edit = LineEdit::new("").build();
    let start_ptr = start_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.start_ptr.borrow_mut() = Some(start_ptr);
    let end_label = Label::new("Fin (ss) :").build();
    let end_edit = LineEdit::new("").build();
    let end_ptr = end_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.end_ptr.borrow_mut() = Some(end_ptr);
    // Boutons « marquer » : remplissent les champs avec la position courante
    // du lecteur vidéo (pratique pour bornir une scène en écoutant).
    let btn_mark_start = PushButton::new("⏱ Début")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let h = *st.player.borrow();
                if h == 0 {
                    st.set_status("Lecteur indisponible.");
                    return;
                }
                let pos = format!("{:.1}", player_position(h) as f64 / 1000.0);
                if let Some(ptr) = *st.start_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = pos);
                        ffi::QLineEdit_setText(ptr, &c);
                    }
                };
            }
        })
        .build();
    let btn_mark_end = PushButton::new("⏱ Fin")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let h = *st.player.borrow();
                if h == 0 {
                    st.set_status("Lecteur indisponible.");
                    return;
                }
                let pos = format!("{:.1}", player_position(h) as f64 / 1000.0);
                if let Some(ptr) = *st.end_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = pos);
                        ffi::QLineEdit_setText(ptr, &c);
                    }
                };
            }
        })
        .build();
    let btn_add = PushButton::new("+ Ajouter le passage")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let (s, e) = unsafe {
                    (read_line(*st.start_ptr.borrow()), read_line(*st.end_ptr.borrow()))
                };
                match (parse_time(&s), parse_time(&e)) {
                    (Some(start), Some(end)) if end > start => {
                        st.cut_segments.borrow_mut().push(Segment { start, end });
                        st.refresh_seg_list();
                        st.set_status_owned(format!("Passage ajouté : {} → {} s", start, end));
                    }
                    _ => {
                        st.set_status("Bornes invalides. Utilisez ss:ss ou des secondes.");
                    }
                }
            }
        })
        .build();
    mark_row.add(start_label);
    mark_row.add(start_edit);
    mark_row.add(end_label);
    mark_row.add(end_edit);
    mark_row.add(btn_mark_start);
    mark_row.add(btn_mark_end);
    mark_row.add(btn_add);
    mark_row.add_spacer(Spacer::horizontal_expanding());

    let seg_list = ListWidget::new().build();
    let seg_list_ptr = seg_list.widget_ptr() as *mut ffi::QListWidget;
    *state.seg_list_ptr.borrow_mut() = Some(seg_list_ptr);
    let btn_del = PushButton::new("− Supprimer le sélectionné")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let row = unsafe {
                    match *st.seg_list_ptr.borrow() {
                        Some(p) => ffi::QListWidget_currentRow(p),
                        None => -1,
                    }
                };
                if row >= 0 {
                    st.cut_segments.borrow_mut().remove(row as usize);
                    st.refresh_seg_list();
                    st.set_status("Passage supprimé.");
                }
            }
        })
        .build();
    let list_row_w = row_container();
    let mut list_row = HBoxLayout::with_parent(&list_row_w);
    list_row.set_spacing(6);
    list_row.add(btn_del);
    list_row.add_spacer(Spacer::horizontal_expanding());

    gs.add(mark_row_w);
    gs.add(seg_list);
    gs.add(list_row_w);

    // -- Boutons découpe --
    let cut_action_row_w = row_container();
    let mut cut_action_row = HBoxLayout::with_parent(&cut_action_row_w);
    cut_action_row.set_spacing(8);
    let btn_cut = PushButton::new("✂ Découper (lossless)")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                if *st.busy.lock().unwrap() {
                    st.set_status("Une opération est déjà en cours.");
                    return;
                }
                if st.input_path.borrow().is_empty() {
                    st.set_status("Ouvrez d'abord une vidéo.");
                    return;
                }
                if st.cut_segments.borrow().is_empty() {
                    st.set_status("Ajoutez au moins un passage à conserver.");
                    return;
                }
                let mut segs = st.cut_segments.borrow().clone();
                segs.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
                let (res_w_s, res_h_s, fps_s, audio_s, out_dir_s) = unsafe {
                    (
                        read_line(*st.res_w_ptr.borrow()),
                        read_line(*st.res_h_ptr.borrow()),
                        read_line(*st.fps_ptr.borrow()),
                        read_line(*st.audio_ptr.borrow()),
                        read_line(*st.out_dir_edit_ptr.borrow()),
                    )
                };
                let input = st.input_path.borrow().clone();
                // Format de sortie : « Original » (défaut) → extension de la
                // source ; sinon le conteneur choisi (MP4, MKV…).
                let fmt = unsafe {
                    match *st.format_ptr.borrow() {
                        Some(p) => ffi::QComboBox_currentText(p),
                        None => "Original".to_string(),
                    }
                };
                let out_ext = output_ext_for(&fmt, &input);
                let p = CutParams {
                    output: output_path_for(&input, &out_dir_s, "decoupe", &out_ext),
                    input,
                    segments: segs,
                    use_res: *st.use_res.borrow(),
                    use_fps: *st.use_fps.borrow(),
                    res_w: res_w_s.trim().parse().ok(),
                    res_h: res_h_s.trim().parse().ok(),
                    fps: fps_s.trim().parse().ok(),
                    keep_ratio: *st.use_ratio.borrow(),
                    audio_kbps: audio_s.trim().parse().unwrap_or(128),
                    gpu: st.gpu.borrow().clone(),
                };
                let _ = st.cmd_tx.send(WorkerCmd::Cut(p));
                st.set_progress(0.0);
                st.set_status("Démarrage de la découpe…");
            }
        })
        .build();
    let btn_cancel2 = PushButton::new("■ Annuler")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                if let Some(st) = st.upgrade() {
                    let _ = st.cmd_tx.send(WorkerCmd::Cancel);
                    st.set_status("Annulation demandée…");
                }
            }
        })
        .build();
    cut_action_row.add(btn_cut);
    cut_action_row.add(btn_cancel2);
    cut_action_row.add_spacer(Spacer::horizontal_expanding());

    g2.add(player_grp);
    g2.add(sel_grp);
    g2.add(cut_action_row_w);
    g2.add_spacer(Spacer::vertical_expanding());

    tabs.add_tab(Box::new(page1), "Compresser");
    tabs.add_tab(Box::new(page2), "Couper");

    // --- Barre de progression + statut ---
    let progress = ProgressBar::new().range(0, 100).build();
    let progress_ptr = progress.widget_ptr() as *mut ffi::QProgressBar;
    *state.progress_ptr.borrow_mut() = Some(progress_ptr);
    let status = Label::new("Prêt.").build();
    let status_ptr = status.widget_ptr() as *mut ffi::QLabel;
    *state.status_ptr.borrow_mut() = Some(status_ptr);

    root.add(tabs);
    root.add(progress);
    root.add(status);

    // -- Fuite volontaire des layouts --
    // Chaque layout a été créé avec `with_parent` : Qt (le widget) en est
    // déjà propriétaire. Le Drop de qtrs ferait `delete` sur ces layouts
    // (double propriété → pointeur pendant dans le widget). On forget les
    // wrappers Rust : Qt récupérera tout à la destruction des widgets.
    std::mem::forget(root);
    std::mem::forget(file_row);
    std::mem::forget(out_row);
    std::mem::forget(target_row);
    std::mem::forget(preset_res_row);
    std::mem::forget(res_row);
    std::mem::forget(fps_row);
    std::mem::forget(audio_row);
    std::mem::forget(gpu_row);
    std::mem::forget(action_row);
    std::mem::forget(ctrl_row);
    std::mem::forget(nav_row);
    std::mem::forget(mark_row);
    std::mem::forget(list_row);
    std::mem::forget(cut_action_row);
    std::mem::forget(g1);
    std::mem::forget(gt);
    std::mem::forget(gr);
    std::mem::forget(gf);
    std::mem::forget(gc);
    std::mem::forget(ga);
    std::mem::forget(gp);
    std::mem::forget(gs);
    std::mem::forget(g2);

    window.set_has_parent();
    window
}

// ============================================================
// Pompe : lit le canal worker et met à jour l'UI (thread UI)
// ============================================================

fn pump(state: &Rc<AppState>) {
    // -- Glisser-déposer : un fichier a-t-il été déposé ? --
    let dropped = DROPPED_PATH.lock().ok().and_then(|mut d| d.take());
    if let Some(path) = dropped {
        apply_file(state, path);
    }

    // -- Polling du lecteur : position, durée, bouton lecture/pause --
    let player_h = *state.player.borrow();
    if player_h != 0 {
        let dur = player_duration(player_h);
        *state.player_dur_ms.borrow_mut() = dur;
        if dur > 0 {
            let pos = player_position(player_h);
            if let Some(ptr) = *state.time_label_ptr.borrow() {
                unsafe {
                    let_cxx_string!(c = format!(
                        "{} / {}",
                        ffmpeg::format_duration(pos as f64 / 1000.0),
                        ffmpeg::format_duration(dur as f64 / 1000.0)
                    ));
                    ffi::QLabel_setText(ptr, &c);
                }
            }
            if let Some(ptr) = *state.seek_slider_ptr.borrow() {
                *state.slider_sync.borrow_mut() = true;
                unsafe { ffi::QSlider_setValue(ptr, (pos * 1000 / dur) as i32); }
                *state.slider_sync.borrow_mut() = false;
            }
            // Barre des segments à conserver : segments + durée (redessin
            // seulement si changement) + marqueur de position de lecture.
            let bar = *state.seg_bar_ptr.borrow();
            if bar != 0 {
                let sig = {
                    let segs = state.cut_segments.borrow();
                    let mut s = format!("{dur}|{}", segs.len());
                    for seg in segs.iter() {
                        s.push_str(&format!("|{:.1}|{:.1}", seg.start, seg.end));
                    }
                    s
                };
                if sig != *state.seg_bar_sig.borrow() {
                    let bounds: Vec<f64> = state
                        .cut_segments
                        .borrow()
                        .iter()
                        .flat_map(|s| [s.start * 1000.0, s.end * 1000.0])
                        .collect();
                    segment_bar_set(bar, &bounds, dur as f64);
                    *state.seg_bar_sig.borrow_mut() = sig;
                }
                segment_bar_set_position(bar, pos as f64);
            }
        }
        let playing = player_is_playing(player_h) == 1;
        if playing != *state.last_playing.borrow() {
            *state.last_playing.borrow_mut() = playing;
            if let Some(ptr) = *state.play_btn_ptr.borrow() {
                unsafe {
                    let_cxx_string!(c = if playing { "⏸ Pause".to_string() } else { "▶ Lecture".to_string() });
                    ffi::QPushButton_setText(ptr, &c);
                }
            }
        }
    }

    loop {
        match state.rx.try_recv() {
            Ok(WorkerMsg::Probed(probe)) => {
                *state.probe.borrow_mut() = Some(probe.clone());
                // Mémorise les dimensions source : la hauteur dynamique
                // (ratio conservé) se recalcule depuis la largeur.
                *state.src_dims.borrow_mut() = Some((probe.width, probe.height));
                *state.last_width.borrow_mut() = probe.width.to_string();
                let w = probe.width.to_string();
                let h = probe.height.to_string();
                let fps = probe.fps.round() as u32;
                unsafe {
                    if let Some(p) = *state.res_w_ptr.borrow() {
                        let_cxx_string!(c = w);
                        ffi::QLineEdit_setText(p, &c);
                    }
                    if let Some(p) = *state.res_h_ptr.borrow() {
                        let_cxx_string!(c = h);
                        ffi::QLineEdit_setText(p, &c);
                    }
                    if let Some(p) = *state.fps_ptr.borrow() {
                        let_cxx_string!(c = fps.to_string());
                        ffi::QLineEdit_setText(p, &c);
                    }
                }
                // Remplissage programmatique (dimensions/FPS source) :
                // resynchronise les traceurs pour ne pas cocher les cases
                // « Forcer la résolution / les FPS » à l'ouverture du fichier.
                sync_field_trace(state);
                state.set_status_owned(format!(
                    "Vidéo : {}×{} — {} FPS — {} — {}",
                    probe.width,
                    probe.height,
                    fps,
                    ffmpeg::format_duration(probe.duration_s),
                    ffmpeg::format_size(probe.size_bytes)
                ));
                // Charge la vidéo dans le lecteur embarqué.
                let input = state.input_path.borrow().clone();
                let player_h = *state.player.borrow();
                if player_h != 0 && !input.is_empty() {
                    player_open(player_h, input);
                    *state.player_dur_ms.borrow_mut() = 0;
                }
            }
            Ok(WorkerMsg::Progress(frac, text)) => {
                state.set_progress(frac);
                state.set_status(&text);
            }
            Ok(WorkerMsg::Done(ok, msg)) => {
                state.set_progress(if ok { 1.0 } else { 0.0 });
                state.set_status(&msg);
            }
            Ok(WorkerMsg::Error(e)) => {
                state.set_status_owned(format!("Erreur : {}", e));
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }

    // Auto-coche des cases « taille cible / résolution / FPS » quand une
    // valeur valide vient d'être saisie (polling, comme la hauteur dynamique).
    // Déclenché au changement seulement : une case décochée manuellement
    // reste décochée tant que le champ ne change pas.
    auto_check_options(state);

    // Hauteur dynamique : quand « Conserver le ratio » est actif, la hauteur
    // suit la largeur saisie (qtrs n'expose pas de signal textChanged sur
    // QLineEdit → polling de la pompe, 200 ms).
    if *state.use_ratio.borrow() {
        let w_s = unsafe { read_line(*state.res_w_ptr.borrow()) };
        if w_s != *state.last_width.borrow() {
            update_height_from_width(state);
        }
    }
}

// ============================================================
// Main
// ============================================================

// ─────────────────────────────────────────────────────────────────────────────
// Icône
// ─────────────────────────────────────────────────────────────────────────────

/// Chemin de l'icône de l'application (fenêtre + barre des tâches) :
/// icône hicolor installée, puis repli à côté du binaire / dans le CWD
/// (build de développement).
fn resolve_icon() -> Option<String> {
    let mut cands: Vec<String> = Vec::new();
    for size in ["128x128", "48x48", "24x24"] {
        cands.push(format!(
            "/usr/share/icons/hicolor/{size}/apps/easy-video-compressor.png"
        ));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            cands.push(dir.join("easy-video-compressor-128.png").to_string_lossy().to_string());
            if let Some(up2) = dir.parent().and_then(|p| p.parent()) {
                cands.push(
                    up2.join("assets/easy-video-compressor-128.png")
                        .to_string_lossy()
                        .to_string(),
                );
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        cands.push(cwd.join("assets/easy-video-compressor-128.png").to_string_lossy().to_string());
        cands.push(cwd.join("easy-video-compressor-128.png").to_string_lossy().to_string());
    }
    cands.into_iter().find(|p| Path::new(p).exists())
}

fn main() {
    // Mode CLI --selftest (pas de Qt) pour valider le moteur ffmpeg.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        selftest();
        return;
    }

    // Règle 0 : Application::new() AVANT tout widget.
    let app = Application::new();
    if let Some(icon) = resolve_icon() {
        app.set_icon(&icon);
    }

    let (tx, rx) = channel::<WorkerMsg>();
    let (cmd_tx, cmd_rx) = channel::<WorkerCmd>();
    let state = AppState::new(tx, rx, cmd_tx);

    // --- Guard de fermeture : avertissement si une tâche ffmpeg tourne ---
    // Le filtre C++ (EvcCloseGuard) appelle des pointeurs de fonction SANS
    // argument. On les implemente avec des `static mut` (une seule instance
    // d'application par processus ; les callbacks ne tournent que depuis le
    // thread UI — Qt l'impose — donc pas de concurrence ici). Les Arc sont
    // conservés dans `state` et dans les statiques.
    unsafe { init_guard(state.busy.clone(), state.cancel.clone()) };
    install_close_guard(
        guard_busy as *const () as usize,
        guard_cancel as *const () as usize,
    );

    // Worker de commandes : reçoit les ordres de l'UI, lance les threads
    // ffmpeg. Ne capture que des types Send (Sender, Arc<Mutex>) — jamais
    // de Rc ni de RefCell (règle 30).
    {
        let tx = state.tx.clone();
        let busy = state.busy.clone();
        let cancel = state.cancel.clone();
        std::thread::spawn(move || {
            for cmd in cmd_rx {
                match cmd {
                    WorkerCmd::OpenFile(path) => {
                        let tx = tx.clone();
                        std::thread::spawn(move || {
                            match Probe::probe(&path) {
                                Some(probe) => {
                                    let _ = tx.send(WorkerMsg::Probed(probe));
                                }
                                None => {
                                    let _ = tx.send(WorkerMsg::Done(
                                        false,
                                        "Fichier illisible ou sans piste vidéo.".to_string(),
                                    ));
                                }
                            }
                        });
                    }
                    WorkerCmd::Encode(p) => run_encode(p, tx.clone(), busy.clone(), cancel.clone()),
                    WorkerCmd::Cut(p) => run_cut(p, tx.clone(), busy.clone(), cancel.clone()),
                    WorkerCmd::Cancel => {
                        *cancel.lock().unwrap() = true;
                    }
                }
            }
        });
    }

    let window = build_ui(state.clone());
    window.show();

    // Filtre glisser-déposer sur la fenêtre principale (callback → pompe UI).
    install_drop_filter(window.widget_ptr() as usize, drop_cb as *const () as usize);

    // Hook smoke test : EVC_SMOKE_MS=<ms> → sortie propre après ce délai.
    if let Ok(ms) = std::env::var("EVC_SMOKE_MS") {
        if let Ok(ms) = ms.parse::<i32>() {
            Timer::single_shot(ms, || std::process::exit(0));
        }
    }

    // Pompe UI (200 ms) — doit vivre pendant app.exec() (règle 4).
    let pump_state = state.clone();
    let _pump_timer = Timer::new(200)
        .on_timeout(move || {
            pump(&pump_state);
        })
        .build();

    app.exec();
}

// ============================================================
// Selftest CLI (valide le moteur sans GUI)
// ============================================================

fn selftest() {
    println!("EVC_SELFTEST=1");
    let (ff, fp) = ffmpeg::tools_available();
    println!("FFMPEG={}", ff);
    println!("FFPROBE={}", fp);
    if !ff || !fp {
        println!("SELFTEST=ECHEC (ffmpeg/ffprobe introuvables)");
        std::process::exit(1);
    }
    let bps = ffmpeg::target_video_bitrate(10_000_000, 10.0, 128);
    println!("TARGET_BITRATE_10MO_10S={}", bps);
    let list = ffmpeg::build_concat_list(&[Segment { start: 1.0, end: 4.0 }], "x.mp4");
    println!("CONCAT_LIST_OK={}", list.contains("inpoint 1.000"));
    // Découpe + encodage en une passe (onglet Compresser, case « Découpe »).
    let opts = ffmpeg::EncodeOptions {
        input: "in.mp4".into(),
        output: "out.mp4".into(),
        resolution: None,
        keep_ratio: true,
        fps: None,
        audio_kbps: 128,
        preset: "medium".into(),
        gpu: ffmpeg::GpuBackend::Cpu,
    };
    let cmd = ffmpeg::build_cut_encode_cmd_with_bitrate(&opts, 1_000_000, &[Segment { start: 1.0, end: 4.0 }], true);
    let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
    let j = args.join(" ");
    println!(
        "CUT_ENCODE_OK={}",
        j.contains("trim=start=1.000")
            && j.contains("atrim=start=1.000")
            && args.windows(2).any(|w| w == ["-b:v", "1000k"])
    );
    println!("SELFTEST=OK");
}

#[cfg(test)]
mod eta_tests {
    use super::*;

    /// Rapports ffmpeg en rafale puis en trou : la dérivée instantanée
    /// explosait, le lissage doit rester proche de la vitesse réelle.
    #[test]
    fn eta_resiste_aux_rapports_irreguliers() {
        let mut t = EtaTracker::new();
        // (dt en s, df en fraction) : deux rapports collés, un grand trou, etc.
        let rapports = [
            (0.02, 0.060),
            (1.50, 0.020),
            (0.95, 0.050),
            (0.03, 0.040),
            (1.20, 0.030),
        ];
        let mut frac = 0.0f64;
        let mut ecoule = 0.0f64;
        let mut eta = None;
        for i in 0..20 {
            let (dt, df) = rapports[i % rapports.len()];
            ecoule += dt;
            frac = (frac + df).min(0.99);
            eta = t.step(frac, dt);
        }
        let eta = eta.expect("ETA disponible après quelques rapports");
        let vitesse_moyenne = frac / ecoule;
        let verite = (1.0 - frac) / vitesse_moyenne;
        let ecart = (eta - verite).abs() / verite;
        assert!(ecart < 0.30, "ETA {eta:.1}s vs vérité {verite:.1}s");
    }

    #[test]
    fn eta_absente_sans_progression() {
        let mut t = EtaTracker::new();
        assert!(t.step(0.0, 0.5).is_none());
        assert!(t.step(0.01, 0.5).is_some());
    }

    #[test]
    fn affichage_arrondi() {
        assert_eq!(quantize_eta(7.4), 7.4);
        assert_eq!(quantize_eta(43.0), 45.0);
        assert_eq!(quantize_eta(247.0), 240.0);
        assert_eq!(quantize_eta(3600.0), 3600.0);
    }

    #[test]
    fn unites_de_taille_cible() {
        assert_eq!(target_to_mb(700.0, "Mo"), 700.0);
        assert_eq!(target_to_mb(1.5, "Go"), 1500.0);
        assert_eq!(target_to_mb(2.0, "Go"), 2000.0);
        // Affichage: entier sans décimales, sinon deux chiffres.
        assert_eq!(format_quantity(700.0), "700");
        assert_eq!(format_quantity(1.5), "1.50");
    }
}

#[cfg(test)]
mod format_et_autoche_tests {
    use super::*;

    #[test]
    fn format_original_conserve_l_extension_source() {
        assert_eq!(output_ext_for("Original", "/tmp/clip.mkv"), "mkv");
        assert_eq!(output_ext_for("Original", "/tmp/clip.MP4"), "mp4");
        assert_eq!(output_ext_for("Original", "/tmp/clip.avi"), "avi");
        assert_eq!(output_ext_for("Original", "/tmp/clip.ts"), "ts");
        assert_eq!(output_ext_for("Original", "/tmp/clip.mov"), "mov");
        // WebM est désormais un format de sortie géré (VP9+Opus).
        assert_eq!(output_ext_for("Original", "/tmp/clip.webm"), "webm");
    }

    #[test]
    fn format_original_replie_mp4_si_absent_ou_inconnu() {
        // Extension absente.
        assert_eq!(output_ext_for("Original", "/tmp/clip"), "mp4");
        // Conteneurs inconnus (wmv…) → mp4.
        assert_eq!(output_ext_for("Original", "/tmp/clip.wmv"), "mp4");
    }

    #[test]
    fn format_webm_impose_webm() {
        assert_eq!(output_ext_for("WebM", "/tmp/clip.mkv"), "webm");
        assert_eq!(output_ext_for("WebM", "/x"), "webm");
    }

    #[test]
    fn format_choisi_impose_son_extension() {
        assert_eq!(output_ext_for("MP4", "/tmp/clip.mkv"), "mp4");
        assert_eq!(output_ext_for("MKV", "/tmp/clip.mp4"), "mkv");
        assert_eq!(output_ext_for("MOV", "/x"), "mov");
    }

    #[test]
    fn saisie_valide_pour_auto_coche() {
        // Taille cible : décimal, virgule acceptée, positif uniquement.
        assert!(entry_is_valid("500", false));
        assert!(entry_is_valid("1,5", false));
        assert!(entry_is_valid(" 2.5 ", false));
        assert!(!entry_is_valid("", false));
        assert!(!entry_is_valid("abc", false));
        assert!(!entry_is_valid("0", false));
        assert!(!entry_is_valid("-3", false));
        // Résolution / FPS : entiers positifs uniquement.
        assert!(entry_is_valid("1280", true));
        assert!(entry_is_valid("30", true));
        assert!(!entry_is_valid("12.5", true));
        assert!(!entry_is_valid("0", true));
        assert!(!entry_is_valid("", true));
    }
}

#[cfg(test)]
mod cut_encode_tests {
    use super::*;

    /// Génère une vidéo de test (visuel + son) via ffmpeg. true si succès.
    /// GOP d'une seconde (`-g 25`) : keyframes fréquentes, nécessaires aux
    /// coupes lossless (`-c copy` ne coupe que sur keyframe).
    fn generate_test_video(path: &str) -> bool {
        Command::new("ffmpeg")
            .args([
                "-y",
                "-loglevel", "error",
                "-f", "lavfi", "-i", "testsrc=duration=6:size=320x240:rate=25",
                "-f", "lavfi", "-i", "sine=frequency=440:duration=6",
                "-c:v", "libx264", "-preset", "ultrafast", "-g", "25",
                "-c:a", "aac",
                "-shortest",
                path,
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }

    /// Attend un WorkerMsg::Done dans la limite de `timeout`.
    /// (try_recv + sleep : `recv_timeout` renvoie désormais un type d'erreur
    /// du module mpmc instable de std sur rustc 1.99 — inutilisable nommément.)
    fn wait_done(rx: &Receiver<WorkerMsg>, timeout: Duration) -> Option<(bool, String)> {
        let start = Instant::now();
        loop {
            match rx.try_recv() {
                Ok(WorkerMsg::Done(ok, msg)) => return Some((ok, msg)),
                Ok(_) => {}
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => {
                    if start.elapsed() > timeout {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    /// E2E : découpe (2 passages) + ré-encodage avec taille cible via le
    /// worker. Vérifie que la sortie existe, dure ~la somme des segments et
    /// CONSERVE la piste audio (régression du « son non conservé à la
    /// découpe »). Ignéré si ffmpeg est absent.
    #[test]
    fn cut_encode_e2e_garde_audio() {
        let (ff, _) = ffmpeg::tools_available();
        if !ff {
            return;
        }
        let dir = std::env::temp_dir();
        let src = dir.join("evc_cut_encode_src.mp4");
        let out = dir.join("evc_cut_encode_out.mp4");
        let src_s = src.to_string_lossy().to_string();
        let out_s = out.to_string_lossy().to_string();
        assert!(generate_test_video(&src_s), "génération de la vidéo de test échouée");
        let _ = std::fs::remove_file(&out);

        let (tx, rx) = channel::<WorkerMsg>();
        let busy = Arc::new(Mutex::new(false));
        let cancel = Arc::new(Mutex::new(false));
        let p = EncodeParams {
            input: src_s.clone(),
            output: out_s.clone(),
            target_mb: Some(1.0),
            target_text: "1 Mo".to_string(),
            use_target: true,
            use_res: false,
            use_fps: false,
            res_w: None,
            res_h: None,
            fps: None,
            keep_ratio: true,
            audio_kbps: 128,
            preset: "ultrafast".to_string(),
            gpu: "CPU (libx264)".to_string(),
            segments: vec![
                Segment { start: 1.0, end: 3.0 },
                Segment { start: 4.0, end: 5.5 },
            ],
        };
        run_encode(p, tx, busy.clone(), cancel);
        let (ok, msg) =
            wait_done(&rx, Duration::from_secs(180)).expect("aucun WorkerMsg::Done reçu");
        assert!(ok, "échec inattendu : {}", msg);
        assert!(out.exists(), "fichier de sortie absent");

        // Durée ≈ 2 + 1.5 = 3.5 s (marge conteneur/audio).
        let probe = Probe::probe(&out_s).expect("sonde de la sortie");
        assert!(
            (probe.duration_s - 3.5).abs() < 0.6,
            "durée inattendue : {} s",
            probe.duration_s
        );
        // Régression : la piste audio doit être conservée.
        assert!(!probe.audio_codec.is_empty(), "piste audio perdue dans la sortie");

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }

    /// E2E : découpe lossless (2 passages, mp4 → mp4, codecs copiés).
    /// Vérifie que le worker a bien pris le chemin `-c copy` (message dédié),
    /// que la durée ≈ somme des segments et que les codecs sont inchangés
    /// (aucun ré-encodage). Ignéré si ffmpeg est absent.
    #[test]
    fn cut_lossless_e2e_sans_reencodage() {
        let (ff, _) = ffmpeg::tools_available();
        if !ff {
            return;
        }
        let dir = std::env::temp_dir();
        let src = dir.join("evc_lossless_src.mp4");
        let out = dir.join("evc_lossless_out.mp4");
        let src_s = src.to_string_lossy().to_string();
        let out_s = out.to_string_lossy().to_string();
        assert!(generate_test_video(&src_s), "génération de la vidéo de test échouée");
        let _ = std::fs::remove_file(&out);

        let (tx, rx) = channel::<WorkerMsg>();
        let busy = Arc::new(Mutex::new(false));
        let cancel = Arc::new(Mutex::new(false));
        let p = CutParams {
            input: src_s.clone(),
            output: out_s.clone(),
            segments: vec![
                Segment { start: 1.0, end: 3.0 },
                Segment { start: 4.0, end: 5.5 },
            ],
            use_res: false,
            use_fps: false,
            res_w: None,
            res_h: None,
            fps: None,
            keep_ratio: true,
            audio_kbps: 128,
            gpu: "CPU (libx264)".to_string(),
        };
        run_cut(p, tx, busy.clone(), cancel);
        let (ok, msg) =
            wait_done(&rx, Duration::from_secs(180)).expect("aucun WorkerMsg::Done reçu");
        assert!(ok, "échec inattendu : {}", msg);
        // Le chemin lossless doit avoir été choisi (message dédié).
        assert!(msg.contains("sans réencodage"), "message inattendu : {}", msg);
        assert!(out.exists(), "fichier de sortie absent");

        let probe = Probe::probe(&out_s).expect("sonde de la sortie");
        // Durée ≈ 2 + 1.5 = 3.5 s (marge keyframes/audio).
        assert!(
            (probe.duration_s - 3.5).abs() < 0.8,
            "durée inattendue : {} s",
            probe.duration_s
        );
        // Codecs copiés à l'identique (aucun ré-encodage).
        assert_eq!(probe.video_codec, "h264");
        assert_eq!(probe.audio_codec, "aac");

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out);
    }
}