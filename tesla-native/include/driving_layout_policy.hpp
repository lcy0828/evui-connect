#pragma once

#include <cstdint>

namespace evui::tesla {

enum class Gear : uint8_t {
    Unknown = 0,
    Park = 1,
    Reverse = 2,
    Neutral = 3,
    Drive = 4,
};

enum class ViewportMode : uint8_t {
    Hidden = 0,      // Yielded completely (Reverse gear, CameraPopup, or backgrounded)
    RightSplit = 1,  // 1180x1040 right pane, exposing left 3D cluster / AP alert / park assist
    FullWidth = 2,   // 1920x1040 at (0, 60) between native top status bar (60px) and bottom dock (100px)
    SideCluster = 4, // 1920x1040 window split into 190px digital cluster strip + 1730x1040 projection
};

struct ViewportRect {
    int x;
    int y;
    int width;
    int height;
};

inline constexpr ViewportRect kFullWidthRect{0, 60, 1920, 1040};
inline constexpr ViewportRect kRightSplitRect{740, 60, 1180, 1040};
inline constexpr int kSideClusterWidth = 190;
/// The upper end of what hangs on an edge of the window: anywhere between the car's status bar and its dock, or whatever
/// takes the last `taken` rows above that. All in rows of the screen.
constexpr int beside_edge(int height, int centre_y, int taken = 0) noexcept {
    const int top = kFullWidthRect.y + 8, bottom = kFullWidthRect.y + kFullWidthRect.height - taken - 8 - height;
    const int y = centre_y - height / 2;
    return y > bottom ? (bottom < top ? top : bottom) : y < top ? top : y;
}
/// The projection put away: a tab at the right edge. The daemon draws it and says how big it is and where.
constexpr ViewportRect tab_rect(int width, int height, int centre_y) noexcept {
    return {kFullWidthRect.width - width, beside_edge(height, centre_y), width, height};
}

struct DriverAlertInputs {
    bool alert_image_context = false;   // GUI_showingAlertImageContextMessage
    bool autopilot_takeover = false;    // GUI_autopilotNotificationTakeover
    bool center_takeover_now = false;   // GUI_centerDisplayTakeOverNow
    int autopilot_hands_on_state = 0;   // DAS_autopilotHandsOnState (3..7, 9..10 require cluster)
    int distraction_addw_status = 0;    // APP_ADDWSystemStatus (2 when enabled)
    bool distraction_warning_enabled = true;
    int drowsiness_ddaw_status = 0;     // APP_DDAWSystemStatus (1 when enabled)
    bool drowsiness_warning_enabled = true;

    constexpr bool active() const noexcept {
        if (alert_image_context || autopilot_takeover || center_takeover_now) {
            return true;
        }
        switch (autopilot_hands_on_state) {
            case 3:
            case 4:
            case 5:
            case 6:
            case 7:
            case 9:
            case 10:
                return true;
            default:
                break;
        }
        if (distraction_addw_status == 2 && distraction_warning_enabled) {
            return true;
        }
        if (drowsiness_ddaw_status == 1 && drowsiness_warning_enabled) {
            return true;
        }
        return false;
    }
};

struct VehicleSignals {
    Gear gear = Gear::Park;
    bool app_foreground = true;
    bool camera_popup_open = false;       // CameraPopup / CameraPopupV2
    bool blind_spot_camera_open = false;  // GUI_blindspotCameraShowing (turn-signal overlay)
    bool park_assist_active = false;      // GUI_parkAssistActive (narrow road / proximity arcs)
    bool native_voice_card_open = false;  // VoiceRecCard / WakeWordCard (short press steering voice)
    DriverAlertInputs alerts{};

    constexpr bool must_hide_for_camera_or_reverse() const noexcept {
        return gear == Gear::Reverse || camera_popup_open || !app_foreground;
    }

    constexpr bool requires_left_cluster() const noexcept {
        return park_assist_active || alerts.active();
    }

    constexpr bool full_width_gear_allowed() const noexcept {
        return gear == Gear::Park || gear == Gear::Drive;
    }
};

struct DrivingLayerDecision {
    ViewportMode mode = ViewportMode::Hidden;
    ViewportRect rect{0, 0, 0, 0};
    /// When true in FullWidth mode, keep projection view parented in `popups` immediately above
    /// `ClusterWindow` and strictly below `BlindSpotOverlayView`, `M3HVACPopup`, and `vitalPopups`.
    bool keep_below_blind_spot_overlay = true;
    /// When true in FullWidth mode, temporarily lift `PrimaryCardContainer` (`VoiceRecCard`) above projection.
    bool lift_native_voice_card = false;
    /// Cancel any in-flight touch contacts immediately on camera/reverse/hide transitions.
    bool cancel_active_touches = false;
};

/// Deterministic 6-scenario driving layout controller shared across EVUI, CarPlay, and CarLife+.
class DrivingLayoutController {
public:
    explicit constexpr DrivingLayoutController(int64_t restore_hold_ms = 5000) noexcept
        : restore_hold_ms_(restore_hold_ms) {}

    constexpr void set_user_preferred_mode(ViewportMode mode) noexcept {
        if (mode == ViewportMode::FullWidth || mode == ViewportMode::RightSplit || mode == ViewportMode::SideCluster) {
            preferred_mode_ = mode;
            waiting_alert_clear_since_ms_ = -1;
        }
    }

    constexpr void set_restore_hold_ms(int64_t ms) noexcept {
        restore_hold_ms_ = ms < 1000 ? 1000 : (ms > 10000 ? 10000 : ms);
    }

    constexpr ViewportMode user_preferred_mode() const noexcept { return preferred_mode_; }

    constexpr DrivingLayerDecision evaluate(const VehicleSignals& sig, int64_t now_ms) noexcept {
        DrivingLayerDecision out{};
        out.keep_below_blind_spot_overlay = true;

        // 1. Reverse gear, Rear/360 CameraPopup, or app moved to background -> immediately yield screen
        const bool preferred_wide = (preferred_mode_ == ViewportMode::FullWidth || preferred_mode_ == ViewportMode::SideCluster);
        const bool last_wide = (last_mode_ == ViewportMode::FullWidth || last_mode_ == ViewportMode::SideCluster);
        if (sig.must_hide_for_camera_or_reverse()) {
            out.mode = ViewportMode::Hidden;
            out.cancel_active_touches = (last_mode_ != ViewportMode::Hidden);
            waiting_alert_clear_since_ms_ = -1;
            was_displaced_from_full_ = preferred_wide;
            last_mode_ = out.mode;
            return out;
        }

        // 2. AP/FSD takeover, hands-on warning, ADDW/DDAW, or narrow-road Park Assist -> shrink to RightSplit
        if (sig.requires_left_cluster() || !sig.full_width_gear_allowed()) {
            out.mode = ViewportMode::RightSplit;
            out.rect = kRightSplitRect;
            out.cancel_active_touches = last_wide;
            if (preferred_wide) {
                was_displaced_from_full_ = true;
            }
            waiting_alert_clear_since_ms_ = -1;
            last_mode_ = out.mode;
            return out;
        }

        // 3. Alert / Park Assist / Reverse just cleared -> hold RightSplit for `restore_hold_ms_` before auto-expanding
        if (was_displaced_from_full_ && preferred_wide) {
            if (last_mode_ == ViewportMode::Hidden && !sig.requires_left_cluster()) {
                // Returning directly from Reverse camera with zero proximity warnings: restore immediately
                was_displaced_from_full_ = false;
            } else {
                if (waiting_alert_clear_since_ms_ < 0) {
                    waiting_alert_clear_since_ms_ = now_ms;
                }
                if (now_ms - waiting_alert_clear_since_ms_ < restore_hold_ms_) {
                    out.mode = ViewportMode::RightSplit;
                    out.rect = kRightSplitRect;
                    last_mode_ = out.mode;
                    return out;
                }
                was_displaced_from_full_ = false;
                waiting_alert_clear_since_ms_ = -1;
            }
        }

        // 4. Normal Park / Drive operation (Note: turn-signal `blind_spot_camera_open` does NOT shrink FullWidth
        // because `BlindSpotOverlayView` floats natively above our layer!)
        out.mode = preferred_mode_;
        out.rect = (out.mode == ViewportMode::RightSplit) ? kRightSplitRect : kFullWidthRect;
        out.lift_native_voice_card = (out.mode != ViewportMode::RightSplit) && sig.native_voice_card_open;
        last_mode_ = out.mode;
        return out;
    }

private:
    int64_t restore_hold_ms_ = 5000;
    ViewportMode preferred_mode_ = ViewportMode::FullWidth;
    ViewportMode last_mode_ = ViewportMode::Hidden;
    bool was_displaced_from_full_ = false;
    int64_t waiting_alert_clear_since_ms_ = -1;
};

} // namespace evui::tesla
