//! Bridge C++ minimal : affichage d'image dans un QLabel.
//!
//! qtrs 0.5.9 ne fournit ni QLabel::setPixmap ni Qt Multimedia. Cette fonction
//! unique suffit pour l'aperçu image par image de l'onglet « Couper ».
//! Le pointeur est passé en `void*` pour éviter tout type opaque concurrent
//! avec ceux du bridge de qtrs.

#[cxx::bridge]
pub mod qtbridge {
    unsafe extern "C++" {
        include!("evc_bridge.h");

        /// Affiche `path` (image) dans le QLabel `label` (pointeur passé en
        /// usize car cxx ne supporte pas `*mut c_void`), en respectant
        /// l'encadrement `max_w` x `max_h` (ratio conservé).
        fn label_show_image(label: usize, path: String, max_w: i32, max_h: i32);
    }
}