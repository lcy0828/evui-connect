#pragma once

#include <cstddef>
#include <cstdint>

namespace evui::tesla {

struct Area {
    int x = 0;
    int y = 0;
    int width = 0;
    int height = 0;

    constexpr bool operator==(const Area&) const = default;
};

/// Which part of the picture goes where in the window.
struct Placement {
    Area from;
    Area to;

    /// From the window to the whole picture, 0..1. Outside the picture it gives the nearest point of its edge.
    constexpr void to_picture(double x, double y, int picture_w, int picture_h, double& nx, double& ny) const {
        const auto along = [](double at, int to, int to_len, int from, int from_len, int whole) {
            const double part = to_len > 0 ? (at - to) / to_len : 0.0;
            return whole > 0 ? (from + (part < 0 ? 0 : part > 1 ? 1 : part) * from_len) / whole : 0.0;
        };
        nx = along(x, to.x, to.width, from.x, from.width, picture_w);
        ny = along(y, to.y, to.height, from.y, from.height, picture_h);
    }

    /// `slack`: a swipe from the picture's edge may start a little beside it.
    constexpr bool holds(double x, double y, int slack) const {
        return x >= to.x - slack && x < to.x + to.width + slack && y >= to.y - slack && y < to.y + to.height + slack;
    }
};

/// Too wide by more than nobody notices.
constexpr bool wider_than_window(int pw, int ph, int ww, int wh) {
    return int64_t(pw) * wh * 50 > int64_t(ph) * ww * 51;
}

/// Keeps the picture's proportions. `column`: only that much of its width, in the middle, holds anything (0: all of
/// it). It then stands at the window's right edge and leaves the rest of the window free.
constexpr Placement place_picture(int pw, int ph, int ww, int wh, int column = 0) {
    Placement p{{0, 0, pw, ph}, {0, 0, ww, wh}};
    if (pw <= 0 || ph <= 0 || ww <= 0 || wh <= 0) return p;
    if (column > 0 && column < pw && int64_t(column) * wh <= int64_t(ph) * ww) {
        p.from = {((pw - column) / 2) & ~1, 0, column & ~1, ph}; // Chroma comes in pairs.
        p.to.width = int(int64_t(p.from.width) * wh / ph);
        p.to.x = ww - p.to.width;
    } else if (wider_than_window(pw, ph, ww, wh)) {
        p.to.height = int(int64_t(ph) * ww / pw);
        p.to.y = (wh - p.to.height) / 2;
    } else if (wider_than_window(ph, pw, wh, ww)) {
        p.to.width = int(int64_t(pw) * wh / ph);
        p.to.x = (ww - p.to.width) / 2;
    }
    return p;
}

/// The window changed before the phone could draw for it. Both windows end at the right edge of the screen, so the
/// picture stays where the driver sees it: nothing is scaled, and what the window lost is cut off.
constexpr Placement stay_put(const Placement& was, int old_ww, int ww, int wh) {
    Placement p = was;
    p.to.x += ww - old_ww;
    if (p.to.width <= 0 || p.to.height <= 0 || p.from.width <= 0 || p.from.height <= 0 || ww <= 0 || wh <= 0) {
        p.to.width = 0;
        p.to.height = 0;
        p.from.width = 0;
        p.from.height = 0;
        return p;
    }
    if (p.to.x < 0) {
        const int overflow = -p.to.x;
        if (overflow >= p.to.width) {
            p.to.x = 0;
            p.to.width = 0;
            p.from.width = 0;
            return p;
        }
        const int cut = int(int64_t(overflow) * p.from.width / p.to.width) & ~1; // Chroma comes in pairs.
        p.from.x += cut;
        p.from.width = (p.from.width > cut) ? (p.from.width - cut) : 0;
        p.to.width -= overflow;
        p.to.x = 0;
    }
    if (p.to.x >= ww) {
        p.to.x = 0;
        p.to.width = 0;
        p.from.width = 0;
        return p;
    }
    if (p.to.x + p.to.width > ww) {
        const int kept = ww - p.to.x;
        p.from.width = int(int64_t(kept) * p.from.width / p.to.width) & ~1;
        p.to.width = kept;
    }
    if (p.to.y + p.to.height > wh) {
        const int kept = wh - p.to.y;
        if (kept <= 0) {
            p.to.height = 0;
            p.from.height = 0;
            return p;
        }
        p.from.height = int(int64_t(kept) * p.from.height / p.to.height);
        p.to.height = kept;
    }
    return p;
}

enum class Held : uint8_t {
    Upright,
    Sideways,
    Unknown, // Too dark to tell.
};

struct Look {
    Held held;
    int column; // How wide the upright picture is, as far as it is lit.
};

/// How the phone is held whose screen was fitted into the middle of this picture. Upright it reaches from top to bottom
/// and leaves both sides black; a film with black sides on a phone held sideways does not reach top and bottom.
inline Look look_at_picture(const uint8_t* luma, std::ptrdiff_t stride, int width, int height) {
    constexpr uint8_t kBlack = 24; // Compression leaves some noise.
    const int widest = height * 11 / 20, narrowest = height * 9 / 44; // From the middle; 9:22 is slimmer than any phone.
    const int band = height * 7 / 100;
    int reach = 0;
    bool whole_height = false;
    for (int y = 1; y < height; y += y < band || y >= height - band ? 3 : height / 24 + 1) {
        const uint8_t* row = luma + std::ptrdiff_t(y) * stride;
        for (int x = 0; x < width; x += 2) {
            if (row[x] <= kBlack) continue;
            const int off = x < width / 2 ? width / 2 - x : x + 2 - width / 2;
            if (off > widest) return {Held::Sideways, 0};
            if (off > reach) reach = off;
            whole_height = whole_height || y < band || y >= height - band;
        }
    }
    if (!whole_height) return {Held::Unknown, 0};
    return {Held::Upright, 2 * (reach > narrowest ? reach : narrowest)};
}

} // namespace evui::tesla
