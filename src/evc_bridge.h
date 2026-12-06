#pragma once

// Bridge minimal pour l'UI Easy Video Compressor : lecteur vidéo embarqué
// (Qt Multimedia). qtrs 0.5.9 n'expose pas Qt Multimedia ; ces fonctions
// pontent ce manque sans dépendre de qtrs.
//
// NOTE : cxx mappe le type Rust `String` vers `rust::String` (PAS std::string).
// Le pointeur C++ est passé en `uintptr_t` car cxx ne supporte pas
// `*mut c_void` dans un bridge.

#include <QMediaPlayer>
#include <QAudioOutput>
#include <QVideoWidget>
#include <QString>
#include <QVBoxLayout>
#include <QWidget>
#include <rust/cxx.h>
#include <cstdint>

// ---------------------------------------------------------------------------
// Lecteur vidéo embarqué (onglet « Couper ») : QMediaPlayer + QAudioOutput +
// QVideoWidget. Toutes les fonctions sont synchrones et ne doivent être
// appelées que depuis le thread UI (comme Qt l'exige).
// ---------------------------------------------------------------------------

struct EvcPlayer {
    QMediaPlayer* player = nullptr;
    QAudioOutput* audio = nullptr;
};

/// Crée un QVideoWidget autonome (à embarquer via embed_video_widget).
inline uintptr_t video_widget_create() {
    auto* w = new QVideoWidget();
    w->setAspectRatioMode(Qt::KeepAspectRatio);
    w->setMinimumSize(480, 270);
    return reinterpret_cast<uintptr_t>(w);
}

/// Installe `vw` dans le layout du widget conteneur `container`.
inline void embed_video_widget(uintptr_t container, uintptr_t vw) {
    auto* c = reinterpret_cast<QWidget*>(container);
    auto* v = reinterpret_cast<QVideoWidget*>(vw);
    if (!c || !v) {
        return;
    }
    auto* lay = new QVBoxLayout(c);
    lay->setContentsMargins(0, 0, 0, 0);
    lay->addWidget(v);
}

/// Crée le lecteur (média + sortie audio + sortie vidéo) et renvoie sa
/// poignée opaque (0 en cas d'échec).
inline uintptr_t player_create(uintptr_t vw) {
    auto* p = new EvcPlayer();
    p->audio = new QAudioOutput();
    p->audio->setVolume(1.0f);
    p->player = new QMediaPlayer();
    p->player->setAudioOutput(p->audio);
    p->player->setVideoOutput(reinterpret_cast<QVideoWidget*>(vw));
    return reinterpret_cast<uintptr_t>(p);
}

inline void player_free(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (!p) {
        return;
    }
    delete p->player;
    delete p->audio;
    delete p;
}

inline void player_open(uintptr_t h, rust::String path) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (!p) {
        return;
    }
    p->player->setSource(QString::fromUtf8(path.data(), static_cast<qsizetype>(path.size())));
}

inline void player_play(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (p) {
        p->player->play();
    }
}

inline void player_pause(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (p) {
        p->player->pause();
    }
}

inline void player_stop(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (p) {
        p->player->stop();
    }
}

/// Position courante en millisecondes.
inline std::int64_t player_position(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    return p ? p->player->position() : 0;
}

/// Durée totale en millisecondes (0 si pas de média chargé).
inline std::int64_t player_duration(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    return p ? p->player->duration() : 0;
}

inline void player_seek(uintptr_t h, std::int64_t ms) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (p) {
        p->player->setPosition(ms);
    }
}

/// Volume 0.0 .. 1.0.
inline void player_set_volume(uintptr_t h, double v) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (p) {
        p->audio->setVolume(static_cast<float>(v));
    }
}

/// 1 si en lecture, 0 sinon (pause / arrêté).
inline int player_is_playing(uintptr_t h) {
    auto* p = reinterpret_cast<EvcPlayer*>(h);
    if (!p) {
        return 0;
    }
    return p->player->playbackState() == QMediaPlayer::PlayingState ? 1 : 0;
}