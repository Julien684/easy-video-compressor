#pragma once

// Bridge minimal pour afficher une image dans un QLabel.
// qtrs 0.5.9 n'expose pas QLabel::setPixmap ; cette fonction pont le manque
// sans dépendre de Qt Multimedia.
//
// NOTE : cxx mappe le type Rust `String` vers `rust::String` (PAS std::string).
// Le pointeur C++ est passé en `uintptr_t` car cxx ne supporte pas
// `*mut c_void` dans un bridge.

#include <QLabel>
#include <QPixmap>
#include <QString>
#include <rust/cxx.h>
#include <cstdint>

inline void label_show_image(uintptr_t label, rust::String path, int max_w, int max_h) {
    auto* l = reinterpret_cast<QLabel*>(label);
    if (!l) {
        return;
    }
    const QString qpath = QString::fromUtf8(path.data(), static_cast<qsizetype>(path.size()));
    QPixmap px(qpath);
    if (px.isNull()) {
        l->setText(QString::fromUtf8("Image illisible : ") + qpath);
        return;
    }
    if (max_w > 0 && max_h > 0) {
        px = px.scaled(max_w, max_h, Qt::KeepAspectRatio, Qt::SmoothTransformation);
    }
    l->setPixmap(px);
}