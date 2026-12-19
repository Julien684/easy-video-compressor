//! Bridge C++ minimal : affichage d'image dans un QLabel + lecteur vidéo
//! embarqué (Qt Multimedia).
//!
//! qtrs 0.5.9 ne fournit ni QLabel::setPixmap ni Qt Multimedia. Ces fonctions
//! pontent les manques pour l'aperçu et le lecteur de l'onglet « Couper ».
//! Le pointeur est passé en `usize` pour éviter tout type opaque concurrent
//! avec ceux du bridge de qtrs.

#[cxx::bridge]
pub mod qtbridge {
    unsafe extern "C++" {
        include!("evc_bridge.h");

        /// Crée un QVideoWidget autonome (pointeur opaque).
        fn video_widget_create() -> usize;

        /// Installe le QVideoWidget `vw` dans le widget conteneur `container`.
        fn embed_video_widget(container: usize, vw: usize);

        /// Crée le lecteur avec le QVideoWidget `vw` ; renvoie la poignée
        /// opaque (0 en cas d'échec).
        fn player_create(vw: usize) -> usize;

        #[allow(dead_code)]
        fn player_free(h: usize);
        fn player_open(h: usize, path: String);
        fn player_play(h: usize);
        fn player_pause(h: usize);
        fn player_stop(h: usize);
        /// Position courante (ms).
        fn player_position(h: usize) -> i64;
        /// Durée totale (ms), 0 si aucun média.
        fn player_duration(h: usize) -> i64;
        fn player_seek(h: usize, ms: i64);
        /// Volume 0.0 .. 1.0.
        fn player_set_volume(h: usize, v: f64);
        /// 1 si en lecture, 0 sinon.
        fn player_is_playing(h: usize) -> i32;

        /// Crée la barre des segments à conserver (bandeau vert au-dessus du
        /// slider de position, onglet Couper) et l'embarque dans le widget
        /// conteneur `container`. Renvoie la poignée opaque.
        fn segment_bar_create(container: usize) -> usize;

        /// Met à jour les segments : bornes [début, fin, …] en ms + durée du
        /// média (ms).
        fn segment_bar_set(h: usize, bounds_ms: &[f64], duration_ms: f64);

        /// Marqueur de position de lecture (ms).
        fn segment_bar_set_position(h: usize, pos_ms: f64);

        /// Installe le guard de fermeture : avertissement + annulation de la
        /// fermeture si une tâche ffmpeg est en cours. `busy_fn` / `cancel_fn`
        /// sont des pointeurs de fonction bruts (les Arc restent vivants
        /// côté Rust). Retourne 1 si installé.
        fn install_close_guard(busy_fn: usize, cancel_fn: usize) -> i32;

        /// Installe le filtre glisser-déposer sur la fenêtre `w` ; `drop_fn`
        /// est un `extern "C" fn(usize)` appelé dans le thread UI avec le
        /// chemin du fichier déposé (pointeur C, UTF-8, valide pendant
        /// l'appel). Retourne 1 si installé.
        fn install_drop_filter(w: usize, drop_fn: usize) -> i32;
    }
}