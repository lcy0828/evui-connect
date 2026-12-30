#pragma once

#include <cstdint>

// Firmware-agnostic Tesla CenterDisplay (1920x1200) X11 viewport geometry shared by `evui-tesla-presenter`.
//
// Architectural invariant:
// All vehicle safety & layout decisions (reverse camera hide, blind-spot camera yield, ADAS alerts, native UI popups,
// and the 1-second driving speed heartbeat fail-safe) are owned exclusively by `evui-tesla-daemon` (`vehicle.rs` + `hub`).
// The presenter strictly applies the viewport mode commanded over IPC and never runs a competing policy engine.

namespace evui::tesla {

enum class ViewportMode : uint8_t {
    Hidden = 0,      // Yielded completely (Reverse gear, CameraPopup, native UI popup, or minimized)
    RightSplit = 1,  // 1180x1040 right pane, exposing left 740px native Tesla 3D cluster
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

} // namespace evui::tesla
