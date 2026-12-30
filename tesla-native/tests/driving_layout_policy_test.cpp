#include "driving_layout_policy.hpp"

#include <cassert>
#include <cstdio>

using namespace evui::tesla;

int main() {
    DrivingLayoutController ctrl(/*restore_hold_ms=*/5000);
    VehicleSignals sig{};
    sig.gear = Gear::Drive;
    sig.app_foreground = true;

    // 1. D-gear normal driving -> FullWidth 1920x1040 at (0, 60) between native top/bottom bars
    auto d1 = ctrl.evaluate(sig, 1000);
    assert(d1.mode == ViewportMode::FullWidth);
    assert(d1.rect.x == 0 && d1.rect.y == 60 && d1.rect.width == 1920 && d1.rect.height == 1040);
    assert(d1.keep_below_blind_spot_overlay);

    // 2. Left/Right turn signal -> BlindSpotOverlayView opens: MUST stay FullWidth (blind-spot floats on top!)
    sig.blind_spot_camera_open = true;
    auto d2 = ctrl.evaluate(sig, 2000);
    assert(d2.mode == ViewportMode::FullWidth);
    assert(d2.keep_below_blind_spot_overlay);
    sig.blind_spot_camera_open = false;

    // 3. Short-press steering wheel voice button -> native VoiceRecCard lifts cleanly over FullWidth
    sig.native_voice_card_open = true;
    auto d3 = ctrl.evaluate(sig, 2500);
    assert(d3.mode == ViewportMode::FullWidth);
    assert(d3.lift_native_voice_card);
    sig.native_voice_card_open = false;

    // 4. Narrow road ultrasonic/vision Park Assist OR Autopilot hands-on warning -> instant shrink to RightSplit 1180x1020
    sig.alerts.autopilot_hands_on_state = 4; // Chimes warning
    auto d4 = ctrl.evaluate(sig, 3000);
    assert(d4.mode == ViewportMode::RightSplit);
    assert(d4.rect.width == 1180 && d4.rect.height == 1040);
    assert(d4.cancel_active_touches);

    // 5. Alert clears at t=4000ms -> stays RightSplit during 5000ms hold window, then auto-restores FullWidth at t=9000ms
    sig.alerts.autopilot_hands_on_state = 0;
    auto d5_holding = ctrl.evaluate(sig, 4000);
    assert(d5_holding.mode == ViewportMode::RightSplit);
    auto d5_still_holding = ctrl.evaluate(sig, 8999);
    assert(d5_still_holding.mode == ViewportMode::RightSplit);
    auto d5_restored = ctrl.evaluate(sig, 9000);
    assert(d5_restored.mode == ViewportMode::FullWidth);

    // 6. Shift into Reverse gear -> immediate touch cancel & Hidden; shifting back to Drive restores FullWidth immediately
    sig.gear = Gear::Reverse;
    auto d6_rev = ctrl.evaluate(sig, 10000);
    assert(d6_rev.mode == ViewportMode::Hidden);
    assert(d6_rev.cancel_active_touches);

    sig.gear = Gear::Drive;
    auto d6_back = ctrl.evaluate(sig, 15000);
    assert(d6_back.mode == ViewportMode::FullWidth);

    // 7. SideCluster driving mode (190px digital cluster + 1730x1040 projection) shrinks on alert and restores after hold
    ctrl.set_user_preferred_mode(ViewportMode::SideCluster);
    auto d7 = ctrl.evaluate(sig, 16000);
    assert(d7.mode == ViewportMode::SideCluster);
    assert(d7.rect.x == 0 && d7.rect.y == 60 && d7.rect.width == 1920 && d7.rect.height == 1040);
    sig.alerts.center_takeover_now = true;
    auto d7_alert = ctrl.evaluate(sig, 16500);
    assert(d7_alert.mode == ViewportMode::RightSplit);
    assert(d7_alert.cancel_active_touches);
    sig.alerts.center_takeover_now = false;
    assert(ctrl.evaluate(sig, 17000).mode == ViewportMode::RightSplit);
    assert(ctrl.evaluate(sig, 22000).mode == ViewportMode::SideCluster);

    // What hangs on an edge stays between the status bar and the dock, and above the keyboard.
    static_assert(beside_edge(128, 484) == 420 && beside_edge(224, 484) == 372);
    static_assert(beside_edge(128, 0) == 68 && beside_edge(128, 1200) == 964);
    static_assert(beside_edge(128, 900) == 836 && beside_edge(128, 900, 476) == 488 && beside_edge(224, 900, 476) == 392);
    static_assert(tab_rect(40, 128, 484).x == 1880 && tab_rect(40, 128, 484).y == 420);

    std::puts("PASS: all 6 Tesla driving scenarios verified");
    return 0;
}
