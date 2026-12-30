#include "driving_layout_policy.hpp"

#include <cassert>
#include <cstdint>
#include <cstdio>

using namespace evui::tesla;

int main() {
    // 1. CenterDisplay safe vertical band: strictly between top 60px status bar and bottom 100px HVAC dock (1920x1040).
    static_assert(kFullWidthRect.x == 0 && kFullWidthRect.y == 60);
    static_assert(kFullWidthRect.width == 1920 && kFullWidthRect.height == 1040);

    // 2. Standard RightSplit exposes the full left 740px native Tesla 3D driving cluster (1180x1040).
    static_assert(kRightSplitRect.x == 740 && kRightSplitRect.y == 60);
    static_assert(kRightSplitRect.width == 1180 && kRightSplitRect.height == 1040);
    static_assert(kRightSplitRect.x + kRightSplitRect.width == kFullWidthRect.width);

    // 3. SideCluster splits the 1920x1040 canvas into a 190px digital cluster strip + 1730x1040 zero-occlusion video area.
    static_assert(kSideClusterWidth == 190);
    static_assert(kFullWidthRect.width - kSideClusterWidth == 1730);

    // 4. Edge-anchored floating controls & minimized tab stay clamped between the top bar, dock, and on-screen keyboard.
    static_assert(beside_edge(128, 484) == 420 && beside_edge(224, 484) == 372);
    static_assert(beside_edge(128, 0) == 68 && beside_edge(128, 1200) == 964);
    static_assert(beside_edge(128, 900) == 836 && beside_edge(128, 900, 476) == 488 && beside_edge(224, 900, 476) == 392);
    static_assert(tab_rect(40, 128, 484).x == 1880 && tab_rect(40, 128, 484).y == 420);

    assert(uint8_t(ViewportMode::Hidden) == 0);
    assert(uint8_t(ViewportMode::RightSplit) == 1);
    assert(uint8_t(ViewportMode::FullWidth) == 2);
    assert(uint8_t(ViewportMode::SideCluster) == 4);

    std::puts("PASS: Tesla CenterDisplay X11 viewport geometry verified");
    return 0;
}
