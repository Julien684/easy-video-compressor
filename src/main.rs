//! Easy Video Compressor — clone de tinyvid en Rust/qtrs (Qt6).
//!
//! Deux fonctions :
//!  - Ré-encoder une vidéo vers une TAILLE CIBLE (débit ajusté automatiquement),
//!    avec choix de la RÉSOLUTION et des FPS.
//!  - Couper des scènes via un aperçu image par image (ffmpeg) et une
//!    sélection de passages à conserver.
//!
//! Interface 100 % qtrs (Qt6 Widgets). Le travail lourd (ffmpeg) tourne dans
//! un thread séparé ; l'UI est mise à jour par une pompe QTimer (200 ms).
//! L'aperçu image utilise un micro-bridge cxx (`qtbridge`) car qtrs 0.5.9
//! n'expose ni QLabel::setPixmap ni Qt Multimedia.

mod ffmpeg;
mod qtbridge;

use qtrs::prelude::*;
use qtrs::ffi;
use cxx::let_cxx_string;
use qtbridge::qtbridge::label_show_image;
use std::cell::RefCell;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc::{channel, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};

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
    /// Aperçu prêt : chemin de l'image.
    Preview(String),
    /// Erreur (texte).
    Error(String),
}

/// Paramètres d'encodage, construits par l'UI au clic (tout est possessif :
/// le worker n'a jamais accès aux RefCell de l'UI —Send garanti).
#[derive(Clone)]
struct EncodeParams {
    input: String,
    output: String,
    target_mb: Option<f64>,
    use_target: bool,
    use_res: bool,
    use_fps: bool,
    res_w: Option<u32>,
    res_h: Option<u32>,
    fps: Option<u32>,
    audio_kbps: u32,
    preset: String,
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
    fps: Option<u32>,
    audio_kbps: u32,
}

/// Commandes envoyées au worker (découplage UI/threads — règle 30 :
/// ne jamais spawnner ni toucher l'UI depuis un callback Qt).
enum WorkerCmd {
    OpenFile(String),
    Encode(EncodeParams),
    Cut(CutParams),
    Cancel,
    /// (fichier, dossier d'aperçu, seconde)
    Preview(String, String, usize),
}

// ============================================================
// État de l'application (thread UI uniquement)
// ============================================================

struct AppState {
    // --- Fichier ---
    input_path: RefCell<String>,
    output_path: RefCell<String>,
    probe: RefCell<Option<Probe>>,
    cut_probe: RefCell<Option<Probe>>,
    // --- Options (cases à cocher) ---
    use_target: RefCell<bool>,
    use_res: RefCell<bool>,
    use_fps: RefCell<bool>,
    // --- Onglet Couper ---
    cut_segments: RefCell<Vec<Segment>>,
    cut_preview_idx: RefCell<usize>,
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
    target_edit_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    res_w_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    res_h_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    fps_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    audio_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    preset_ptr: RefCell<Option<*mut ffi::QComboBox>>,
    start_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    end_ptr: RefCell<Option<*mut ffi::QLineEdit>>,
    preview_label_ptr: RefCell<Option<*mut ffi::QLabel>>,
    preview_time_ptr: RefCell<Option<*mut ffi::QLabel>>,
    // --- Aperçu ---
    preview_dir: RefCell<Option<String>>,
}

impl AppState {
    fn new(tx: Sender<WorkerMsg>, rx: Receiver<WorkerMsg>, cmd_tx: Sender<WorkerCmd>) -> Rc<AppState> {
        Rc::new(AppState {
            input_path: RefCell::new(String::new()),
            output_path: RefCell::new(String::new()),
            probe: RefCell::new(None),
            cut_probe: RefCell::new(None),
            use_target: RefCell::new(false),
            use_res: RefCell::new(false),
            use_fps: RefCell::new(false),
            cut_segments: RefCell::new(Vec::new()),
            cut_preview_idx: RefCell::new(0),
            busy: Arc::new(Mutex::new(false)),
            cancel: Arc::new(Mutex::new(false)),
            tx,
            rx,
            cmd_tx,
            seg_list_ptr: RefCell::new(None),
            status_ptr: RefCell::new(None),
            progress_ptr: RefCell::new(None),
            input_edit_ptr: RefCell::new(None),
            target_edit_ptr: RefCell::new(None),
            res_w_ptr: RefCell::new(None),
            res_h_ptr: RefCell::new(None),
            fps_ptr: RefCell::new(None),
            audio_ptr: RefCell::new(None),
            preset_ptr: RefCell::new(None),
            start_ptr: RefCell::new(None),
            end_ptr: RefCell::new(None),
            preview_label_ptr: RefCell::new(None),
            preview_time_ptr: RefCell::new(None),
            preview_dir: RefCell::new(None),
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
    }
}

// ============================================================
// Helpers
// ============================================================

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

fn default_output(input: &str, suffix: &str, ext: &str) -> String {
    let p = std::path::Path::new(input);
    let stem = p.file_stem().unwrap_or_default().to_string_lossy();
    let parent = p.parent().unwrap_or(std::path::Path::new("."));
    parent
        .join(format!("{}-{}.{}", stem, suffix, ext))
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

        let video_bitrate = if p.use_target {
            match p.target_mb {
                Some(mb) if mb > 0.0 => {
                    ffmpeg::target_video_bitrate((mb * 1_000_000.0) as u64, duration, p.audio_kbps)
                }
                _ => 0,
            }
        } else {
            0
        };

        let opts = ffmpeg::EncodeOptions {
            input: p.input.clone(),
            output: p.output.clone(),
            resolution: if p.use_res { p.res_w.zip(p.res_h) } else { None },
            fps: if p.use_fps { p.fps } else { None },
            audio_kbps: p.audio_kbps,
            preset: p.preset.clone(),
        };

        if video_bitrate > 0 {
            let _ = tx.send(WorkerMsg::Progress(
                0.0,
                format!("Débit vidéo calculé : {} (cible {} Mo)", ffmpeg::format_bitrate(video_bitrate), p.target_mb.unwrap_or(0.0)),
            ));
        }

        let mut cmd = ffmpeg::build_encode_cmd_with_bitrate(&opts, video_bitrate);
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
                                let frac = (us / 1_000_000.0) / duration;
                                let _ = tx.send(WorkerMsg::Progress(
                                    frac.clamp(0.0, 0.99),
                                    format!("Encodage… {:.0}%", frac * 100.0),
                                ));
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

fn run_cut(p: CutParams, tx: Sender<WorkerMsg>, busy: Arc<Mutex<bool>>, cancel: Arc<Mutex<bool>>) {
    std::thread::spawn(move || {
        *busy.lock().unwrap() = true;
        *cancel.lock().unwrap() = false;

        if p.segments.is_empty() {
            *busy.lock().unwrap() = false;
            let _ = tx.send(WorkerMsg::Done(false, "Aucun segment à conserver. Ajoutez au moins un passage.".to_string()));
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

        let resolution = if p.use_res { p.res_w } else { None };
        let fps = if p.use_fps { p.fps } else { None };
        let cf = ffmpeg::build_cut_filter(&p.segments, has_audio, resolution, fps);

        let total_dur: f64 = p.segments.iter().map(|s| s.duration()).sum();

        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1"]);
        // IMPORTANT : `-i` AVANT `-filter_complex`/`-map`. Placer `-map` avant
        // l'entrée fait parser les options à l'entrée (erreur « Invalid argument »).
        cmd.arg("-i");
        cmd.arg(&p.input);
        cmd.args(["-filter_complex", &cf.filter_complex]);
        cmd.args(["-map", &cf.video_label]);
        if let Some(ref al) = cf.audio_label {
            cmd.args(["-map", al]);
        }
        cmd.args(["-c:v", "libx264", "-preset", "medium"]);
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
                                let _ = tx.send(WorkerMsg::Progress(
                                    frac.clamp(0.0, 0.99),
                                    format!("Découpe… {:.0}%", frac * 100.0),
                                ));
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
// Worker : aperçu image par image (onglet Couper)
// ============================================================

fn spawn_preview(input: String, dir: String, tx: Sender<WorkerMsg>, idx: usize) {
    std::thread::spawn(move || {
        let frame_path = format!("{}/frame_{:05}.jpg", dir, idx);
        let out = Command::new("ffmpeg")
            .args([
                "-y", "-hide_banner", "-loglevel", "error",
                "-ss", &format!("{:.3}", idx as f64),
                "-i", &input,
                "-frames:v", "1",
                "-q:v", "3",
                &frame_path,
            ])
            .output();
        match out {
            Ok(o) if o.status.success() => {
                let _ = tx.send(WorkerMsg::Preview(frame_path));
            }
            _ => {
                let _ = tx.send(WorkerMsg::Error(format!("PREVIEW_FAIL:{}", idx)));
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

fn build_ui(state: Rc<AppState>) -> Widget {
    let mut window = Widget::new()
        .title("Easy Video Compressor — ré-encodage & découpe")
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
                *st.output_path.borrow_mut() = default_output(&p, "compresse", "mp4");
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
    let target_row_w = row_container();
    let mut target_row = HBoxLayout::with_parent(&target_row_w);
    target_row.set_spacing(6);
    let target_label = Label::new("Taille cible (Mo) :").build();
    let target_edit = LineEdit::new("").build();
    let target_edit_ptr = target_edit.widget_ptr() as *mut ffi::QLineEdit;
    *state.target_edit_ptr.borrow_mut() = Some(target_edit_ptr);
    target_row.add(target_label);
    target_row.add(target_edit);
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
    gr.add(res_row_w);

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
                // Lit les champs via FFI (règle 29).
                let (target_s, res_w_s, res_h_s, fps_s, audio_s, preset_s) = unsafe {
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
                    )
                };
                let p = EncodeParams {
                    input: st.input_path.borrow().clone(),
                    output: st.output_path.borrow().clone(),
                    target_mb: target_s.trim().parse().ok(),
                    use_target: *st.use_target.borrow(),
                    use_res: *st.use_res.borrow(),
                    use_fps: *st.use_fps.borrow(),
                    res_w: res_w_s.trim().parse().ok(),
                    res_h: res_h_s.trim().parse().ok(),
                    fps: fps_s.trim().parse().ok(),
                    audio_kbps: audio_s.trim().parse().unwrap_or(128),
                    preset: preset_s,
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
    g1.add(grp_audio);
    g1.add(action_row_w);
    g1.add_spacer(Spacer::vertical_expanding());

    // ===== Onglet 2 : Couper =====
    let page2 = Widget::new().build();
    let mut g2 = VBoxLayout::with_parent(&page2);
    g2.set_spacing(8);

    // -- Aperçu --
    let preview_grp = GroupBox::new("Aperçu (image par image)").build();
    let mut gp = VBoxLayout::with_parent(&preview_grp);
    gp.set_spacing(4);
    let preview_label = Label::new("Ouvrez une vidéo pour voir l'aperçu.").build();
    let preview_label_ptr = preview_label.widget_ptr() as *mut ffi::QLabel;
    *state.preview_label_ptr.borrow_mut() = Some(preview_label_ptr);
    gp.add(preview_label);

    let nav_row_w = row_container();
    let mut nav_row = HBoxLayout::with_parent(&nav_row_w);
    nav_row.set_spacing(6);
    let btn_prev = PushButton::new("◀ Précédent")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let idx = *st.cut_preview_idx.borrow();
                if idx > 0 {
                    *st.cut_preview_idx.borrow_mut() = idx - 1;
                    let input = st.input_path.borrow().clone();
                    let dir = st.preview_dir.borrow().clone().unwrap_or_default();
                    let _ = st.cmd_tx.send(WorkerCmd::Preview(input, dir, idx - 1));
                }
            }
        })
        .build();
    let btn_next = PushButton::new("Suivant ▶")
        .on_clicked({
            let st = Rc::downgrade(&state);
            move || {
                let Some(st) = st.upgrade() else { return };
                let idx = *st.cut_preview_idx.borrow();
                let dur = st.cut_probe.borrow().as_ref().map(|p| p.duration_s).unwrap_or(0.0);
                if (idx as f64) < dur - 1.0 {
                    *st.cut_preview_idx.borrow_mut() = idx + 1;
                    let input = st.input_path.borrow().clone();
                    let dir = st.preview_dir.borrow().clone().unwrap_or_default();
                    let _ = st.cmd_tx.send(WorkerCmd::Preview(input, dir, idx + 1));
                }
            }
        })
        .build();
    let preview_time = Label::new("").build();
    let preview_time_ptr = preview_time.widget_ptr() as *mut ffi::QLabel;
    *state.preview_time_ptr.borrow_mut() = Some(preview_time_ptr);
    nav_row.add(btn_prev);
    nav_row.add(preview_time);
    nav_row.add(btn_next);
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
    let btn_cut = PushButton::new("✂ Découper")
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
                let (res_w_s, fps_s, audio_s) = unsafe {
                    (
                        read_line(*st.res_w_ptr.borrow()),
                        read_line(*st.fps_ptr.borrow()),
                        read_line(*st.audio_ptr.borrow()),
                    )
                };
                let p = CutParams {
                    input: st.input_path.borrow().clone(),
                    output: default_output(&st.input_path.borrow(), "decoupe", "mp4"),
                    segments: segs,
                    use_res: *st.use_res.borrow(),
                    use_fps: *st.use_fps.borrow(),
                    res_w: res_w_s.trim().parse().ok(),
                    fps: fps_s.trim().parse().ok(),
                    audio_kbps: audio_s.trim().parse().unwrap_or(128),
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

    g2.add(preview_grp);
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
    std::mem::forget(target_row);
    std::mem::forget(res_row);
    std::mem::forget(fps_row);
    std::mem::forget(audio_row);
    std::mem::forget(action_row);
    std::mem::forget(nav_row);
    std::mem::forget(mark_row);
    std::mem::forget(list_row);
    std::mem::forget(cut_action_row);
    std::mem::forget(g1);
    std::mem::forget(gt);
    std::mem::forget(gr);
    std::mem::forget(gf);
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
    loop {
        match state.rx.try_recv() {
            Ok(WorkerMsg::Probed(probe)) => {
                *state.probe.borrow_mut() = Some(probe.clone());
                *state.cut_probe.borrow_mut() = Some(probe.clone());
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
                state.set_status_owned(format!(
                    "Vidéo : {}×{} — {} FPS — {} — {}",
                    probe.width,
                    probe.height,
                    fps,
                    ffmpeg::format_duration(probe.duration_s),
                    ffmpeg::format_size(probe.size_bytes)
                ));
                // Démarre l'aperçu à la seconde 0.
                *state.cut_preview_idx.borrow_mut() = 0;
                let input = state.input_path.borrow().clone();
                let dir = state.preview_dir.borrow().clone().unwrap_or_default();
                if !input.is_empty() && !dir.is_empty() {
                    spawn_preview(input, dir, state.tx.clone(), 0);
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
            Ok(WorkerMsg::Preview(frame)) => {
                if let Some(ptr) = *state.preview_label_ptr.borrow() {
                    // cxx génère cette fn sûre (aucun type brut dans la signature).
                    label_show_image(ptr as usize, frame, 860, 420);
                }
                let idx = *state.cut_preview_idx.borrow();
                if let Some(ptr) = *state.preview_time_ptr.borrow() {
                    unsafe {
                        let_cxx_string!(c = format!("t = {} s", idx));
                        ffi::QLabel_setText(ptr, &c);
                    }
                }
            }
            Ok(WorkerMsg::Error(e)) => {
                if let Some(idx) = e.strip_prefix("PREVIEW_FAIL:") {
                    state.set_status_owned(format!("Aperçu impossible à la seconde {}.", idx));
                } else {
                    state.set_status_owned(format!("Erreur : {}", e));
                }
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
}

// ============================================================
// Main
// ============================================================

fn main() {
    // Mode CLI --selftest (pas de Qt) pour valider le moteur ffmpeg.
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--selftest") {
        selftest();
        return;
    }

    // Règle 0 : Application::new() AVANT tout widget.
    let app = Application::new();

    let (tx, rx) = channel::<WorkerMsg>();
    let (cmd_tx, cmd_rx) = channel::<WorkerCmd>();
    let state = AppState::new(tx, rx, cmd_tx);

    // Dossier d'aperçu (images extraites par ffmpeg).
    let preview_dir = std::env::temp_dir().join(format!("evc_preview_{}", std::process::id()));
    if std::fs::create_dir_all(&preview_dir).is_ok() {
        *state.preview_dir.borrow_mut() = Some(preview_dir.to_string_lossy().to_string());
    }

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
                    WorkerCmd::Preview(input, dir, idx) => spawn_preview(input, dir, tx.clone(), idx),
                }
            }
        });
    }

    let window = build_ui(state.clone());
    window.show();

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
    println!("SELFTEST=OK");
}