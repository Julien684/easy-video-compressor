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

// ---------------------------------------------------------------------------
// Barre des segments à conserver (onglet « Couper ») : bandeau situé au-dessus
// du slider de position du lecteur. Les passages retenus y sont dessinés en
// vert, la position de lecture par un marqueur blanc. qtrs ne permet aucun
// dessin personnalisé : le widget est implémenté ici (paintEvent).
// ---------------------------------------------------------------------------

#include <QColor>
#include <QPainter>
#include <QPaintEvent>
#include <QPen>
#include <QPointF>
#include <QRectF>
#include <QSizePolicy>
#include <QVector>

class EvcSegmentBar : public QWidget {
public:
    EvcSegmentBar() {
        setFixedHeight(16);
        setSizePolicy(QSizePolicy::Expanding, QSizePolicy::Fixed);
    }
    /// Bornes [début, fin, début, fin, …] en ms + durée du média (ms).
    void set_segments(const QVector<double>& bounds_ms, double duration_ms) {
        bounds_ = bounds_ms;
        duration_ = duration_ms;
        update();
    }
    /// Position de lecture (ms) : marqueur blanc.
    void set_position(double pos_ms) {
        pos_ = pos_ms;
        update();
    }

protected:
    void paintEvent(QPaintEvent*) override {
        QPainter p(this);
        const int w = width();
        const int h = height();
        p.fillRect(rect(), QColor(45, 45, 50));
        if (duration_ > 0.0 && w > 0) {
            // Passages à conserver : rectangles verts.
            p.setPen(Qt::NoPen);
            p.setBrush(QColor(76, 175, 80));
            for (int i = 0; i + 1 < bounds_.size(); i += 2) {
                const double x1 = bounds_[i] / duration_ * w;
                const double x2 = bounds_[i + 1] / duration_ * w;
                if (x2 > x1) {
                    p.drawRect(QRectF(x1, 1.0, x2 - x1, h - 2.0));
                }
            }
            // Marqueur de position de lecture.
            const double x = pos_ / duration_ * w;
            if (x >= 0.0 && x <= w) {
                p.setBrush(Qt::NoBrush);
                p.setPen(QPen(QColor(255, 255, 255), 2.0));
                p.drawLine(QPointF(x, 0.0), QPointF(x, h));
            }
        }
        // Bordure.
        p.setBrush(Qt::NoBrush);
        p.setPen(QPen(QColor(90, 90, 95), 1.0));
        p.drawRect(rect().adjusted(0, 0, -1, -1));
    }

private:
    QVector<double> bounds_;
    double duration_ = 0.0;
    double pos_ = 0.0;
};

/// Crée la barre des segments et l'embarque dans le widget conteneur
/// `container` (layout vertical à marges nulles, comme embed_video_widget).
inline uintptr_t segment_bar_create(uintptr_t container) {
    auto* w = new EvcSegmentBar();
    auto* c = reinterpret_cast<QWidget*>(container);
    if (c) {
        auto* lay = new QVBoxLayout(c);
        lay->setContentsMargins(0, 0, 0, 0);
        lay->addWidget(w);
    }
    return reinterpret_cast<uintptr_t>(w);
}

/// Met à jour les segments (bornes [début, fin, …] en ms) et la durée (ms).
inline void segment_bar_set(uintptr_t h, rust::Slice<const double> bounds_ms, double duration_ms) {
    auto* b = reinterpret_cast<EvcSegmentBar*>(h);
    if (!b) {
        return;
    }
    QVector<double> v;
    v.reserve(static_cast<int>(bounds_ms.size()));
    for (double d : bounds_ms) {
        v.push_back(d);
    }
    b->set_segments(v, duration_ms);
}

/// Met à jour le marqueur de position de lecture (ms).
inline void segment_bar_set_position(uintptr_t h, double pos_ms) {
    auto* b = reinterpret_cast<EvcSegmentBar*>(h);
    if (b) {
        b->set_position(pos_ms);
    }
}

// ---------------------------------------------------------------------------
// Guard de fermeture : avertissement si une tâche ffmpeg est en cours.
//
// qtrs 0.5.9 n'expose ni closeEvent ni les signaux QApplication. On installe
// un filtre d'événements sur l'application : quand la fenêtre principale est
// sur le point de se fermer (QWidget::close → QCloseEvent), on demande
// confirmation ; « Non » (ou fermeture pendant la boîte de dialogue) annule
// la fermeture. La boîte de dialogue est modale et bloque la boucle Qt :
// le filtre peut donc se ré-exécuter pendant qu'elle est affichée — on le
// neutralise avec un drapeau pour ne pas empiler les boîtes.
// ---------------------------------------------------------------------------

#include <QApplication>
#include <QCloseEvent>
#include <QEvent>
#include <QMessageBox>
#include <QObject>

class EvcCloseGuard : public QObject {
public:
    /// Boîte de confirmation ; injectable pour les tests (défaut : QMessageBox).
    using ConfirmFn = std::function<QMessageBox::StandardButton(QWidget*)>;

    EvcCloseGuard(std::function<bool()> busy_fn, std::function<void()> cancel_fn,
                  QObject* parent, ConfirmFn confirm_fn = nullptr)
        : QObject(parent), busy_fn_(std::move(busy_fn)), cancel_fn_(std::move(cancel_fn)),
          confirm_fn_(std::move(confirm_fn)) {}

protected:
    bool eventFilter(QObject* watched, QEvent* event) override {
        if (event->type() != QEvent::Close) {
            return QObject::eventFilter(watched, event);
        }
        auto* close_ev = static_cast<QCloseEvent*>(event);
        if (dialog_open_ || !busy_fn_()) {
            return QObject::eventFilter(watched, event);
        }
        dialog_open_ = true;
        auto* parent = qobject_cast<QWidget*>(watched);
        auto result = confirm_fn_
            ? confirm_fn_(parent)
            : QMessageBox::question(
                  parent, "Tâche en cours",
                  "Une conversion est en cours.\nL'arrêter et quitter, ou annuler ?",
                  QMessageBox::Yes | QMessageBox::Cancel, QMessageBox::Cancel);
        dialog_open_ = false;
        if (result != QMessageBox::Yes) {
            // Renvoyer false laisserait Qt fermer la fenêtre : il faut
            // explicitement ignorer l'événement et la garder visible.
            close_ev->ignore();
            if (parent) {
                parent->show();
                parent->raise();
                parent->activateWindow();
            }
            return true;  // événement consommé
        }
        if (cancel_fn_) {
            cancel_fn_();  // tue le processus ffmpeg
        }
        return QObject::eventFilter(watched, event);
    }

private:
    std::function<bool()> busy_fn_;
    std::function<void()> cancel_fn_;
    ConfirmFn confirm_fn_;
    bool dialog_open_ = false;
};

/// Installe le guard de fermeture sur l'application courante (singleton Qt).
/// Les callbacks sont passés en pointeurs de fonction bruts (les Arc/Mutex
/// restent vivants côté Rust — see main()). Retourne 1 si installé, 0 si
/// aucune application Qt n'existe.
inline int install_close_guard(uintptr_t busy_fn, uintptr_t cancel_fn) {
    auto* a = QApplication::instance();
    if (!a) {
        return 0;
    }
    auto* g = new EvcCloseGuard(
        [busy_fn]() {
            auto* f = reinterpret_cast<bool (*)()>(busy_fn);
            return f && f();
        },
        [cancel_fn]() {
            auto* f = reinterpret_cast<void (*)()>(cancel_fn);
            if (f) {
                f();
            }
        },
        a);
    a->installEventFilter(g);
    return 1;
}

// ---------------------------------------------------------------------------
// Glisser-déposer d'un fichier vidéo sur la fenêtre.
//
// qtrs n'expose ni dropEvent ni les signaux de drag. On installe un filtre
// sur la fenêtre : DragEnter/DragMove acceptent la action Copy (le curseur
// change en « copier »), Drop lit la première URL et l'indique via un
// callback Rust qui reçoit le chemin en const char* (UTF-8).
// ---------------------------------------------------------------------------

#include <QDragEnterEvent>
#include <QDropEvent>
#include <QMimeData>
#include <QUrl>

class EvcDropFilter : public QObject {
public:
    using DropFn = void (*)(const char*);
    EvcDropFilter(DropFn fn, QObject* parent) : QObject(parent), fn_(fn) {}

protected:
    bool eventFilter(QObject* watched, QEvent* event) override {
        if (event->type() == QEvent::DragEnter || event->type() == QEvent::DragMove) {
            auto* de = static_cast<QDragEnterEvent*>(event);
            if (de->mimeData()->hasUrls() && !de->mimeData()->urls().isEmpty()) {
                de->acceptProposedAction();
                return true;
            }
            return false;
        }
        if (event->type() == QEvent::Drop) {
            auto* de = static_cast<QDropEvent*>(event);
            const auto urls = de->mimeData()->urls();
            if (!urls.isEmpty()) {
                const QString path = urls.first().toLocalFile();
                if (!path.isEmpty() && fn_) {
                    // QByteArray temporaire : le pointeur n'est valide que
                    // pendant l'appel du callback (contrat documenté).
                    const QByteArray utf8 = path.toUtf8();
                    fn_(utf8.constData());
                }
                de->acceptProposedAction();
                return true;
            }
        }
        return QObject::eventFilter(watched, event);
    }

private:
    DropFn fn_;
};

/// Installe le filtre de drop sur la fenêtre `w`. Retourne 1 si installé.
inline int install_drop_filter(uintptr_t w, uintptr_t drop_fn) {
    auto* widget = reinterpret_cast<QWidget*>(w);
    if (!widget) {
        return 0;
    }
    widget->setAcceptDrops(true);
    auto* f = new EvcDropFilter(reinterpret_cast<EvcDropFilter::DropFn>(drop_fn), widget);
    widget->installEventFilter(f);
    return 1;
}