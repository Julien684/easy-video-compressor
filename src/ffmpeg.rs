//! Moteur ffmpeg : sonde, débit cible, ré-encodage et découpe.
//!
//! Tout passe par les binaires `ffmpeg` / `ffprobe` du système. Aucune
//! dépendance externe. Les fonctions pures (calculs, formatage) sont
//! testables sans GUI ; les fonctions qui lancent des processus sont
//! minces et testables via un `--selftest` CLI.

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
                "-of", "default=noprint_wrappers=1",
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
pub fn parse_probe(text: &str) -> Option<Probe> {
    let mut p = Probe::default();
    let mut have_video = false;
    let mut have_audio = false;
    for line in text.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("duration=") {
            p.duration_s = v.parse().unwrap_or(0.0);
        } else if let Some(v) = line.strip_prefix("size=") {
            p.size_bytes = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("bit_rate=") {
            p.bitrate_bps = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("codec_type=") {
            match v {
                "video" => have_video = true,
                "audio" => have_audio = true,
                _ => {}
            }
        } else if let Some(v) = line.strip_prefix("codec_name=") {
            // Le premier codec_name est la vidéo (ffmpeg liste la vidéo d'abord).
            if have_video && p.video_codec.is_empty() {
                p.video_codec = v.to_string();
            } else if have_audio && p.audio_codec.is_empty() {
                p.audio_codec = v.to_string();
            }
        } else if let Some(v) = line.strip_prefix("width=") {
            p.width = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("height=") {
            p.height = v.parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("r_frame_rate=") {
            let f = parse_ratio(v);
            if f > 0.0 {
                p.fps = f;
            }
        } else if let Some(v) = line.strip_prefix("avg_frame_rate=") {
            if p.fps <= 0.0 {
                p.fps = parse_ratio(v);
            }
        }
    }
    if !have_video {
        return None;
    }
    Some(p)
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

/// Construit la commande ffmpeg avec un débit vidéo cible explicite.
/// `video_bitrate_bps = 0` → débit libre (qualité constante, CRF par défaut).
pub fn build_encode_cmd_with_bitrate(opts: &EncodeOptions, video_bitrate_bps: u64) -> Command {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-hide_banner", "-loglevel", "error", "-progress", "pipe:1", "-stats", "-i"]);
    cmd.arg(&opts.input);

    let mut filters: Vec<String> = Vec::new();
    if let Some((w, h)) = opts.resolution {
        filters.push(scale_filter(w, Some(h), opts.keep_ratio));
    }
    if let Some(fps) = opts.fps {
        filters.push(format!("fps={}", fps));
    }
    if !filters.is_empty() {
        cmd.args(["-vf", &filters.join(",")]);
    }

    cmd.args(["-c:v", "libx264", "-preset", &opts.preset]);
    if video_bitrate_bps > 0 {
        cmd.args(["-b:v", &format!("{}k", video_bitrate_bps / 1000)]);
        cmd.args(["-maxrate", &format!("{}k", (video_bitrate_bps * 3 / 2) / 1000)]);
        cmd.args(["-bufsize", &format!("{}k", (video_bitrate_bps * 2) / 1000)]);
    }

    cmd.args(["-c:a", "aac", "-b:a", &format!("{}k", opts.audio_kbps)]);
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
) -> CutFilter {
    let n = segments.len();
    let mut parts: Vec<String> = Vec::new();
    let mut vlabels: Vec<String> = Vec::new();
    let mut alabels: Vec<String> = Vec::new();

    for (i, seg) in segments.iter().enumerate() {
        let s = seg.start;
        let e = seg.end;
        parts.push(format!(
            "[0:v]trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[v{i}]"
        ));
        vlabels.push(format!("[v{i}]"));
        if has_audio {
            parts.push(format!(
                "[0:a]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[a{i}]"
            ));
            alabels.push(format!("[a{i}]"));
        }
    }

    // Concat de tous les segments.
    let mut concat_inputs: Vec<String> = vlabels.clone();
    if has_audio {
        concat_inputs.extend(alabels.clone());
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
        vfilters.push(scale_filter(w, Some(h), keep_ratio));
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
        let f = build_cut_filter(&segs, true, None, true, None);
        assert!(f.filter_complex.contains("[0:v]trim=start=2.000:end=5.000,setpts=PTS-STARTPTS[v0]"));
        assert!(f.filter_complex.contains("[0:a]atrim=start=2.000:end=5.000,asetpts=PTS-STARTPTS[a0]"));
        assert!(f.filter_complex.contains("concat=n=1:v=1:a=1[vc][ac]"));
        assert_eq!(f.video_label, "[vc]");
        assert_eq!(f.audio_label, Some("[ac]".to_string()));
    }

    #[test]
    fn test_build_cut_filter_two_segments_no_audio() {
        let segs = vec![
            Segment { start: 0.0, end: 3.0 },
            Segment { start: 6.0, end: 9.0 },
        ];
        let f = build_cut_filter(&segs, false, None, true, None);
        assert!(f.filter_complex.contains("[v0][v1]concat=n=2:v=1:a=0[vc]"));
        assert!(!f.filter_complex.contains("atrim"));
        assert_eq!(f.video_label, "[vc]");
        assert_eq!(f.audio_label, None);
    }

    #[test]
    fn test_build_cut_filter_with_scale_and_fps() {
        let segs = vec![Segment { start: 1.0, end: 4.0 }];
        // Ratio conservé : seule la largeur est imposée.
        let f = build_cut_filter(&segs, true, Some((640, 360)), true, Some(24));
        assert!(f.filter_complex.contains("[vc]scale=640:-2,fps=24[vout]"));
        assert_eq!(f.video_label, "[vout]");
        assert_eq!(f.audio_label, Some("[ac]".to_string()));
        // Sans ratio : boîte exacte.
        let f = build_cut_filter(&segs, true, Some((640, 360)), false, None);
        assert!(f.filter_complex.contains("[vc]scale=640:360[vout]"));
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
}