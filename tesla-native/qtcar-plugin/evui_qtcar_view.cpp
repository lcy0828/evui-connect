// `libEvuiQtCarView.so`: Clean-room Tesla INFOZ (`QtCar`, Qt 4.8.7) in-process view & driving-scenario bridge.
//
// Responsibilities:
// 1. Hard Build ID gate (`verify_host_qtcar_build_ids`) against `2026.26.300.12` before touching any QtCar symbol/offset.
// 2. Zero-vtable-guessing instantiation of native `ExternalInteractiveView` (`sizeof == EVUI_QTCAR_VIEW_SIZE == 0x968`)
//    compositing `evui-tesla-presenter`'s VA-API X11 window (`"EVUIView"`) into `QtCar`'s OpenGL scene.
// 3. Live 6-scenario layout & Z-order sandwich controller (`DrivingLayoutController`):
//    - Park / normal Drive: `(0, 60) 1920x1040` full-width between 60px status bar and 100px HVAC/Dock bar
//    - Turn-signal blind-spot camera: keeps `1920x1040` full-width strictly below `BlindSpotOverlayView`
//    - Narrow-road Park Assist or AP/FSD/ADDW/DDAW alerts: instant shrink to `(740, 60) 1180x1020` + 5s auto-restore
//    - Reverse gear or `CameraPopup` / `CameraPopupV2`: cancels touch & hides view immediately
//    - Short-press native voice button: temporarily lifts `VoiceRecCard` / `PrimaryCardContainer` above projection
//    - Headlights / tunnel (`!GUI_dayMode`): forwards live dark/light theme transition
// 4. Physical steering-wheel left scroll wheel & voice long-press (`Siri` / `XiaoAi` / `EVUI`) hook via
//    verified `SteeringWheelControlsManager` button `QObject`s + runtime `QMetaObject` signal validation.
// 5. Non-blocking binary `EVUI` (`0x45565549`) Unix Domain Socket IPC sync with `evui-tesla-daemon`.

#if defined(__linux__)

#include "build_id_guard.hpp"
#include "driving_layout_policy.hpp"
#include "qt4_tesla_abi.hpp"

#include <cerrno>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <ctime>
#include <dlfcn.h>
#include <fcntl.h>
#include <new>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

namespace {

constexpr uint32_t kIpcMagic = 0x45565549U; // "EVUI"
constexpr uint8_t kIpcMsgHello = 0x10;
constexpr uint8_t kIpcRoleVehiclePlugin = 2;
constexpr uint8_t kIpcMsgLayout = 0x21;
constexpr uint8_t kIpcMsgKeyEvent = 0x12;
constexpr uint8_t kIpcMsgVehicleState = 0x13;

// Semantic key codes matching `evui-tesla-daemon/src/ipc.rs`
constexpr uint8_t kKeyMediaPlayPause = 3;
constexpr uint8_t kKeyMediaNext = 4;
constexpr uint8_t kKeyMediaPrevious = 5;
constexpr uint8_t kKeyVoiceLongAssistant = 8;

constexpr const char* kDefaultIpcSocket = "/run/evui-tesla-presenter.sock";

// Qt4 `SIGNAL(...)` / `SLOT(...)` macro prefixes (`'2'` = signal, `'1'` = slot)
#define QT4_SIGNAL(sig) "2" #sig
#define QT4_SLOT(slt)   "1" #slt

int64_t monotonic_ms() noexcept {
    timespec ts{};
    ::clock_gettime(CLOCK_MONOTONIC, &ts);
    return int64_t(ts.tv_sec) * 1000 + int64_t(ts.tv_nsec / 1000000);
}

void write_be32(uint8_t* dst, uint32_t v) noexcept {
    dst[0] = uint8_t(v >> 24);
    dst[1] = uint8_t(v >> 16);
    dst[2] = uint8_t(v >> 8);
    dst[3] = uint8_t(v);
}

DataValue* lookup_global_dv(const char* symbol_name) noexcept {
    return reinterpret_cast<DataValue*>(::dlsym(RTLD_DEFAULT, symbol_name));
}

bool parse_dv_bool(const DataValue* dv, bool fallback = false) noexcept {
    if (!dv || !dv->isValid()) return fallback;
    QString s = dv->toString();
    QByteArray utf8 = s.toUtf8();
    const char* raw = utf8.constData();
    if (!raw || !raw[0]) return fallback;
    if (std::strcmp(raw, "true") == 0 || std::strcmp(raw, "True") == 0 ||
        std::strcmp(raw, "TRUE") == 0 || std::strcmp(raw, "1") == 0 ||
        std::strcmp(raw, "On") == 0 || std::strcmp(raw, "Active") == 0) {
        return true;
    }
    if (std::strcmp(raw, "false") == 0 || std::strcmp(raw, "False") == 0 ||
        std::strcmp(raw, "FALSE") == 0 || std::strcmp(raw, "0") == 0 ||
        std::strcmp(raw, "Off") == 0 || std::strcmp(raw, "Inactive") == 0) {
        return false;
    }
    return fallback;
}

int parse_dv_int(const DataValue* dv, int fallback = 0) noexcept {
    if (!dv || !dv->isValid()) return fallback;
    QString s = dv->toString();
    QByteArray utf8 = s.toUtf8();
    const char* raw = utf8.constData();
    if (!raw || !raw[0]) return fallback;
    char* end = nullptr;
    long v = std::strtol(raw, &end, 10);
    if (end != raw) {
        return int(v);
    }
    return fallback;
}

evui::tesla::Gear read_current_gear(const DataValue* shift_dv) noexcept {
    if (VehicleUtils::isGearReverse()) {
        return evui::tesla::Gear::Reverse;
    }
    if (shift_dv && shift_dv->isValid()) {
        QString s = shift_dv->toString();
        QByteArray utf8 = s.toUtf8();
        const char* raw = utf8.constData();
        if (raw) {
            if (std::strcmp(raw, "P") == 0 || std::strstr(raw, "Park") != nullptr) {
                return evui::tesla::Gear::Park;
            }
            if (std::strcmp(raw, "R") == 0 || std::strstr(raw, "Reverse") != nullptr) {
                return evui::tesla::Gear::Reverse;
            }
            if (std::strcmp(raw, "N") == 0 || std::strstr(raw, "Neutral") != nullptr) {
                return evui::tesla::Gear::Neutral;
            }
            if (std::strcmp(raw, "D") == 0 || std::strstr(raw, "Drive") != nullptr) {
                return evui::tesla::Gear::Drive;
            }
        }
    }
    if (VehicleUtils::inDrivingGear(false)) {
        return evui::tesla::Gear::Drive;
    }
    return evui::tesla::Gear::Park;
}

DisplayView* find_named_subview(DisplayView* root, const char* name) noexcept {
    if (!root || !name) return nullptr;
    return root->getSubViewByUIMarkupName(QString::fromUtf8(name), true);
}

bool is_named_subview_visible(DisplayView* root, const char* name) noexcept {
    DisplayView* v = find_named_subview(root, name);
    return v && v->isVisible(nullptr);
}

// Hand-authored Qt 4.8.7 rev-6 meta-object tables for `EvuiQtCarController`
static const uint32_t kControllerMetaData[] = {
    // content:
    6,      // revision (Qt 4.8)
    0,      // classname
    0, 0,   // classinfo
    6, 14,  // methods (count=6, offset=14)
    0, 0,   // properties
    0, 0,   // enums/sets
    0, 0,   // constructors
    0,      // flags
    0,      // signalCount

    // slots: signature, parameters, type, tag, flags
    20, 19, 19, 19, 0x0a, // 0: onVehicleSignalChanged()
    45, 19, 19, 19, 0x0a, // 1: onStwLeftTopReleased()
    68, 19, 19, 19, 0x0a, // 2: onStwLeftBottomReleased()
    94, 19, 19, 19, 0x0a, // 3: onStwLeftMiddleReleased()
    120, 19, 19, 19, 0x0a, // 4: onStwVoiceHeld()
    137, 19, 19, 19, 0x0a, // 5: onStwVoiceReleased()

    0 // eod
};

static const char kControllerMetaStringData[] =
    "EvuiQtCarController\0" // 0..19
    "\0"                    // 19..20
    "onVehicleSignalChanged()\0" // 20..45
    "onStwLeftTopReleased()\0"   // 45..68
    "onStwLeftBottomReleased()\0" // 68..94
    "onStwLeftMiddleReleased()\0" // 94..120
    "onStwVoiceHeld()\0"          // 120..137
    "onStwVoiceReleased()\0";     // 137..158

class EvuiQtCarController final : public QObject {
public:
    static const QMetaObject staticMetaObject;

    explicit EvuiQtCarController(ExternalInteractiveView* host_view)
        : QObject(host_view), view_(host_view) {
        bind_vehicle_datavalues();
        bind_steering_wheel_buttons();
        timer_id_ = startTimer(100);
        sync_driving_state();
    }

    ~EvuiQtCarController() override {
        if (timer_id_ > 0) {
            killTimer(timer_id_);
        }
        close_ipc();
    }

    const QMetaObject* metaObject() const override { return &staticMetaObject; }

    void* qt_metacast(const char* clname) override {
        if (!clname) return nullptr;
        if (std::strcmp(clname, "EvuiQtCarController") == 0) {
            return static_cast<void*>(this);
        }
        return QObject::qt_metacast(clname);
    }

    int qt_metacall(QMetaObject::Call call, int id, void** argv) override {
        id = QObject::qt_metacall(call, id, argv);
        if (id < 0) return id;
        if (call == QMetaObject::InvokeMetaMethod) {
            switch (id) {
                case 0: on_vehicle_signal_changed(); break;
                case 1: on_stw_key(kKeyMediaPrevious); break;
                case 2: on_stw_key(kKeyMediaNext); break;
                case 3: on_stw_key(kKeyMediaPlayPause); break;
                case 4: on_stw_voice_held(); break;
                case 5: on_stw_voice_released(); break;
                default: break;
            }
            id -= 6;
        }
        return id;
    }

protected:
    void timerEvent(QTimerEvent*) override {
        receive_ipc();
        sync_driving_state();
    }

private:
    void bind_vehicle_datavalues() noexcept {
        dv_shift_ = lookup_global_dv("VAPI_shiftState");
        dv_blind_spot_ = lookup_global_dv("GUI_blindspotCameraShowing");
        dv_park_assist_ = lookup_global_dv("GUI_parkAssistActive");
        dv_park_ap_ = lookup_global_dv("PARK_AP_parkAssistActive");
        dv_day_mode_ = lookup_global_dv("GUI_dayMode");
        dv_alert_img_ = lookup_global_dv("GUI_showingAlertImageContextMessage");
        dv_ap_takeover_ = lookup_global_dv("GUI_autopilotNotificationTakeover");
        dv_center_takeover_ = lookup_global_dv("GUI_centerDisplayTakeOverNow");
        dv_hands_on_ = lookup_global_dv("DAS_autopilotHandsOnState");
        dv_addw_ = lookup_global_dv("APP_ADDWSystemStatus");
        dv_ddaw_ = lookup_global_dv("APP_DDAWSystemStatus");

        DataValue* all[] = {
            dv_shift_, dv_blind_spot_, dv_park_assist_, dv_park_ap_, dv_day_mode_,
            dv_alert_img_, dv_ap_takeover_, dv_center_takeover_, dv_hands_on_, dv_addw_, dv_ddaw_
        };
        for (DataValue* dv : all) {
            if (dv) {
                QObject::connect(dv, QT4_SIGNAL(valueChanged(DataValue*)),
                                 this, QT4_SLOT(onVehicleSignalChanged()),
                                 Qt::UniqueConnection);
            }
        }
    }

    static QObject* verified_button_at(SteeringWheelControlsManager* stw, size_t byte_offset) noexcept {
        auto* candidate = reinterpret_cast<QObject*>(reinterpret_cast<uint8_t*>(stw) + byte_offset);
        const QMetaObject* mo = candidate->metaObject();
        if (!mo || mo->indexOfSignal("pressed()") < 0 || mo->indexOfSignal("released()") < 0) {
            return nullptr;
        }
        return candidate;
    }

    void bind_steering_wheel_buttons() noexcept {
        static_assert(EVUI_STW_VOLUME_SOURCE_OFFSET > EVUI_STW_VOLUME_TARGET_OFFSET,
                      "invalid SteeringWheelControlsManager volume offsets");
        SteeringWheelControlsManager* stw = SteeringWheelControlsManager::instance();
        if (!stw) return;

        if (QObject* top = verified_button_at(stw, EVUI_STW_BUTTON_TOP_OFFSET)) {
            QObject::connect(top, QT4_SIGNAL(released()), this, QT4_SLOT(onStwLeftTopReleased()), Qt::UniqueConnection);
        }
        if (QObject* bottom = verified_button_at(stw, EVUI_STW_BUTTON_BOTTOM_OFFSET)) {
            QObject::connect(bottom, QT4_SIGNAL(released()), this, QT4_SLOT(onStwLeftBottomReleased()), Qt::UniqueConnection);
        }
        if (QObject* middle = verified_button_at(stw, EVUI_STW_BUTTON_MIDDLE_OFFSET)) {
            QObject::connect(middle, QT4_SIGNAL(released()), this, QT4_SLOT(onStwLeftMiddleReleased()), Qt::UniqueConnection);
        }
        if (QObject* voice = verified_button_at(stw, EVUI_STW_BUTTON_VOICE_OFFSET)) {
            if (voice->metaObject()->indexOfSignal("held()") >= 0) {
                QObject::connect(voice, QT4_SIGNAL(held()), this, QT4_SLOT(onStwVoiceHeld()), Qt::UniqueConnection);
            }
            QObject::connect(voice, QT4_SIGNAL(released()), this, QT4_SLOT(onStwVoiceReleased()), Qt::UniqueConnection);
        }
    }

    void on_vehicle_signal_changed() noexcept {
        sync_driving_state();
    }

    void on_stw_key(uint8_t key_code) noexcept {
        if (last_mode_ == evui::tesla::ViewportMode::Hidden) {
            return;
        }
        send_ipc_key(key_code);
    }

    void on_stw_voice_held() noexcept {
        if (last_mode_ == evui::tesla::ViewportMode::Hidden) {
            return;
        }
        voice_hold_consumed_ = true;
        send_ipc_key(kKeyVoiceLongAssistant);
    }

    void on_stw_voice_released() noexcept {
        if (voice_hold_consumed_) {
            voice_hold_consumed_ = false;
            return;
        }
        // Short press: native Tesla VoiceControlHandler runs; refresh Z-order so VoiceRecCard floats on top.
        sync_driving_state();
    }

    void sync_driving_state() noexcept {
        if (!view_) return;
        DisplayView* root = theCenterDisplay ? static_cast<DisplayView*>(theCenterDisplay) : view_->parentView();

        evui::tesla::VehicleSignals sig{};
        sig.gear = read_current_gear(dv_shift_);
        sig.app_foreground = true;
        sig.blind_spot_camera_open = parse_dv_bool(dv_blind_spot_, false);
        sig.park_assist_active = parse_dv_bool(dv_park_assist_, false) || parse_dv_bool(dv_park_ap_, false);
        sig.camera_popup_open = is_named_subview_visible(root, "CameraPopup") ||
                                is_named_subview_visible(root, "CameraPopupV2");
        sig.native_voice_card_open = is_named_subview_visible(root, "VoiceRecCard") ||
                                     is_named_subview_visible(root, "PrimaryCardContainer");

        sig.alerts.alert_image_context = parse_dv_bool(dv_alert_img_, false);
        sig.alerts.autopilot_takeover = parse_dv_bool(dv_ap_takeover_, false);
        sig.alerts.center_takeover_now = parse_dv_bool(dv_center_takeover_, false);
        sig.alerts.autopilot_hands_on_state = parse_dv_int(dv_hands_on_, 0);
        sig.alerts.distraction_addw_status = parse_dv_int(dv_addw_, 0);
        sig.alerts.drowsiness_ddaw_status = parse_dv_int(dv_ddaw_, 0);

        const bool dark_mode = !parse_dv_bool(dv_day_mode_, true);
        const evui::tesla::DrivingLayerDecision dec = layout_policy_.evaluate(sig, monotonic_ms());

        if (dec.cancel_active_touches) {
            view_->resignTouchFocus();
            view_->touchCanceled(0);
        }

        if (dec.mode == evui::tesla::ViewportMode::Hidden) {
            if (last_mode_ != evui::tesla::ViewportMode::Hidden) {
                view_->show(false);
            }
        } else {
            const QRect target_rect(dec.rect.x, dec.rect.y, dec.rect.width, dec.rect.height);
            if (dec.mode != last_mode_) {
                view_->setFrame(target_rect);
                view_->show(true);
            }
            if (root && dec.keep_below_blind_spot_overlay) {
                if (DisplayView* blind_spot = find_named_subview(root, "BlindSpotOverlayView")) {
                    view_->lower(blind_spot);
                }
            }
            if (root && dec.lift_native_voice_card) {
                if (DisplayView* voice_card = find_named_subview(root, "PrimaryCardContainer")) {
                    voice_card->raise(view_);
                } else if (DisplayView* rec_card = find_named_subview(root, "VoiceRecCard")) {
                    rec_card->raise(view_);
                }
            }
        }

        last_mode_ = dec.mode;

        uint8_t bits = 0;
        if (dark_mode) bits |= 0x01;
        if (sig.blind_spot_camera_open) bits |= 0x02;
        if (sig.park_assist_active) bits |= 0x04;
        if (sig.alerts.active()) bits |= 0x08;

        const uint8_t gear_byte = static_cast<uint8_t>(sig.gear);
        const uint8_t mode_byte = static_cast<uint8_t>(dec.mode);
        if (!ipc_synced_ || gear_byte != last_sent_gear_ || mode_byte != last_sent_mode_ || bits != last_sent_bits_) {
            if (send_ipc_vehicle_state(gear_byte, mode_byte, bits)) {
                ipc_synced_ = true;
                last_sent_gear_ = gear_byte;
                last_sent_mode_ = mode_byte;
                last_sent_bits_ = bits;
            }
        }
    }

    bool ensure_ipc_connected() noexcept {
        if (ipc_fd_ >= 0) return true;
        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
        if (fd < 0) return false;
        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        std::strncpy(addr.sun_path, kDefaultIpcSocket, sizeof(addr.sun_path) - 1);
        if (::connect(fd, reinterpret_cast<const sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        ipc_fd_ = fd;
        ipc_synced_ = false;
        ipc_in_len_ = 0;
        // The daemon drops clients that do not say who they are, and sends no video to this role.
        return send_ipc_packet(kIpcMsgHello, &kIpcRoleVehiclePlugin, 1);
    }

    /// The only message for this role is the layout chosen in the floating menu: 12-byte header + 1 byte.
    void receive_ipc() noexcept {
        while (ipc_fd_ >= 0) {
            ssize_t n = ::recv(ipc_fd_, ipc_in_ + ipc_in_len_, sizeof(ipc_in_) - ipc_in_len_, MSG_DONTWAIT);
            if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) return;
            if (n <= 0) {
                close_ipc();
                return;
            }
            ipc_in_len_ += size_t(n);
            if (ipc_in_len_ < sizeof(ipc_in_)) continue;
            ipc_in_len_ = 0;
            const bool framed = ipc_in_[0] == 0x45 && ipc_in_[1] == 0x56 && ipc_in_[2] == 0x55 && ipc_in_[3] == 0x49 &&
                                ipc_in_[8] == 0 && ipc_in_[9] == 0 && ipc_in_[10] == 0 && ipc_in_[11] == 1;
            if (!framed) {
                close_ipc();
                return;
            }
            if (ipc_in_[4] == kIpcMsgLayout) {
                // Reverse, cameras and driver alerts still override this preference in `evaluate()`.
                layout_policy_.set_user_preferred_mode(static_cast<evui::tesla::ViewportMode>(ipc_in_[12]));
            }
        }
    }

    void close_ipc() noexcept {
        if (ipc_fd_ >= 0) {
            ::close(ipc_fd_);
            ipc_fd_ = -1;
            ipc_synced_ = false;
        }
    }

    bool send_ipc_packet(uint8_t kind, const uint8_t* body, uint32_t body_len) noexcept {
        if (!ensure_ipc_connected()) return false;
        uint8_t pkt[32]{};
        if (12U + body_len > sizeof(pkt)) return false;
        write_be32(pkt, kIpcMagic);
        pkt[4] = kind;
        write_be32(pkt + 8, body_len);
        if (body_len > 0 && body) {
            std::memcpy(pkt + 12, body, body_len);
        }
        const size_t total = 12U + body_len;
        ssize_t n = ::send(ipc_fd_, pkt, total, MSG_NOSIGNAL | MSG_DONTWAIT);
        if (n != ssize_t(total)) {
            close_ipc();
            return false;
        }
        return true;
    }

    bool send_ipc_vehicle_state(uint8_t gear, uint8_t layout, uint8_t bits) noexcept {
        const uint8_t body[3] = {gear, layout, bits};
        return send_ipc_packet(kIpcMsgVehicleState, body, sizeof(body));
    }

    void send_ipc_key(uint8_t code) noexcept {
        send_ipc_packet(kIpcMsgKeyEvent, &code, 1);
    }

    ExternalInteractiveView* view_ = nullptr;
    evui::tesla::DrivingLayoutController layout_policy_{5000};
    evui::tesla::ViewportMode last_mode_ = evui::tesla::ViewportMode::Hidden;

    DataValue* dv_shift_ = nullptr;
    DataValue* dv_blind_spot_ = nullptr;
    DataValue* dv_park_assist_ = nullptr;
    DataValue* dv_park_ap_ = nullptr;
    DataValue* dv_day_mode_ = nullptr;
    DataValue* dv_alert_img_ = nullptr;
    DataValue* dv_ap_takeover_ = nullptr;
    DataValue* dv_center_takeover_ = nullptr;
    DataValue* dv_hands_on_ = nullptr;
    DataValue* dv_addw_ = nullptr;
    DataValue* dv_ddaw_ = nullptr;

    int timer_id_ = 0;
    int ipc_fd_ = -1;
    bool ipc_synced_ = false;
    uint8_t ipc_in_[13] = {};
    size_t ipc_in_len_ = 0;
    bool voice_hold_consumed_ = false;
    uint8_t last_sent_gear_ = 0;
    uint8_t last_sent_mode_ = 0;
    uint8_t last_sent_bits_ = 0;
};

const QMetaObject EvuiQtCarController::staticMetaObject = {
    {&QObject::staticMetaObject, kControllerMetaStringData, kControllerMetaData, nullptr}
};

bool check_host_abi_guard() noexcept {
    const evui::tesla::ExpectedBuildIds expected{
        EVUI_QTCAR_GUI_BUILD_ID,
        EVUI_QTCAR_FRAMEWORK_BUILD_ID,
        EVUI_QTCAR_QTCORE_BUILD_ID,
    };
    if (!evui::tesla::verify_host_qtcar_build_ids(expected)) {
        std::fprintf(stderr,
                     "[evui-qtcar] Host QtCar Build ID mismatch (expected 2026.26.300.12); "
                     "refusing native layer hook and falling back to standalone presenter.\n");
        return false;
    }
    return true;
}

} // namespace

// Official Tesla `AppManager::discoverApps` C plugin entry point (`apps/EVUIView/app.conf` -> `LoadPlugin`).
extern "C" __attribute__((visibility("default"))) DisplayView* LoadPlugin(void* host_context, DisplayView* parent) {
    (void)host_context;
    if (!check_host_abi_guard()) {
        return nullptr;
    }
    static_assert(EVUI_QTCAR_VIEW_SIZE == 0x968, "ExternalInteractiveView size must match 2026.26.300.12 D0 destructor");

    DisplayView* effective_parent = parent;
    if (!effective_parent && theCenterDisplay) {
        effective_parent = find_named_subview(theCenterDisplay, "popups");
        if (!effective_parent) {
            effective_parent = static_cast<DisplayView*>(theCenterDisplay);
        }
    }
    if (!effective_parent) {
        std::fputs("[evui-qtcar] LoadPlugin called with null parent and null theCenterDisplay\n", stderr);
        return nullptr;
    }

    void* raw_mem = ::operator new(EVUI_QTCAR_VIEW_SIZE, std::nothrow);
    if (!raw_mem) {
        return nullptr;
    }
    auto* ext_view = new (raw_mem) ExternalInteractiveView(effective_parent, QString::fromUtf8("EVUIView"), true);
    ext_view->setViewName(QString::fromUtf8("EVUIProjectionView"));
    ext_view->setFrame(QRect(0, 60, 1920, 1040));

    // Attach 6-scenario driving & steering-wheel controller (owned by `ext_view` via QObject hierarchy).
    new (std::nothrow) EvuiQtCarController(ext_view);
    std::fputs("[evui-qtcar] EVUIProjectionView + 6-scenario DrivingLayoutController initialized.\n", stderr);
    return ext_view;
}

// Optional helper entry point to trigger `AppManager::discoverApps` on a custom apps root directory.
extern "C" __attribute__((visibility("default"))) int evui_qtcar_register_apps_dir(const char* apps_dir) {
    if (!check_host_abi_guard()) {
        return -1;
    }
    if (!apps_dir || !theAppManager) {
        return -2;
    }
    theAppManager->discoverApps(QString::fromUtf8(apps_dir), true);
    return 0;
}

#endif // defined(__linux__)
