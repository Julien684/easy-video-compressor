//! Moteur ffmpeg : sonde, débit cible, ré-encodage et découpe.
//!
//! Tout passe par les binaires `ffmpeg` / `ffprobe` du système. Aucune
//! dépendance externe. Les fonctions pures (calculs, formatage) sont
//! testables sans GUI ; les fonctions qui lancent des processus sont
//! minces et testables via un `--selftest` CLI.

use std::path::Path;
use std::process::Command;

/// Informations sondeées sur un fichier vidéo.
#[derive(Debug, Clone, Default)]
pub struct Probe {
    pub duration_s: f64,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub video_codec: String,
    pub audio_codec: String,
    pub bitrate_bps: u64,
    pub size_bytes: u64,
}

impl Probe {
    /// Sonde un fichier via ffprobe. Retourne `None` si le fichier est
    /// illisible ou ce n'est pas une vidéo.
    pub fn probe(path: &str) -> Option<Probe> {
        let out = Command::new("ffprobe")
            .args([
                "-v", "error",
                "-show_entries",
                "format=duration,size,bit_rate:stream=codec_type,codec_name,width,height,r_frame_rate,avg_frame_rate",
                // Wrappers `[STREAM]`/`[FORMAT]` conservés : le parseur
                // sectionne la sortie (l'ordre des clés y est libre).
                "-of", "default",
                path,
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        parse_probe(&text)
    }
}

/// Analyse la sortie de `ffprobe -of default`. Fonction pure (testable).
///
/// Insensible à l'ordre des clés : ffprobe 7.x émet `codec_name=` AVANT
/// `codec_type=` dans chaque bloc `[STREAM]`, donc le nom est mis en attente
/// jusqu'à ce que son type soit connu. Les sections `[STREAM]`/`[FORMAT]`
/// (présentes avec `-of default`) délimitent chaque flux ; la sortie plate
/// sans wrappers (ancien format) reste gérée.
///
/// Seuls les champs du PREMIER flux vidéo font foi pour les dimensions et les
/// FPS : les flux vidéo suivants sont des vignettes annexées (« attached_pic » :
/// pochettes, miniatures chronométrées) qui portent des valeurs aberrantes
/// (ex. 90000 FPS pour une pochette mjpeg) et ne doivent pas écraser la vidéo
/// principale.
pub fn parse_probe(text: &str) -> Option<Probe> {
    let mut p = Probe::default();
    let mut have_video = false;
    // Type du flux courant (remis à zéro à chaque `[STREAM]`) et nom de codec
    // reçu avant son type.
    let mut cur_type: Option<&str> = None;
    let mut pending_name: Option<String> = None;
    // Règle du « premier flux vidéo » : les dimensions/FPS ne sont pris que sur
    // le premier flux vidéo (la vidéo principale). Les vignettes annexées
    // (« attached_pic ») arrivent ensuite comme des flux vidéo ordinaires avec
    // des valeurs aberrantes (90000 FPS pour une pochette mjpeg…) — les
    // ignorer corrige l'affichage « 90000 FPS » et l'écrasement de la
    // résolution.
    let mut main_video_seen = false;
    let mut cur_is_main_video = false;
    for line in text.lines() {
        let line = line.trim();
        match line {
            "[STREAM]" | "[/STREAM]" => {
                cur_type = None;
                pending_name = None;
                cur_is_main_video = false;
                continue;
            }
            "[FORMAT]" | "[/FORMAT]" => continue,
            _ => {}
        }
        if let Some(v) = line.strip_prefix("duration=") {
            p.duration_s = v.parse().unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("size=") {
            p.size_bytes = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("bit_rate=") {
            p.bitrate_bps = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("codec_type=") {
            if v == "video" {
                have_video = true;
                // Premier flux vidéo : ses dimensions/FPS font foi.
                cur_is_main_video = !main_video_seen;
                main_video_seen = true;
            } else {
                cur_is_main_video = false;
            }
            cur_type = Some(v);
            // Type arrivé après le nom : on assigne le nom en attente.
            if let Some(name) = pending_name.take() {
                assign_codec(&mut p, v, &name);
            }
        } else if let Some(v) = line.strip_prefix("codec_name=") {
            // Nom arrivé avant le type (ou type déjà saturé : nouveau flux
            // sans wrapper) : on l'assigne si le type est connu et sa case
            // libre, sinon on le met en attente.
            let slot_free = match cur_type {
                Some("video") => p.video_codec.is_empty(),
                Some("audio") => p.audio_codec.is_empty(),
                _ => false,
            };
            match cur_type {
                Some(t) if slot_free => assign_codec(&mut p, t, v),
                _ => pending_name = Some(v.to_string()),
            }
        } else if let Some(v) = line.strip_prefix("width=") {
            if cur_is_main_video {
                p.width = v.parse().unwrap_or(0);
            }
        } else if let Some(v) = line.strip_prefix("height=") {
            if cur_is_main_video {
                p.height = v.parse().unwrap_or(0);
            }
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            if cur_is_main_video {
                let f = parse_ratio(v);
                if f > 0.0 {
                    p.fps = f;
                }
            }
        } else if let Some(v) = line.strip_prefix("avg_frame_rate=") {
            if cur_is_main_video && p.fps <= 0.0 {
                p.fps = parse_ratio(v);
            }
        }
    }
    if !have_video {
        return None;
    }
    Some(p)
}

/// Assigne un nom de codec à la case vidéo ou audio (premier gagnant).
fn assign_codec(p: &mut Probe, kind: &str, name: &str) {
    match kind {
        "video" if p.video_codec.is_empty() => p.video_codec = name.to_string(),
        "audio" if p.audio_codec.is_empty() => p.audio_codec = name.to_string(),
        _ => {}
    }
}

/// Analyse un ratio ffmpeg (`30000/1001`, `25`, `0`). Fonction pure.
pub fn parse_ratio(v: &str) -> f64 {
    let v = v.trim();
    if let Some((a, b)) = v.split_once('/') {
        let num: f64 = a.parse().unwrap_or(0.0);
        let den: f64 = b.parse().unwrap_or(0.0);
        if den > 0.0 {
            num / den
        } else {
            0.0
        }
    } else {
        v.parse().unwrap_or(0.0)
    }
}

/// Débit vidéo cible (bits/s) pour atteindre une taille de fichier donnée.
///
/// `target_bytes` = taille totale voulue (fichier de sortie).
/// `duration_s` = durée de la sortie.
/// `audio_kbps` = débit audio réservé (kb/s).
/// Marge de 5 % pour les frais de conteneur.
pub fn target_video_bitrate(target_bytes: u64, duration_s: f64, audio_kbps: u32) -> u64 {
    if duration_s <= 0.0 {
        return 0;
    }
    let total_bits = (target_bytes as f64) * 8.0 * 0.95; // marge conteneur
    let audio_bits = (audio_kbps as f64) * 1000.0 * duration_s;
    let video_bits = total_bits - audio_bits;
    if video_bits <= 0.0 {
        return 0;
    }
    (video_bits / duration_s) as u64
}

/// Plancher du débit audio (kb/s) quand une cible très petite l'exige.
pub const MIN_AUDIO_KBPS: u32 = 32;

/// Débit audio (kb/s) à appliquer pour qu'une taille cible devienne
/// atteignable : la vidéo reçoit au moins la moitié du budget.
///
/// Cas d'usage : cible très petite pour une longue durée — l'audio choisi
/// dépasse alors le budget et [`target_video_bitrate`] renvoie 0, que
/// l'appelant interprète comme « pas de cible » (encodage en qualité
/// libre → fichier bien plus gros que la cible). Retourne 0 si la cible
/// est inatteignable même au plancher [`MIN_AUDIO_KBPS`]. Fonction pure.
pub fn audio_kbps_for_target(target_bytes: u64, duration_s: f64, audio_kbps: u32) -> u32 {
    if duration_s <= 0.0 {
        return 0;
    }
    let total_bits = (target_bytes as f64) * 8.0 * 0.95; // même marge que target_video_bitrate
    let max_audio_kbps = (total_bits * 0.5 / duration_s / 1000.0) as u32;
    if max_audio_kbps < MIN_AUDIO_KBPS {
        return 0;
    }
    audio_kbps.min(max_audio_kbps)
}

/// Formate une durée en `HH:MM:SS` ou `MM:SS`. Fonction pure.
pub fn format_duration(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{:02}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

/// Formate une taille en octets en `o / Ko / Mo / Go`. Fonction pure.
pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["o", "Ko", "Mo", "Go", "To"];
    let mut b = bytes as f64;
    let mut i = 0;
    while b >= 1024.0 && i < UNITS.len() - 1 {
        b /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{:.0} {}", bytes, UNITS[0])
    } else {
        format!("{:.1} {}", b, UNITS[i])
    }
}

/// Formate un débit en bits/s en `kb/s` ou `Mb/s`. Fonction pure.
pub fn format_bitrate(bps: u64) -> String {
    if bps >= 1_000_000 {
        format!("{:.1} Mb/s", bps as f64 / 1_000_000.0)
    } else {
        format!("{:.0} kb/s", bps as f64 / 1000.0)
    }
}

/// Options de ré-encodage pour l'onglet « Compresser ».
#[derive(Debug, Clone)]
pub struct EncodeOptions {
    pub input: String,
    pub output: String,
    /// `None` = conserver la résolution source. `Some` = (largeur, hauteur).
    /// Avec `keep_ratio`, seule la largeur est imposée (`scale=w:-2`, la
    /// hauteur suit le ratio et reste paire — requis par h264) ; sinon la
    /// boîte `largeur:hauteur` est imposée tel quel.
    pub resolution: Option<(u32, u32)>,
    /// Conserver le ratio d'origine quand la résolution est forcée.
    pub keep_ratio: bool,
    /// `None` = conserver les FPS source. `Some` = FPS cible.
    pub fps: Option<u32>,
    pub audio_kbps: u32,
    pub preset: String,
    /// Backend d'encodage vidéo (CPU libx264 ou accélération GPU).
    pub gpu: GpuBackend,
}

/// Backend d'encodage vidéo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuBackend {
    /// Encodage logiciel libx264 (défaut).
    Cpu,
    /// VAAPI (AMD/Intel) : décodage ET encodage GPU, filtre `scale_vaapi`.
    Vaapi,
    /// NVENC (NVIDIA) : encodage GPU, décodage/logiciel pour le reste.
    Nvenc,
    /// QSV (Intel Quick Sync) : encodage GPU.
    Qsv,
}

impl GpuBackend {
    /// Mappe l'étiquette affichée dans l'UI vers un backend.
    pub fn from_label(label: &str) -> Self {
        if label.starts_with("VAAPI") {
            GpuBackend::Vaapi
        } else if label.starts_with("NVENC") {
            GpuBackend::Nvenc
        } else if label.starts_with("QSV") {
            GpuBackend::Qsv
        } else {
            GpuBackend::Cpu
        }
    }

    /// Arguments `-c:v` (et options de rate control associées).
    pub fn encoder_args(&self, bitrate_bps: u64) -> Vec<String> {
        let mut v = match self {
            GpuBackend::Cpu => vec!["-c:v".to_string(), "libx264".to_string()],
            GpuBackend::Vaapi => vec!["-c:v".to_string(), "h264_vaapi".to_string()],
            GpuBackend::Nvenc => vec![
                "-c:v".to_string(),
                "h264_nvenc".to_string(),
                "-rc".to_string(),
                "vbr".to_string(),
            ],
            GpuBackend::Qsv => vec!["-c:v".to_string(), "h264_qsv".to_string()],
        };
        if bitrate_bps > 0 {
            v.push("-b:v".to_string());
            v.push(format!("{}k", bitrate_bps / 1000));
            match self {
                // h264_vaapi : le contrôle de débit par défaut est CQP (ignore
                // -b:v) → imposer VBR pour respecter une taille cible.
                GpuBackend::Vaapi => {
                    v.push("-rc_mode".to_string());
                    v.push("VBR".to_string());
                }
                GpuBackend::Cpu | GpuBackend::Nvenc => {
                    v.push("-maxrate".to_string());
                    v.push(format!("{}k", (bitrate_bps * 3 / 2) / 1000));
                    v.push("-bufsize".to_string());
                    v.push(format!("{}k", (bitrate_bps * 2) / 1000));
                }
                GpuBackend::Qsv => {}
            }
        }
        v
    }
}

/// Filtre `scale` pour une résolution cible.
///
/// - `keep_ratio` : largeur imposée, hauteur déduite du ratio et arrondie au
///   pair suivant (`scale=w:-2`).
/// - sinon, hauteur présente : boîte exacte `scale=w:h` (peut déformer).
/// - sinon : repli `scale=w:-2`.
pub fn scale_filter(w: u32, h: Option<u32>, keep_ratio: bool) -> String {
    match (keep_ratio, h) {
        (true, _) => format!("scale={w}:-2"),
        (false, Some(h)) => format!("scale={w}:{h}"),
        (false, None) => format!("scale={w}:-2"),
    }
}

/// Filtre de mise à l'échelle selon le backend : `scale_vaapi` exige des
/// dimensions explicites (pas de `-2`), les autres acceptent `scale_filter`.
pub fn scale_filter_for(w: u32, h: Option<u32>, keep_ratio: bool, gpu: GpuBackend) -> Option<String> {
    match gpu {
        GpuBackend::Vaapi => h.map(|h| format!("scale_vaapi={w}:{h}")),
        _ => Some(scale_filter(w, h, keep_ratio)),
    }
}

/// La sortie est-elle un conteneur WebM ? (encodeurs VP9/Opus imposés)
pub fn output_is_webm(output: &str) -> bool {
    Path::new(output)
        .extension()
        .map(|e| e.eq_ignore_ascii_case("webm"))
        .unwrap_or(false)
}

/// Le codec vidéo `codec` (nom ffprobe, ex. « h264 ») peut-il être COPIÉ
/// sans réencodage dans un conteneur `ext` (extension minuscule, sans point) ?
/// Listes vérifiées avec ffmpeg 7 (muxers par conteneur). Un codec hors liste
/// renvoie false : l'appelant retombe sur le ré-encodage, jamais sur un échec.
pub fn video_codec_fits(codec: &str, ext: &str) -> bool {
    match ext {
        "mp4" | "mov" | "m4v" => {
            matches!(codec, "h264" | "hevc" | "mpeg4" | "mpeg2video" | "vp9" | "av1")
        }
        "mkv" => matches!(
            codec,
            "h264" | "hevc" | "mpeg4" | "mpeg2video" | "mpeg1video" | "vp8" | "vp9" | "av1" | "theora"
        ),
        "webm" => matches!(codec, "vp8" | "vp9" | "av1"),
        "avi" => matches!(codec, "h264" | "mpeg4" | "mpeg2video" | "dvvideo"),
        "ts" => matches!(codec, "h264" | "hevc" | "mpeg2video" | "mpeg4"),
        _ => false,
    }
}

/// Idem [`video_codec_fits`] pour la piste audio.
pub fn audio_codec_fits(codec: &str, ext: &str) -> bool {
    match ext {
        "mp4" | "mov" | "m4v" => {
            matches!(codec, "aac" | "mp3" | "ac3" | "eac3" | "alac" | "flac" | "opus")
        }
        "mkv" => matches!(
            codec,
            "aac" | "mp3" | "ac3" | "eac3" | "opus" | "vorbis" | "flac" | "dts" | "pcm_s16le"
                | "pcm_s16be" | "pcm_s24le" | "pcm_mulaw" | "pcm_alaw"
        ),
        "webm" => matches!(codec, "opus" | "vorbis"),
        "avi" => matches!(
            codec,
            "aac" | "mp3" | "ac3" | "pcm_s16le" | "pcm_s16be" | "pcm_s24le" | "pcm_mulaw" | "pcm_alaw"
        ),
        "ts" => matches!(codec, "aac" | "mp3" | "ac3" | "opus"),
        _ => false,
    }
}

/// Construit la commande ffmpeg avec un débit vidéo cible explicite.
/// `video_bitrate_bps = 0` → débit libre (qualité constante, CRF par défaut).
pub fn build_encode_cmd_with_bitrate(opts: &EncodeOptions, video_bitrate_bps: u64) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-stats"]);
    // WebM : VP9 + Opus LOGICIELS imposés — les encodeurs GPU (h264/hevc)
    // ne peuvent pas écrire du webm et libvpx ignore -preset.
    let webm = output_is_webm(&opts.output);
    let gpu = if webm { GpuBackend::Cpu } else { opts.gpu };
    // VAAPI : décodage ET sortie décodeur sur le GPU (zéro copie hôte).
    if gpu == GpuBackend::Vaapi {
        cmd.args(["-hwaccel", "vaapi", "-hwaccel_output_format", "vaapi"]);
    }
    cmd.args(["-i"]);
    cmd.arg(&opts.input);

    let mut filters: Vec<String> = Vec::new();
    if let Some((w, h)) = opts.resolution {
        if let Some(f) = scale_filter_for(w, Some(h), opts.keep_ratio, gpu) {
            filters.push(f);
        }
    }
    if let Some(fps) = opts.fps {
        filters.push(format!("fps={}", fps));
    }
    if !filters.is_empty() {
        cmd.args(["-vf", &filters.join(",")]);
    }

    if webm {
        cmd.args(["-c:v", "libvpx-vp9"]);
        if video_bitrate_bps > 0 {
            cmd.args(["-b:v", &format!("{}k", video_bitrate_bps / 1000)]);
        }
        // WebM : seuls Opus/Vorbis sont acceptés par le muxer (pas AAC).
        cmd.args(["-c:a", "libopus", "-b:a", &format!("{}k", opts.audio_kbps)]);
    } else {
        cmd.args(opts.gpu.encoder_args(video_bitrate_bps));
        if opts.gpu == GpuBackend::Cpu {
            cmd.args(["-preset", &opts.preset]);
        }
        cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", opts.audio_kbps)]);
    }
    cmd.arg(&opts.output);
    cmd
}

/// Découpe + ré-encodage en une seule passe ffmpeg : ne conserve que les
/// `segments` (trim/atrim/concat, cf. build_cut_filter), puis encodage avec
/// le débit cible éventuel. `has_audio` : la source possède-t-elle une piste
/// audio (à découper aussi) ?
pub fn build_cut_encode_cmd_with_bitrate(
    opts: &EncodeOptions,
    video_bitrate_bps: u64,
    segments: &[Segment],
    has_audio: bool,
) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-stats"]);
    // WebM : VP9 + Opus logiciels imposés (cf. build_encode_cmd_with_bitrate).
    let webm = output_is_webm(&opts.output);
    let gpu = if webm { GpuBackend::Cpu } else { opts.gpu };
    // VAAPI : décodage ET sortie décodeur sur le GPU (avant l'entrée).
    if gpu == GpuBackend::Vaapi {
        cmd.args(["-hwaccel", "vaapi", "-hwaccel_output_format", "vaapi"]);
    }
    // IMPORTANT : `-i` AVANT `-filter_complex`/`-map` (sinon « Output file
    // #0 does contain any streams »).
    cmd.arg("-i");
    cmd.arg(&opts.input);
    let cf = build_cut_filter(
        segments,
        has_audio,
        opts.resolution,
        opts.keep_ratio,
        opts.fps,
        gpu,
    );
    cmd.args(["-filter_complex", &cf.filter_complex]);
    cmd.args(["-map", &cf.video_label]);
    if let Some(ref al) = cf.audio_label {
        cmd.args(["-map", al]);
    }
    if webm {
        cmd.args(["-c:v", "libvpx-vp9"]);
        if video_bitrate_bps > 0 {
            cmd.args(["-b:v", &format!("{}k", video_bitrate_bps / 1000)]);
        }
        if has_audio {
            cmd.args(["-c:a", "libopus", "-b:a", &format!("{}k", opts.audio_kbps)]);
        }
    } else {
        cmd.args(opts.gpu.encoder_args(video_bitrate_bps));
        if opts.gpu == GpuBackend::Cpu {
            cmd.args(["-preset", &opts.preset]);
        }
        if has_audio {
            cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", opts.audio_kbps)]);
        }
    }
    cmd.arg(&opts.output);
    cmd
}

/// Un segment de découpe (bornes en secondes).
#[derive(Debug, Clone, Copy)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
}

impl Segment {
    pub fn duration(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// Construit le fichier concat ffmpeg-list pour la découpe. Fonction pure.
pub fn build_concat_list(segments: &[Segment], source: &str) -> String {
    let mut s = String::new();
    for seg in segments {
        s.push_str("file '");
        s.push_str(source);
        s.push_str("'\n");
        s.push_str(&format!("inpoint {:.3}\n", seg.start));
        s.push_str(&format!("outpoint {:.3}\n", seg.end));
    }
    s
}

/// Résultat de la construction du filtre de découpe.
#[derive(Debug, Clone, PartialEq)]
pub struct CutFilter {
    /// Chaîne `-filter_complex` complète.
    pub filter_complex: String,
    /// Étiquette de sortie vidéo à mapper (ex. `[vout]` ou `[vc]`).
    pub video_label: String,
    /// Étiquette de sortie audio à mapper, si la source a de l'audio.
    pub audio_label: Option<String>,
}

/// Construit le `filter_complex` de découpe : un `trim`/`atrim` par segment,
/// puis `concat`. Approche fiable (le concat demuxer avec `inpoint`/`outpoint`
/// est imprécis : il ignore souvent le `inpoint`). Fonction pure (testable).
///
/// `resolution` = (largeur, hauteur) cible ; avec `keep_ratio`, seule la
/// largeur est imposée (hauteur déduite, paire). `fps` = FPS cible.
pub fn build_cut_filter(
    segments: &[Segment],
    has_audio: bool,
    resolution: Option<(u32, u32)>,
    keep_ratio: bool,
    fps: Option<u32>,
    gpu: GpuBackend,
) -> CutFilter {
    let n = segments.len();
    let mut parts: Vec<String> = Vec::new();

    for (i, seg) in segments.iter().enumerate() {
        let s = seg.start;
        let e = seg.end;
        parts.push(format!(
            "[0:v]trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[v{i}]"
        ));
        if has_audio {
            parts.push(format!(
                "[0:a]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[a{i}]"
            ));
        }
    }

    // Concat de tous les segments : entrées INTERCALÉES par segment
    // ([v0][a0][v1][a1]…). `concat` avec `v=1:a=1` attend les flux dans cet
    // ordre — « toutes les vidéos puis tous les audio » provoque
    // « Media type mismatch » sur les pads d'entrée.
    let mut concat_inputs: Vec<String> = Vec::new();
    for i in 0..n {
        concat_inputs.push(format!("[v{i}]"));
        if has_audio {
            concat_inputs.push(format!("[a{i}]"));
        }
    }
    let a_flag = if has_audio { 1 } else { 0 };
    let concat_out = if has_audio { "[vc][ac]" } else { "[vc]" };
    parts.push(format!(
        "{}concat=n={n}:v=1:a={a_flag}{concat_out}",
        concat_inputs.join("")
    ));

    // Chaîne vidéo finale (mise à l'échelle + FPS) si demandée.
    let mut vfilters: Vec<String> = Vec::new();
    if let Some((w, h)) = resolution {
        if let Some(f) = scale_filter_for(w, Some(h), keep_ratio, gpu) {
            vfilters.push(f);
        }
    }
    if let Some(f) = fps {
        vfilters.push(format!("fps={f}"));
    }

    let video_label = if vfilters.is_empty() {
        "[vc]".to_string()
    } else {
        parts.push(format!("[vc]{}[vout]", vfilters.join(",")));
        "[vout]".to_string()
    };

    let audio_label = if has_audio { Some("[ac]".to_string()) } else { None };

    CutFilter {
        filter_complex: parts.join(";"),
        video_label,
        audio_label,
    }
}

/// Vérifie que ffmpeg et ffprobe sont disponibles.
pub fn tools_available() -> (bool, bool) {
    let ff = Command::new("ffmpeg").arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    let fp = Command::new("ffprobe").arg("-version").output().map(|o| o.status.success()).unwrap_or(false);
    (ff, fp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_ratio() {
        assert!((parse_ratio("30000/1001") - 29.97).abs() < 0.01);
        assert!((parse_ratio("25") - 25.0).abs() < 0.001);
        assert!((parse_ratio("0/0") - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_probe() {
        let text = "codec_type=video\ncodec_name=h264\nwidth=1920\nheight=1080\nr_frame_rate=30000/1001\ncodec_type=audio\ncodec_name=aac\nduration=12.5\nsize=3025948\nbit_rate=2000000\n";
        let p = parse_probe(text).unwrap();
        assert_eq!(p.width, 1920);
        assert_eq!(p.height, 1080);
        assert!((p.fps - 29.97).abs() < 0.01);
        assert_eq!(p.video_codec, "h264");
        assert_eq!(p.audio_codec, "aac");
        assert!((p.duration_s - 12.5).abs() < 0.001);
        assert_eq!(p.size_bytes, 3025948);
    }

    /// Régression : ffprobe 7.x émet `codec_name=` AVANT `codec_type=` dans
    /// chaque bloc. Avant le correctif, `audio_codec` restait vide et la
    /// découpe supprimait la piste audio.
    #[test]
    fn test_parse_probe_ffprobe7_name_before_type() {
        let text = "codec_name=h264\ncodec_type=video\nwidth=640\nheight=480\nr_frame_rate=25/1\navg_frame_rate=25/1\ncodec_name=aac\ncodec_type=audio\nr_frame_rate=0/0\navg_frame_rate=0/0\nduration=12.000000\nsize=420496\nbit_rate=280330\n";
        let p = parse_probe(text).unwrap();
        assert_eq!(p.video_codec, "h264");
        assert_eq!(p.audio_codec, "aac");
        assert_eq!(p.width, 640);
        assert_eq!(p.height, 480);
        assert!((p.fps - 25.0).abs() < 0.001);
        assert!((p.duration_s - 12.0).abs() < 0.001);
        assert_eq!(p.size_bytes, 420496);
        assert_eq!(p.bitrate_bps, 280330);
    }

    /// Format `-of default` avec wrappers `[STREAM]`/`[FORMAT]` (celui
    /// réellement produit par l'app depuis le correctif).
    #[test]
    fn test_parse_probe_wrapped_sections() {
        let text = "[STREAM]\ncodec_name=h264\ncodec_type=video\nwidth=1280\nheight=720\nr_frame_rate=30000/1001\navg_frame_rate=30000/1001\n[/STREAM]\n[STREAM]\ncodec_name=aac\ncodec_type=audio\nr_frame_rate=0/0\navg_frame_rate=0/0\n[/STREAM]\n[FORMAT]\nduration=30.500000\nsize=5120000\nbit_rate=1344000\n[/FORMAT]\n";
        let p = parse_probe(text).unwrap();
        assert_eq!(p.video_codec, "h264");
        assert_eq!(p.audio_codec, "aac");
        assert_eq!(p.width, 1280);
        assert_eq!(p.height, 720);
        assert!((p.fps - 29.97).abs() < 0.01);
        assert!((p.duration_s - 30.5).abs() < 0.001);
        assert_eq!(p.size_bytes, 5120000);
        assert_eq!(p.bitrate_bps, 1344000);
    }

    /// Régression « 90000 FPS » : vignette annexée (`attached_pic`, ex. pochette
    /// mjpeg) listée par ffprobe comme un flux vidéo ordinaire APRÈS la vidéo
    /// principale — ses valeurs (90000/1) écrasaient FPS et résolution.
    #[test]
    fn test_parse_probe_attached_pic_does_not_override() {
        let text = "[STREAM]\ncodec_name=vp9\ncodec_type=video\nwidth=1280\nheight=720\nr_frame_rate=30/1\navg_frame_rate=30/1\n[/STREAM]\n[STREAM]\ncodec_name=aac\ncodec_type=audio\n[/STREAM]\n[STREAM]\ncodec_name=mjpeg\ncodec_type=video\nwidth=1280\nheight=720\nr_frame_rate=90000/1\navg_frame_rate=90000/1\n[/STREAM]\n[FORMAT]\nduration=1375.526893\nsize=89430383\nbit_rate=520122\n[/FORMAT]\n";
        let p = parse_probe(text).unwrap();
        assert_eq!(p.width, 1280);
        assert_eq!(p.height, 720);
        assert!((p.fps - 30.0).abs() < 0.001);
        assert_eq!(p.video_codec, "vp9");
        assert_eq!(p.audio_codec, "aac");
    }

    /// Fichier sans piste audio : `audio_codec` reste vide (la découpe ne
    /// doit alors pas émettre d'`atrim`).
    #[test]
    fn test_parse_probe_video_only() {
        let text = "[STREAM]\ncodec_name=h264\ncodec_type=video\nwidth=640\nheight=360\nr_frame_rate=25/1\n[/STREAM]\n[FORMAT]\nduration=5.0\n[/FORMAT]\n";
        let p = parse_probe(text).unwrap();
        assert_eq!(p.video_codec, "h264");
        assert!(p.audio_codec.is_empty());
    }

    #[test]
    fn test_parse_probe_no_video() {
        let text = "codec_type=audio\ncodec_name=aac\nduration=5.0\n";
        assert!(parse_probe(text).is_none());
    }

    #[test]
    fn test_target_bitrate() {
        // 10 Mo en 10 s, audio 128k -> ~(10*8*0.95 - 1.28) Mbit / 10s
        let bps = target_video_bitrate(10_000_000, 10.0, 128);
        assert!(bps > 0);
        // Vérifie l'ordre de grandeur : ~7.6 Mb/s
        assert!(bps > 6_000_000 && bps < 9_000_000, "bps={}", bps);
    }

    #[test]
    fn test_target_bitrate_zero_duration() {
        assert_eq!(target_video_bitrate(10_000_000, 0.0, 128), 0);
    }

    /// Régression « 20 Mo demandés → 199 Mo produits » : sur une longue
    /// durée, l'audio choisi peut dépasser le budget cible ; le débit
    /// vidéo calculé devenait 0 (« pas de cible » → qualité libre).
    /// `audio_kbps_for_target` doit le ramener sous le budget.
    #[test]
    fn test_audio_kbps_for_target_long_video_tiny_goal() {
        // Cas réel : 1375 s, cible 20 Mo, audio 128 kb/s → budget audio
        // maximal = 152 Mbit * 0.5 / 1375 s ≈ 55 kb/s.
        let kb = audio_kbps_for_target(20_000_000, 1375.5, 128);
        assert!(kb > 0 && kb < 128, "kb={}", kb);
        // Avec ce débit, la cible redevient atteignable (débit vidéo > 0).
        let bps = target_video_bitrate(20_000_000, 1375.5, kb);
        assert!(bps > 0, "bps={}", bps);
    }

    #[test]
    fn test_audio_kbps_for_target_ample_goal_unchanged() {
        // Cible large : l'audio choisi tient, on le conserve tel quel.
        assert_eq!(audio_kbps_for_target(500_000_000, 60.0, 128), 128);
    }

    #[test]
    fn test_audio_kbps_for_target_impossible() {
        // Cible minuscule pour une durée interminable : inatteignable.
        assert_eq!(audio_kbps_for_target(100_000, 100_000.0, 128), 0);
        assert_eq!(audio_kbps_for_target(20_000_000, 0.0, 128), 0);
    }

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(65.0), "01:05");
        assert_eq!(format_duration(3661.0), "01:01:01");
        assert_eq!(format_duration(9.5), "00:09");
    }

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(500), "500 o");
        assert_eq!(format_size(2048), "2.0 Ko");
        assert_eq!(format_size(10_485_760), "10.0 Mo");
    }

    #[test]
    fn test_format_bitrate() {
        assert_eq!(format_bitrate(1500_000), "1.5 Mb/s");
        assert_eq!(format_bitrate(500_000), "500 kb/s");
    }

    #[test]
    fn test_build_concat_list() {
        let segs = vec![
            Segment { start: 1.0, end: 4.0 },
            Segment { start: 8.0, end: 11.0 },
        ];
        let list = build_concat_list(&segs, "source.mp4");
        assert!(list.contains("file 'source.mp4'"));
        assert!(list.contains("inpoint 1.000"));
        assert!(list.contains("outpoint 4.000"));
        assert!(list.contains("inpoint 8.000"));
        assert!(list.contains("outpoint 11.000"));
    }

    #[test]
    fn test_build_cut_filter_single_with_audio() {
        let segs = vec![Segment { start: 2.0, end: 5.0 }];
        let f = build_cut_filter(&segs, true, None, true, None, GpuBackend::Cpu);
        assert!(f.filter_complex.contains("[0:v]trim=start=2.000:end=5.000,setpts=PTS-STARTPTS[v0]"));
        assert!(f.filter_complex.contains("[0:a]atrim=start=2.000:end=5.000,asetpts=PTS-STARTPTS[a0]"));
        // Entrées intercalées par segment : [v0][a0]concat=…
        assert!(f.filter_complex.contains("[v0][a0]concat=n=1:v=1:a=1[vc][ac]"));
        assert_eq!(f.video_label, "[vc]");
        assert_eq!(f.audio_label, Some("[ac]".to_string()));
    }

    /// Régression : avec plusieurs segments ET audio, les entrées du concat
    /// doivent être intercalées ([v0][a0][v1][a1]) — sinon ffmpeg refuse
    /// (« Media type mismatch »). Bug qui cassait aussi la découpe
    /// multi-segments avec son.
    #[test]
    fn test_build_cut_filter_two_segments_with_audio_interleaved() {
        let segs = vec![
            Segment { start: 1.0, end: 3.0 },
            Segment { start: 4.0, end: 5.5 },
        ];
        let f = build_cut_filter(&segs, true, None, true, None, GpuBackend::Cpu);
        assert!(
            f.filter_complex
                .contains("[v0][a0][v1][a1]concat=n=2:v=1:a=1[vc][ac]"),
            "filtre : {}",
            f.filter_complex
        );
    }

    #[test]
    fn test_build_cut_filter_two_segments_no_audio() {
        let segs = vec![
            Segment { start: 0.0, end: 3.0 },
            Segment { start: 6.0, end: 9.0 },
        ];
        let f = build_cut_filter(&segs, false, None, true, None, GpuBackend::Cpu);
        assert!(f.filter_complex.contains("[v0][v1]concat=n=2:v=1:a=0[vc]"));
        assert!(!f.filter_complex.contains("atrim"));
        assert_eq!(f.video_label, "[vc]");
        assert_eq!(f.audio_label, None);
    }

    #[test]
    fn test_build_cut_filter_with_scale_and_fps() {
        let segs = vec![Segment { start: 1.0, end: 4.0 }];
        // Ratio conservé : seule la largeur est imposée.
        let f = build_cut_filter(&segs, true, Some((640, 360)), true, Some(24), GpuBackend::Cpu);
        assert!(f.filter_complex.contains("[vc]scale=640:-2,fps=24[vout]"));
        assert_eq!(f.video_label, "[vout]");
        assert_eq!(f.audio_label, Some("[ac]".to_string()));
        // Sans ratio : boîte exacte.
        let f = build_cut_filter(&segs, true, Some((640, 360)), false, None, GpuBackend::Cpu);
        assert!(f.filter_complex.contains("[vc]scale=640:360[vout]"));
    }

    #[test]
    fn test_build_cut_filter_vaapi_scale() {
        let segs = vec![Segment { start: 1.0, end: 4.0 }];
        // VAAPI : scale_vaapi avec dimensions explicites (pas de -2).
        let f = build_cut_filter(&segs, true, Some((1280, 720)), true, None, GpuBackend::Vaapi);
        assert!(f.filter_complex.contains("[vc]scale_vaapi=1280:720[vout]"));
        // VAAPI sans hauteur explicite : pas de mise à l'échelle possible.
        let f = build_cut_filter(&segs, true, None, true, None, GpuBackend::Vaapi);
        assert_eq!(f.video_label, "[vc]");
    }

    #[test]
    fn test_cut_encode_cmd_cpu_with_bitrate() {
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            resolution: None,
            keep_ratio: true,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Cpu,
        };
        let segs = [Segment { start: 1.0, end: 3.0 }];
        let cmd = build_cut_encode_cmd_with_bitrate(&opts, 2_000_000, &segs, true);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let j = args.join(" ");
        // Découpe : trim + atrim (audio présente), mappages explicites.
        assert!(j.contains("trim=start=1.000:end=3.000"));
        assert!(j.contains("atrim=start=1.000:end=3.000"));
        assert!(args.windows(2).any(|w| w == ["-map", "[vc]"]));
        assert!(args.windows(2).any(|w| w == ["-map", "[ac]"]));
        // Débit cible + preset CPU + audio ré-encodé.
        assert!(args.windows(2).any(|w| w == ["-b:v", "2000k"]));
        assert!(args.windows(2).any(|w| w == ["-preset", "medium"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "aac"]));
        assert!(args.windows(2).any(|w| w == ["-b:a", "128k"]));
        // Pas de -vf (le filter_complex fait tout), pas d'accélération GPU.
        assert!(!args.contains(&"-vf".to_string()));
        assert!(!args.contains(&"-hwaccel".to_string()));
    }

    #[test]
    fn test_cut_encode_cmd_no_audio() {
        // Source sans piste audio : pas d'atrim, pas de [ac], pas de -c:a.
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            resolution: Some((640, 480)),
            keep_ratio: true,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Cpu,
        };
        let segs = [Segment { start: 0.0, end: 2.0 }];
        let cmd = build_cut_encode_cmd_with_bitrate(&opts, 0, &segs, false);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let j = args.join(" ");
        assert!(j.contains("scale=640:-2"));
        assert!(!j.contains("atrim"));
        assert!(!args.windows(2).any(|w| w == ["-map", "[ac]"]));
        assert!(!args.contains(&"-c:a".to_string()));
        // Débit 0 (pas de taille cible) : pas de -b:v.
        assert!(!args.contains(&"-b:v".to_string()));
    }

    #[test]
    fn test_cut_encode_cmd_vaapi() {
        // GPU : hwaccel en tête, échelle sur surfaces GPU, débit ciblé.
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            resolution: Some((1280, 720)),
            keep_ratio: true,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Vaapi,
        };
        let segs = [Segment { start: 0.0, end: 2.0 }];
        let cmd = build_cut_encode_cmd_with_bitrate(&opts, 1_500_000, &segs, true);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        let j = args.join(" ");
        assert!(args.windows(2).any(|w| w == ["-hwaccel", "vaapi"]));
        assert!(j.contains("scale_vaapi=1280:720"));
        assert!(args.windows(2).any(|w| w == ["-b:v", "1500k"]));
        // Pas de -preset (option libx264).
        assert!(!args.contains(&"-preset".to_string()));
    }

    #[test]
    fn test_gpu_backend_from_label() {
        assert_eq!(GpuBackend::from_label("CPU (libx264)"), GpuBackend::Cpu);
        assert_eq!(GpuBackend::from_label("VAAPI (AMD/Intel)"), GpuBackend::Vaapi);
        assert_eq!(GpuBackend::from_label("NVENC (NVIDIA)"), GpuBackend::Nvenc);
        assert_eq!(GpuBackend::from_label("QSV (Intel)"), GpuBackend::Qsv);
        assert_eq!(GpuBackend::from_label(""), GpuBackend::Cpu);
    }

    #[test]
    fn test_encode_cmd_cpu_unchanged() {
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            resolution: Some((1280, 720)),
            keep_ratio: true,
            fps: Some(30),
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Cpu,
        };
        let cmd = build_encode_cmd_with_bitrate(&opts, 1_500_000);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(!args.contains(&"h264_vaapi".to_string()));
        assert!(args.windows(2).any(|w| w == ["-c:v", "libx264"]));
        assert!(args.windows(2).any(|w| w == ["-vf", "scale=1280:-2,fps=30"]));
        assert!(args.windows(2).any(|w| w == ["-b:v", "1500k"]));
        assert!(args.windows(2).any(|w| w == ["-maxrate", "2250k"]));
    }

    #[test]
    fn test_encode_cmd_vaapi() {
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.mp4".into(),
            resolution: Some((1920, 1080)),
            keep_ratio: false,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Vaapi,
        };
        let cmd = build_encode_cmd_with_bitrate(&opts, 2_000_000);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        // Décodage + sortie décodeur sur le GPU.
        assert!(args.windows(2).any(|w| w == ["-hwaccel", "vaapi"]));
        assert!(args.windows(2).any(|w| w == ["-hwaccel_output_format", "vaapi"]));
        // Échelle sur surfaces GPU, encodeur h264_vaapi, VBR imposé.
        assert!(args.windows(2).any(|w| w == ["-vf", "scale_vaapi=1920:1080"]));
        assert!(args.windows(2).any(|w| w == ["-c:v", "h264_vaapi"]));
        assert!(args.windows(2).any(|w| w == ["-rc_mode", "VBR"]));
        assert!(args.windows(2).any(|w| w == ["-b:v", "2000k"]));
        // Pas de -preset (option libx264).
        assert!(!args.contains(&"-preset".to_string()));
    }

    #[test]
    fn test_encode_cmd_nvenc_qsv() {
        for (gpu, enc) in [
            (GpuBackend::Nvenc, "h264_nvenc"),
            (GpuBackend::Qsv, "h264_qsv"),
        ] {
            let opts = EncodeOptions {
                input: "in.mp4".into(),
                output: "out.mp4".into(),
                resolution: None,
                keep_ratio: true,
                fps: Some(25),
                audio_kbps: 128,
                preset: "medium".into(),
                gpu,
            };
            let cmd = build_encode_cmd_with_bitrate(&opts, 0);
            let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
            assert!(args.windows(2).any(|w| w == ["-c:v", enc]), "{enc}");
            // Débit libre : pas de -b:v.
            assert!(!args.contains(&"-b:v".to_string()));
            // Décodage logiciel : pas de -hwaccel.
            assert!(!args.contains(&"-hwaccel".to_string()));
            // Filtre fps conservé (décodage CPU).
            assert!(args.windows(2).any(|w| w == ["-vf", "fps=25"]));
        }
    }

    #[test]
    fn test_scale_filter() {
        assert_eq!(scale_filter(1280, Some(720), true), "scale=1280:-2");
        assert_eq!(scale_filter(1280, Some(720), false), "scale=1280:720");
        assert_eq!(scale_filter(1280, None, false), "scale=1280:-2");
    }

    #[test]
    fn test_segment_duration() {
        let s = Segment { start: 2.0, end: 5.0 };
        assert!((s.duration() - 3.0).abs() < 0.001);
        let inv = Segment { start: 5.0, end: 2.0 };
        assert_eq!(inv.duration(), 0.0);
    }

    #[test]
    fn test_output_is_webm() {
        assert!(output_is_webm("/tmp/out.webm"));
        assert!(output_is_webm("out.WEBM"));
        assert!(!output_is_webm("/tmp/out.mp4"));
        assert!(!output_is_webm("sans_extension"));
    }

    #[test]
    fn test_codec_fits() {
        // Vidéos : copiables dans mp4/mkv, pas dans webm/avi.
        assert!(video_codec_fits("h264", "mp4"));
        assert!(video_codec_fits("hevc", "mkv"));
        assert!(video_codec_fits("vp9", "webm"));
        assert!(video_codec_fits("av1", "webm"));
        assert!(!video_codec_fits("h264", "webm"));
        assert!(!video_codec_fits("vp9", "avi"));
        assert!(!video_codec_fits("h264", "inconnu"));
        // Audios : webm n'accepte qu'Opus/Vorbis.
        assert!(audio_codec_fits("aac", "mp4"));
        assert!(audio_codec_fits("opus", "webm"));
        assert!(audio_codec_fits("vorbis", "webm"));
        assert!(!audio_codec_fits("aac", "webm"));
        assert!(!audio_codec_fits("opus", "avi"));
        assert!(!audio_codec_fits("flac", "ts"));
    }

    #[test]
    fn test_encode_cmd_webm_vp9_opus() {
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.webm".into(),
            resolution: Some((1280, 720)),
            keep_ratio: true,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            // Moteur GPU demandé : WebM impose le logiciel (VP9/Opus).
            gpu: GpuBackend::Vaapi,
        };
        let cmd = build_encode_cmd_with_bitrate(&opts, 1_000_000);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["-c:v", "libvpx-vp9"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "libopus"]));
        assert!(args.windows(2).any(|w| w == ["-b:v", "1000k"]));
        // Ni hwaccel GPU, ni preset x264 (libvpx ne le connaît pas).
        assert!(!args.contains(&"-hwaccel".to_string()));
        assert!(!args.contains(&"-preset".to_string()));
        // Échelle logicielle (frames système, pas de surfaces GPU).
        assert!(args.windows(2).any(|w| w == ["-vf", "scale=1280:-2"]));
    }

    #[test]
    fn test_cut_encode_cmd_webm() {
        let opts = EncodeOptions {
            input: "in.mp4".into(),
            output: "out.webm".into(),
            resolution: None,
            keep_ratio: true,
            fps: None,
            audio_kbps: 128,
            preset: "medium".into(),
            gpu: GpuBackend::Cpu,
        };
        let segs = [Segment { start: 1.0, end: 3.0 }];
        let cmd = build_cut_encode_cmd_with_bitrate(&opts, 0, &segs, true);
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.windows(2).any(|w| w == ["-c:v", "libvpx-vp9"]));
        assert!(args.windows(2).any(|w| w == ["-c:a", "libopus"]));
        // Débit libre (0) : pas de -b:v.
        assert!(!args.contains(&"-b:v".to_string()));
    }
}