#include "picture_fit.hpp"

#include <algorithm>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <vector>

using namespace evui::tesla;

namespace {

double stretch(const Placement& p) {
    return (double(p.to.width) / p.from.width) / (double(p.to.height) / p.from.height);
}

/// Where a point of the picture shows in the window, and back.
void round_trip(const Placement& p, int pw, int ph, double nx, double ny) {
    const double x = p.to.x + (nx * pw - p.from.x) / p.from.width * p.to.width;
    const double y = p.to.y + (ny * ph - p.from.y) / p.from.height * p.to.height;
    double bx = -1, by = -1;
    p.to_picture(x, y, pw, ph, bx, by);
    assert(std::abs(bx - nx) < 1e-6 && std::abs(by - ny) < 1e-6);
}

} // namespace

int main() {
    // The phone's desktop, made for this window: every pixel is used.
    assert((place_picture(1920, 1038, 1920, 1040).to == Area{0, 0, 1920, 1040}));
    assert((place_picture(1280, 1128, 1180, 1040).to == Area{0, 0, 1180, 1040}));

    // Any other shape keeps its proportions, in every window.
    for (auto [pw, ph] : {std::pair{1920, 1080}, {1952, 1058}, {1552, 1342}, {1600, 1200}, {2520, 1080}, {720, 1600}}) {
        for (auto [ww, wh] : {std::pair{1920, 1040}, {1180, 1040}}) {
            for (int column : {0, ph * 9 / 20, ph}) {
                const auto p = place_picture(pw, ph, ww, wh, column);
                assert(std::abs(stretch(p) - 1) < 0.021);
                assert(p.to.x >= 0 && p.to.y >= 0 && p.to.x + p.to.width <= ww && p.to.y + p.to.height <= wh);
                assert(p.from.x >= 0 && p.from.x + p.from.width <= pw && p.from.height == ph);
                assert(p.from.width == pw || p.to.x + p.to.width == ww);
                round_trip(p, pw, ph, 0.5, 0.25);
            }
        }
    }

    // A phone held upright fills the height at the right edge, and taps land where they should.
    const auto upright = place_picture(1920, 1080, 1180, 1040, 486);
    assert((upright.from == Area{716, 0, 486, 1080}) && (upright.to == Area{712, 0, 468, 1040}));
    double nx = 0, ny = 0;
    upright.to_picture(712 + 234, 520, 1920, 1080, nx, ny);
    assert(std::abs(nx - 0.5) < 0.001 && std::abs(ny - 0.5) < 0.001);

    // Beside the picture nothing is touched, except right at its edge.
    const auto wide = place_picture(1920, 1080, 1180, 1040);
    assert(wide.to.height == 663 && wide.to.y == 188);
    assert(!wide.holds(500, 120, 32) && wide.holds(500, 180, 32) && wide.holds(500, 520, 32));
    wide.to_picture(500, 180, 1920, 1080, nx, ny);
    assert(ny == 0.0);

    // Until the phone has drawn for a new window, its picture does not move on the screen.
    const auto narrower = stay_put(place_picture(1920, 1040, 1920, 1040), 1920, 1180, 1040);
    assert((narrower.from == Area{740, 0, 1180, 1040}) && (narrower.to == Area{0, 0, 1180, 1040}));
    const auto wider = stay_put(place_picture(1280, 1128, 1180, 1040), 1180, 1920, 1040);
    assert((wider.from == Area{0, 0, 1280, 1128}) && (wider.to == Area{740, 0, 1180, 1040}));
    const auto boxed = stay_put(place_picture(1920, 1200, 1920, 1040), 1920, 1180, 1040); // Between black sides.
    assert(boxed.to == (Area{0, 0, 1052, 1040}) && std::abs(stretch(boxed) - 1) < 0.002);
    round_trip(narrower, 1920, 1040, 0.5, 0.25);

    // Collapsing a letterboxed picture into a tiny 88x128 tab must clamp cleanly without negative extents.
    const auto collapsed = stay_put(place_picture(1920, 1080, 1180, 1040), 1180, 88, 128);
    assert(collapsed.to.width >= 0 && collapsed.to.height >= 0);
    assert(collapsed.from.width >= 0 && collapsed.from.height >= 0);
    const auto zero_win = stay_put(place_picture(1920, 1080, 1920, 1040), 1920, 0, 0);
    assert(zero_win.to.width == 0 && zero_win.to.height == 0);
    // Right-edge overflow (e.g. expanding from an 88px tab with a stale wide placement) must clamp within `ww`.
    const auto right_overflow = stay_put(place_picture(1920, 1040, 1180, 1040), 88, 1180, 1040);
    assert(right_overflow.to.x >= 0 && right_overflow.to.width >= 0 && right_overflow.to.x + right_overflow.to.width <= 1180);
    assert(right_overflow.from.width >= 0 && right_overflow.from.width <= 1920);
    // Full left-edge overflow (`overflow >= to.width`) must clamp cleanly to empty.
    const auto full_left = stay_put(Placement{{0, 0, 100, 100}, {0, 0, 100, 100}}, 1000, 100, 100);
    assert(full_left.to.width == 0 && full_left.from.width == 0);

    // How the phone is held.
    std::vector<uint8_t> luma(1920 * 1080, 16);
    const auto fill = [&](int x0, int x1, int y0, int y1, uint8_t v) {
        for (int y = y0; y < y1; ++y) std::fill_n(luma.begin() + y * 1920 + x0, x1 - x0, v);
    };
    const auto look = [&] { return look_at_picture(luma.data(), 1920, 1920, 1080); };
    assert(look().held == Held::Unknown);
    fill(717, 1203, 0, 1080, 180);
    assert(look().held == Held::Upright && std::abs(look().column - 486) <= 2);
    fill(0, 1920, 0, 1080, 16);
    fill(740, 780, 20, 50, 180); // A black page with just a clock at the top: not narrower than a phone is.
    assert(look().held == Held::Upright && look().column >= 440 && look().column <= 486);
    fill(0, 1920, 0, 1080, 16);
    fill(717, 1203, 108, 972, 180); // An upright film on a phone held sideways, which leaves room above and below.
    assert(look().held == Held::Unknown);
    fill(0, 1920, 108, 972, 180);
    assert(look().held == Held::Sideways);

    std::puts("PASS: pictures keep their proportions");
    return 0;
}
