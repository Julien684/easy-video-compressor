fn main() {
    // Chemins d'en-têtes Qt6 (Debian multiarch, avec replis).
    let candidates = [
        "/usr/include/x86_64-linux-gnu/qt6",
        "/usr/include/qt6",
        "/usr/local/include/qt6",
    ];
    let mut builder = cxx_build::bridge("src/qtbridge.rs");
    let mut found = false;
    for base in candidates {
        if std::path::Path::new(base).exists() {
            builder.include(base);
            builder.include(&format!("{}/QtWidgets", base));
            builder.include(&format!("{}/QtGui", base));
            builder.include(&format!("{}/QtCore", base));
            builder.include(&format!("{}/QtMultimedia", base));
            builder.include(&format!("{}/QtMultimediaWidgets", base));
            found = true;
            break;
        }
    }
    if !found {
        println!("cargo:warning=Aucun dossier d'en-têtes Qt6 trouvé ; le bridge pourrait échouer.");
    }
    builder.std("c++17");
    // Le .cc généré fait `#include "evc_bridge.h"` : le header n'est pas
    // copié par cxx-build, il doit être trouvable via -I (comme qtrs le fait
    // avec `build.include("src/cpp")`).
    builder.include("src");
    builder.compile("evc_qtbridge");
    println!("cargo:rerun-if-changed=src/evc_bridge.h");

    println!("cargo:rustc-link-lib=Qt6Widgets");
    println!("cargo:rustc-link-lib=Qt6Gui");
    println!("cargo:rustc-link-lib=Qt6Core");
    println!("cargo:rustc-link-lib=Qt6Multimedia");
    println!("cargo:rustc-link-lib=Qt6MultimediaWidgets");
}