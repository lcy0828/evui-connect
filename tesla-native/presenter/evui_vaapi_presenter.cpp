// Shows what `evui-tesla-daemon` sends: H.264/HEVC through VA-API, and daemon-drawn UI bitmaps while there is no
// video. Returns touches. Owns no state worth keeping, so it can restart or lose the daemon at any time.
//
// Windows: `EVUIView` holds video or the full-size UI. Its children hold the grip and what it opens at the left edge, notes
// at the top right (in the middle while the picture stands still), and the keyboard at the bottom.

#if defined(__linux__)

#include <X11/Xatom.h>
#include <X11/Xlib.h>
#include <X11/Xutil.h>
#include <X11/extensions/XInput2.h>
#include <X11/extensions/shape.h>
#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <csignal>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dlfcn.h>
#include <fcntl.h>
#include <linux/input.h>
#include <poll.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/un.h>
#include <unistd.h>
#include <utility>
#include <vector>

#include "driving_layout_policy.hpp"
#include "picture_fit.hpp"
#include "tesla_audio.hpp"

extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/hwcontext.h>
#include <libavutil/hwcontext_vaapi.h>
#include <libavutil/log.h>
#include <va/va_x11.h>
}

namespace {

/// Appends a rare presenter error line to stderr AND a bounded (<= 8 KB) runtime file in
/// `$EVUIOS_RUNTIME_DIR/presenter-errors.log` so diagnostics & crash uploads include renderer faults.
void log_presenter_error(const char* msg) {
    std::fputs(msg, stderr);
    const char* run_dir = std::getenv("EVUIOS_RUNTIME_DIR");
    if (!run_dir || !run_dir[0]) return;
    std::string path = std::string(run_dir) + "/presenter-errors.log";
    struct stat st{};
    const char* mode = (::stat(path.c_str(), &st) == 0 && st.st_size >= 8192) ? "wb" : "ab";
    if (FILE* f = std::fopen(path.c_str(), mode)) {
        std::fputs(msg, f);
        std::fclose(f);
    }
}

constexpr uint32_t kIpcMagic = 0x45565549U; // "EVUI"
constexpr size_t kHeaderBytes = 12;
constexpr uint32_t kMaxPayload = 16 * 1024 * 1024; // A 4K BGRA surface does not occur; 1920x1200 needs 9.2 MB.

constexpr uint8_t kMsgVideoConfig = 0x01;
constexpr uint8_t kMsgVideoFrame = 0x02;
constexpr uint8_t kMsgAudioFrame = 0x03;
constexpr uint8_t kMsgHello = 0x10;
constexpr uint8_t kMsgTouchEvent = 0x11;
constexpr uint8_t kMsgRequestKeyframe = 0x14;
constexpr uint8_t kMsgUiTap = 0x15;
constexpr uint8_t kMsgWindowSize = 0x16;
constexpr uint8_t kMsgUiPull = 0x17;
constexpr uint8_t kMsgTabMoved = 0x18;
constexpr uint8_t kMsgKeyboardTouch = 0x19;
constexpr uint8_t kMsgVideoDone = 0x1A;
constexpr uint8_t kMsgUpright = 0x1B;
constexpr uint8_t kMsgMicFrame = 0x1C;
constexpr uint8_t kMsgUiSurface = 0x20;
constexpr uint8_t kMsgLayout = 0x21;
constexpr uint8_t kMsgAudioControl = 0x22;
constexpr uint8_t kMsgUiSurfacePatch = 0x23;

constexpr uint8_t kRolePresenter = 1;
constexpr uint8_t kSurfaceFull = 0;
constexpr uint8_t kSurfaceOverlay = 1;
constexpr uint8_t kSurfaceKeyboard = 2;
constexpr uint8_t kSurfaceEdge = 3;

constexpr uint8_t kStill = 1;   // A flag of `kMsgLayout`.
constexpr uint8_t kRhd = 2;     // Right-hand-drive mirror flag for `SideCluster`.
constexpr uint8_t kNoRaise = 4; // Yield X11 Z-order raising while an EvuiOS panel/window overlay is open.

enum TouchPhase : uint8_t { kDown = 0, kMove = 1, kUp = 2, kCancel = 3 };

volatile std::sig_atomic_t g_stop = 0;

uint32_t read_be32(const uint8_t* p) {
    return (uint32_t(p[0]) << 24) | (uint32_t(p[1]) << 16) | (uint32_t(p[2]) << 8) | uint32_t(p[3]);
}

uint16_t read_be16(const uint8_t* p) { return uint16_t((uint16_t(p[0]) << 8) | uint16_t(p[1])); }

void put_be16(std::vector<uint8_t>& out, uint16_t v) {
    out.push_back(uint8_t(v >> 8));
    out.push_back(uint8_t(v));
}

void put_be32(std::vector<uint8_t>& out, uint32_t v) {
    put_be16(out, uint16_t(v >> 16));
    put_be16(out, uint16_t(v));
}

void put_be_float(std::vector<uint8_t>& out, float v) {
    uint32_t bits = 0;
    std::memcpy(&bits, &v, 4);
    put_be32(out, bits);
}

int64_t monotonic_ms() {
    using namespace std::chrono;
    return duration_cast<milliseconds>(steady_clock::now().time_since_epoch()).count();
}

uint64_t wall_ms() {
    using namespace std::chrono;
    return uint64_t(duration_cast<milliseconds>(system_clock::now().time_since_epoch()).count());
}

/// Connection to the daemon. Reads never block: a half-received frame stays buffered until the rest arrives, so
/// touches keep flowing even when the daemon stalls.
class DaemonLink {
public:
    explicit DaemonLink(const char* path) : path_(path) {}
    ~DaemonLink() { close(); }

    int fd() const { return fd_.load(std::memory_order_acquire); }
    bool connected() const { return fd_.load(std::memory_order_acquire) >= 0 && !broken_.load(std::memory_order_acquire); }
    bool broken() const { return broken_.load(std::memory_order_acquire); }

    bool try_connect() {
        close();
        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd < 0) return false;
        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        std::strncpy(addr.sun_path, path_, sizeof(addr.sun_path) - 1);
        if (::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0) {
            ::close(fd);
            return false;
        }
        timeval snd_tv{0, 200000}; // Bound blocking send so a stalled daemon cannot deadlock shutdown.
        ::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &snd_tv, sizeof(snd_tv));
        {
            std::lock_guard<std::mutex> lock(send_mu_);
            fd_.store(fd, std::memory_order_release);
            broken_.store(false, std::memory_order_release);
        }
        in_.clear();
        consumed_ = 0;
        if (!send(kMsgHello, {kRolePresenter})) {
            close();
            return false;
        }
        return true;
    }

    /// Thread-safe shutdown without closing the fd (unblocks any in-flight send/recv before main thread `close()`).
    void shutdown_socket() {
        broken_.store(true, std::memory_order_release);
        const int cur = fd_.load(std::memory_order_acquire);
        if (cur >= 0) ::shutdown(cur, SHUT_RDWR);
    }

    /// Exclusively called on the main thread (and destructor after worker threads stopped).
    void close() {
        int old_fd = -1;
        {
            std::lock_guard<std::mutex> lock(send_mu_);
            old_fd = fd_.exchange(-1, std::memory_order_acq_rel);
            broken_.store(false, std::memory_order_release);
        }
        if (old_fd >= 0) ::close(old_fd);
    }

    /// Thread-safe send. Worker threads (e.g. `TeslaMicCapture`) pass `nonblocking = true` so a slow
    /// socket never blocks the main loop, and errors only mark `broken_` + `shutdown()` (never `::close()`
    /// cross-thread, avoiding FD reuse races with main-thread `poll()`/`recv()`/`open()`).
    bool send(uint8_t kind, const std::vector<uint8_t>& body, bool nonblocking = false) {
        std::lock_guard<std::mutex> lock(send_mu_);
        const int cur = fd_.load(std::memory_order_acquire);
        if (cur < 0 || broken_.load(std::memory_order_acquire)) return false;
        std::vector<uint8_t> pkt;
        pkt.reserve(kHeaderBytes + body.size());
        put_be32(pkt, kIpcMagic);
        pkt.insert(pkt.end(), {kind, 0, 0, 0});
        put_be32(pkt, uint32_t(body.size()));
        pkt.insert(pkt.end(), body.begin(), body.end());
        const int flags = MSG_NOSIGNAL | (nonblocking ? MSG_DONTWAIT : 0);
        size_t off = 0;
        while (off < pkt.size()) {
            if (g_stop) {
                broken_.store(true, std::memory_order_release);
                ::shutdown(cur, SHUT_RDWR);
                return false;
            }
            ssize_t n = ::send(cur, pkt.data() + off, pkt.size() - off, flags);
            if (n < 0 && errno == EINTR) continue;
            if (n < 0 && nonblocking && (errno == EAGAIN || errno == EWOULDBLOCK)) {
                // Drop a whole mic frame rather than corrupting framing or stalling the main loop.
                if (off == 0) return false;
                // Partial frame already on wire: wait briefly with bounded poll so shutdown never deadlocks.
                pollfd pfd{cur, POLLOUT, 0};
                const int prc = ::poll(&pfd, 1, 50);
                if (prc > 0 && (pfd.revents & POLLOUT)) {
                    n = ::send(cur, pkt.data() + off, pkt.size() - off, MSG_NOSIGNAL | MSG_DONTWAIT);
                    if (n < 0 && errno == EINTR) continue;
                }
            }
            if (n <= 0) {
                broken_.store(true, std::memory_order_release);
                ::shutdown(cur, SHUT_RDWR);
                return false;
            }
            off += size_t(n);
        }
        return true;
    }

    /// Reads what is available. Returns false when the daemon went away.
    bool fill() {
        const int cur = fd_.load(std::memory_order_acquire);
        if (cur < 0 || broken_.load(std::memory_order_acquire)) return false;
        if (consumed_ > 0) {
            in_.erase(in_.begin(), in_.begin() + ptrdiff_t(consumed_));
            consumed_ = 0;
        }
        for (;;) {
            const size_t old = in_.size();
            in_.resize(old + kReadChunk);
            ssize_t n = ::recv(cur, in_.data() + old, kReadChunk, MSG_DONTWAIT);
            in_.resize(old + size_t(std::max<ssize_t>(n, 0)));
            if (n > 0) {
                if (in_.size() > kMaxPayload) return true; // Process first, read on in the next round.
                continue;
            }
            if (n < 0 && errno == EINTR) continue;
            return n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK);
        }
    }

    /// Next complete message, or nullptr. The payload stays valid until the next `fill()`.
    const uint8_t* next(uint8_t& kind, uint8_t& flags, uint32_t& len) {
        const size_t have = in_.size() - consumed_;
        if (have < kHeaderBytes) return nullptr;
        const uint8_t* p = in_.data() + consumed_;
        len = read_be32(p + 8);
        if (read_be32(p) != kIpcMagic || len > kMaxPayload) {
            log_presenter_error("[evui-presenter] corrupt IPC stream; reconnecting\n");
            shutdown_socket();
            return nullptr;
        }
        if (have < kHeaderBytes + len) return nullptr;
        kind = p[4];
        flags = p[5];
        consumed_ += kHeaderBytes + len;
        return p + kHeaderBytes;
    }

    /// A newer picture is already here, behind the message `next()` returned last.
    bool has_newer_frame() const {
        for (size_t at = consumed_; in_.size() - at >= kHeaderBytes;) {
            const uint8_t* p = in_.data() + at;
            const uint32_t len = read_be32(p + 8);
            if (read_be32(p) != kIpcMagic || len > kMaxPayload || in_.size() - at < kHeaderBytes + len) return false;
            if (p[4] == kMsgVideoConfig) return false;
            if (p[4] == kMsgVideoFrame) return true;
            at += kHeaderBytes + len;
        }
        return false;
    }

private:
    static constexpr size_t kReadChunk = 256 * 1024;
    const char* path_;
    std::atomic<int> fd_{-1};
    std::atomic<bool> broken_{false};
    std::vector<uint8_t> in_;
    size_t consumed_ = 0;
    std::mutex send_mu_;
};

/// A window showing a daemon-drawn BGRA bitmap. Keeps a copy to answer Expose events.
class UiSurface {
public:
    void attach(Display* dpy, Window win) {
        dpy_ = dpy;
        win_ = win;
        gc_ = XCreateGC(dpy, win, 0, nullptr);
    }

    bool visible() const { return !pixels_.empty(); }
    int width() const { return width_; }
    int height() const { return height_; }

    void update(int w, int h, const uint8_t* bgra, size_t bytes) {
        width_ = w;
        height_ = h;
        pixels_.assign(bgra, bgra + bytes);
    }

    bool patch(int total_w, int total_h, int y0, int band_h, const uint8_t* bgra, size_t bytes) {
        if (pixels_.empty() || total_w != width_ || total_h != height_ || y0 < 0 || band_h <= 0 || y0 + band_h > height_) {
            return false;
        }
        const size_t stride = size_t(width_) * 4;
        if (bytes != stride * size_t(band_h)) return false;
        std::memcpy(pixels_.data() + size_t(y0) * stride, bgra, bytes);
        return true;
    }

    void draw(int dst_x = 0, int dst_y = 0) {
        draw_band(dst_x, dst_y, 0, height_);
    }

    void draw_band(int dst_x, int dst_y, int y0, int band_h) {
        if (pixels_.empty() || y0 < 0 || band_h <= 0 || y0 + band_h > height_) return;
        const int screen = DefaultScreen(dpy_);
        XImage* img = XCreateImage(dpy_, DefaultVisual(dpy_, screen), unsigned(DefaultDepth(dpy_, screen)), ZPixmap, 0,
                                   reinterpret_cast<char*>(pixels_.data()), unsigned(width_), unsigned(height_), 32, width_ * 4);
        if (!img) return;
        img->byte_order = LSBFirst;
        XPutImage(dpy_, win_, gc_, img, 0, y0, dst_x, dst_y + y0, unsigned(width_), unsigned(band_h));
        img->data = nullptr; // `pixels_` owns the memory.
        XDestroyImage(img);
    }

    /// Cuts the window to the bitmap's opaque part, which gives rounded corners without a compositor.
    void apply_shape() {
        const int stride = (width_ + 7) / 8;
        std::vector<char> mask(size_t(stride) * size_t(height_), 0);
        for (int y = 0; y < height_; ++y) {
            for (int x = 0; x < width_; ++x) {
                if (pixels_[size_t(y * width_ + x) * 4 + 3] >= 128) {
                    mask[size_t(y * stride + x / 8)] = char(mask[size_t(y * stride + x / 8)] | (1 << (x % 8)));
                }
            }
        }
        Pixmap shape = XCreateBitmapFromData(dpy_, win_, mask.data(), unsigned(width_), unsigned(height_));
        XShapeCombineMask(dpy_, win_, ShapeBounding, 0, 0, shape, ShapeSet);
        XFreePixmap(dpy_, shape);
        shaped_ = true;
    }

    /// Removes any previously applied non-rectangular mask (e.g. when switching from rounded grip to full-height side cluster).
    void clear_shape() {
        if (!shaped_) return;
        XShapeCombineMask(dpy_, win_, ShapeBounding, 0, 0, None, ShapeSet);
        shaped_ = false;
    }

private:
    Display* dpy_ = nullptr;
    Window win_ = None;
    GC gc_ = nullptr;
    int width_ = 0;
    int height_ = 0;
    bool shaped_ = false;
    std::vector<uint8_t> pixels_;
};

class VideoDecoder {
public:
    enum class Result { kShown, kPending, kBroken };

    VideoDecoder(Display* dpy, Window win) : dpy_(dpy), win_(win), gc_(XCreateGC(dpy, win, 0, nullptr)) {
        va_dpy_ = vaGetDisplay(dpy_);
        int major = 0, minor = 0;
        if (va_dpy_ && vaInitialize(va_dpy_, &major, &minor) == VA_STATUS_SUCCESS) {
            va_ready_ = true;
            hw_dev_ = av_hwdevice_ctx_alloc(AV_HWDEVICE_TYPE_VAAPI);
            if (hw_dev_) {
                auto* hwctx = reinterpret_cast<AVHWDeviceContext*>(hw_dev_->data);
                static_cast<AVVAAPIDeviceContext*>(hwctx->hwctx)->display = va_dpy_;
                if (av_hwdevice_ctx_init(hw_dev_) < 0) {
                    av_buffer_unref(&hw_dev_);
                } else {
                    std::fprintf(stderr, "[evui-presenter] VA-API %d.%d ready (%s)\n", major, minor, vaQueryVendorString(va_dpy_));
                }
            }
        }
        if (!hw_dev_) log_presenter_error("[evui-presenter] VA-API unavailable; decoding on the CPU\n");
        pkt_ = av_packet_alloc();
        frame_ = av_frame_alloc();
        last_ = av_frame_alloc();
        copy_ = av_frame_alloc();
    }

    ~VideoDecoder() {
        avcodec_free_context(&ctx_);
        av_frame_free(&frame_);
        av_frame_free(&last_);
        av_frame_free(&copy_);
        av_packet_free(&pkt_);
        av_buffer_unref(&hw_dev_);
        if (va_ready_) vaTerminate(va_dpy_);
        XFreeGC(dpy_, gc_);
    }

    /// Releases cached frames and resets transient presentation state across codec/session changes or disconnects.
    void clear(bool free_ctx = false) {
        if (free_ctx) avcodec_free_context(&ctx_);
        av_frame_unref(last_);
        av_frame_unref(copy_);
        stay_until_ = 0;
        bars_valid_ = false;
        local_placement_ = {};
        placement_ = {};
        upright_ = false;
        column_ = 0;
        look_again_ = false;
        still_ = false;
    }

    /// `may_pad`: the phone fits its own upright screen into this format and leaves the rest black.
    bool configure(bool hevc, int width, int height, bool may_pad) {
        const bool codec_changed = !ctx_ || (ctx_->codec_id != (hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264));
        may_pad_ = may_pad;
        follows_window_ = !may_pad; // The phone's own screen has the shape it has.
        upright_ = upright_ && may_pad; // Until the first look.
        upright_looks_ = 0;
        steady_looks_ = 0;
        looked_size_ = {0, 0};
        column_ = 0;
        next_look_ = 0;
        look_again_ = false;
        if (codec_changed || last_->width != width || last_->height != height) {
            clear();
        } else {
            bars_valid_ = false;
        }
        avcodec_free_context(&ctx_);
        const AVCodec* codec = avcodec_find_decoder(hevc ? AV_CODEC_ID_HEVC : AV_CODEC_ID_H264);
        if (!codec || !(ctx_ = avcodec_alloc_context3(codec))) {
            clear();
            return false;
        }
        ctx_->width = width;
        ctx_->height = height;
        ctx_->flags |= AV_CODEC_FLAG_LOW_DELAY;
        ctx_->thread_count = 1; // Frame threading would delay every picture by one frame per thread.
        if (hw_dev_) {
            ctx_->hw_device_ctx = av_buffer_ref(hw_dev_);
            ctx_->extra_hw_frames = 6; // Headroom for DPB + `last_` + X11 DRI3 Present scanout without surface stalls.
            ctx_->get_format = [](AVCodecContext*, const enum AVPixelFormat* fmts) {
                for (const auto* p = fmts; *p != AV_PIX_FMT_NONE; ++p) {
                    if (*p == AV_PIX_FMT_VAAPI) return AV_PIX_FMT_VAAPI;
                }
                return fmts[0];
            };
        }
        if (avcodec_open2(ctx_, codec, nullptr) < 0) {
            avcodec_free_context(&ctx_);
            clear();
            return false;
        }
        return true;
    }

    Result decode(const uint8_t* annex_b, size_t len, const evui::tesla::Area& target, bool show) {
        if (!ctx_) return Result::kBroken;
        // The decoder may read past the end; its contract requires zeroed padding.
        input_.assign(annex_b, annex_b + len);
        input_.resize(len + AV_INPUT_BUFFER_PADDING_SIZE, 0);
        pkt_->data = input_.data();
        pkt_->size = int(len);
        if (avcodec_send_packet(ctx_, pkt_) < 0) return Result::kBroken;
        Result result = Result::kPending;
        while (avcodec_receive_frame(ctx_, frame_) == 0) {
            av_frame_unref(last_);
            av_frame_move_ref(last_, frame_);
            look_at_phone();
            if (!show || present(target)) result = Result::kShown;
        }
        return result;
    }

    /// A phone whose screen stands still sends nothing new, so the window has to be able to come back by itself.
    void show_again(const evui::tesla::Area& target) {
        invalidate_bars();
        if (last_->width <= 0) return;
        if (look_again_) look_at_phone();
        present(target);
    }

    void invalidate_bars() { bars_valid_ = false; }

    /// The window has changed, and the phone needs a moment to lay itself out anew. Meanwhile its picture stays where it
    /// is on the screen, rather than shrink between black bars only to be replaced.
    void window_changed(int old_width) {
        if (!follows_window_ || last_->width <= 0 || local_placement_.to.width <= 0) return;
        if (stay_until_ == 0) {
            before_ = local_placement_;
            before_width_ = old_width;
            before_picture_ = {last_->width, last_->height};
        }
        stay_until_ = monotonic_ms() + 2000;
    }

    /// The phone keeps its format after all.
    bool stayed_too_long() const { return stay_until_ > 0 && monotonic_ms() >= stay_until_; }

    /// The last picture came too soon after the one before to be looked at.
    bool wants_another_look() const { return look_again_ && monotonic_ms() >= next_look_; }

    /// The phone shows its own screen and is held upright. The window around the picture stays unused then.
    bool upright() const { return upright_ && column_ > 0; }
    const evui::tesla::Area& picture_area() const { return placement_.to; }

    /// The colour for what a picture leaves free until the phone has drawn for the new window. True when it changed.
    bool set_backdrop(unsigned long pixel) { return std::exchange(backdrop_, pixel) != pixel; }

    /// The phone has stopped answering, and its last picture is no longer what goes on there. It is shown darkened, so
    /// that nobody follows a map that stands still. True when it changed.
    bool set_still(bool still) { return std::exchange(still_, still) != still; }
    bool still() const { return still_; }

    /// From the window to the picture. False beside it.
    bool locate(double x, double y, double& nx, double& ny) const {
        placement_.to_picture(x, y, last_->width, last_->height, nx, ny);
        return placement_.holds(x, y, kEdgeSlack);
    }

private:
    bool present(const evui::tesla::Area& target) {
        using namespace evui::tesla;
        const int win_w = target.width, win_h = target.height;
        if (win_w <= 0 || win_h <= 0 || last_->width <= 0 || last_->height <= 0) return false;
        local_placement_ = place_picture(last_->width, last_->height, win_w, win_h, upright_ ? column_ : 0);
        const bool drawn_for_this = local_placement_.to == Area{0, 0, win_w, win_h} || before_picture_ != std::pair{last_->width, last_->height};
        if (!drawn_for_this && stayed_too_long()) follows_window_ = false; // It has a size set on it. No waiting next time.
        if (drawn_for_this || !follows_window_) stay_until_ = 0;
        const bool stays = stay_until_ > 0;
        if (stays) local_placement_ = stay_put(before_, before_width_, win_w, win_h);
        placement_ = local_placement_;
        placement_.to.x += target.x;
        placement_.to.y += target.y;
        const Area &from = placement_.from, &to = placement_.to;
        if (to.width <= 0 || to.height <= 0 || from.width <= 0 || from.height <= 0) return false;
        const unsigned long bar_color = stays ? backdrop_ : BlackPixel(dpy_, DefaultScreen(dpy_));
        const bool need_bars = (to.height < win_h) || (to.width < win_w);
        const bool bars_changed = !bars_valid_ || !(bars_target_ == target) || !(bars_to_ == to) || bars_color_ != bar_color;
        if (need_bars && bars_changed) {
            XSetForeground(dpy_, gc_, bar_color);
            if (to.height < win_h) {
                if (to.y > target.y) {
                    XFillRectangle(dpy_, win_, gc_, target.x, target.y, unsigned(win_w), unsigned(to.y - target.y));
                }
                const int bot = to.y + to.height;
                if (bot < target.y + win_h) {
                    XFillRectangle(dpy_, win_, gc_, target.x, bot, unsigned(win_w), unsigned(target.y + win_h - bot));
                }
            }
            if (to.width < win_w) {
                if (to.x > target.x) {
                    XFillRectangle(dpy_, win_, gc_, target.x, target.y, unsigned(to.x - target.x), unsigned(win_h));
                }
                const int right = to.x + to.width;
                if (right < target.x + win_w) {
                    XFillRectangle(dpy_, win_, gc_, right, target.y, unsigned(target.x + win_w - right), unsigned(win_h));
                }
            }
        }
        bars_valid_ = true;
        bars_target_ = target;
        bars_to_ = to;
        bars_color_ = bar_color;
        if (still_ && present_dimmed(from, to)) return true;
        if (last_->format == AV_PIX_FMT_VAAPI) {
            const auto surface = VASurfaceID(reinterpret_cast<uintptr_t>(last_->data[3]));
            // Do NOT call blocking `vaSyncSurface` on the 60fps hot path: Mesa Gallium `radeonsi`
            // `vlVaPutSurface` synchronizes on the GPU command stream without stalling the CPU pipeline.
            const unsigned base_flags = is_bt709() ? VA_SRC_BT709 : VA_SRC_BT601;
            const bool scaled = (from.width != to.width) || (from.height != to.height);
            if (scaled && va_hq_scaling_) {
                if (vaPutSurface(va_dpy_, surface, win_, int16_t(from.x), int16_t(from.y), uint16_t(from.width), uint16_t(from.height),
                                 int16_t(to.x), int16_t(to.y), uint16_t(to.width), uint16_t(to.height), nullptr, 0,
                                 base_flags | VA_FILTER_SCALING_HQ) == VA_STATUS_SUCCESS) {
                    return true;
                }
                va_hq_scaling_ = false;
            }
            return vaPutSurface(va_dpy_, surface, win_, int16_t(from.x), int16_t(from.y), uint16_t(from.width), uint16_t(from.height),
                                int16_t(to.x), int16_t(to.y), uint16_t(to.width), uint16_t(to.height), nullptr, 0, base_flags) == VA_STATUS_SUCCESS;
        }
        return present_cpu(*last_, from, to, 256);
    }

    /// Goes through the CPU, which is fine for a picture that does not change. A driver that keeps its pictures to
    /// itself leaves this one bright; the note in the middle still says what has happened.
    bool present_dimmed(const evui::tesla::Area& from, const evui::tesla::Area& to) {
        constexpr int kDimmed = 115; // 45 %.
        if (last_->format != AV_PIX_FMT_VAAPI) return present_cpu(*last_, from, to, kDimmed);
        av_frame_unref(copy_);
        return av_hwframe_transfer_data(copy_, last_, 0) >= 0 && present_cpu(*copy_, from, to, kDimmed);
    }

    /// Only the phone knows how it is held, and it does not say. It counts as upright when its sides stay black for a
    /// while, and as sideways the moment something appears there: rather a small picture than one with its ends cut off.
    void look_at_phone() {
        using namespace evui::tesla;
        look_again_ = may_pad_;
        const int64_t now = monotonic_ms();
        const std::pair<int, int> cur_size{last_->width, last_->height};
        if (cur_size != looked_size_) {
            looked_size_ = cur_size;
            steady_looks_ = 0;
            next_look_ = 0;
        }
        if (!may_pad_ || now < next_look_) return;
        const int64_t backoff_ms = steady_looks_ >= 8 ? 2000 : (steady_looks_ >= 4 ? 750 : 250);
        next_look_ = now + backoff_ms;
        look_again_ = false;
        const AVFrame* seen = last_;
        if (last_->format == AV_PIX_FMT_VAAPI) {
            av_frame_unref(copy_);
            if (av_hwframe_transfer_data(copy_, last_, 0) < 0) {
                may_pad_ = upright_ = false;
                std::fputs("[evui-presenter] cannot read pictures back; an upright phone keeps its black sides\n", stderr);
                return;
            }
            seen = copy_;
        }
        if (seen->format != AV_PIX_FMT_NV12 && seen->format != AV_PIX_FMT_YUV420P && seen->format != AV_PIX_FMT_YUVJ420P) return;
        const Look look = look_at_picture(seen->data[0], seen->linesize[0], seen->width, seen->height);
        if (look.held == Held::Unknown) return;
        if (look.held == Held::Sideways) {
            if (upright_) {
                steady_looks_ = 0;
                next_look_ = now + 250;
            } else if (steady_looks_ < 32) {
                ++steady_looks_;
            }
            upright_ = false;
            upright_looks_ = 1;
            return;
        }
        // The first picture is right at once; later a dark moment must not turn the window over.
        const bool was_upright = upright_;
        upright_ = upright_ || ++upright_looks_ == 1 || upright_looks_ > 3;
        if (!was_upright && upright_) {
            steady_looks_ = 0;
            next_look_ = now + 250;
        } else if (upright_ && steady_looks_ < 32) {
            ++steady_looks_;
        }
        column_ = std::max(column_, look.column); // Dark pages do not reach the phone's edges.
        look_again_ = !upright_;
    }

    /// Phones often leave the matrix unspecified; HD content then means BT.709.
    bool is_bt709() const {
        return last_->colorspace == AVCOL_SPC_BT709 || (last_->colorspace == AVCOL_SPC_UNSPECIFIED && last_->height >= 720);
    }

    /// Fallback without VA-API: nearest-neighbour scale straight to the window. Correct picture, not smooth 60 fps.
    /// `pic` is `last_` or what was read back of it; `light` is in 1/256.
    bool present_cpu(const AVFrame& pic, const evui::tesla::Area& from, const evui::tesla::Area& to, int light) {
        const bool pairs = pic.format == AV_PIX_FMT_NV12; // U and V side by side.
        if (!pairs && pic.format != AV_PIX_FMT_YUV420P && pic.format != AV_PIX_FMT_YUVJ420P) return false;
        const int win_w = to.width, win_h = to.height;
        if (win_w <= 0 || win_h <= 0 || from.width <= 0 || from.height <= 0) return false;
        rgb_.resize(size_t(win_w) * size_t(win_h));
        const bool hd = is_bt709();
        const bool full = last_->color_range == AVCOL_RANGE_JPEG;
        const int ys = full ? 65536 : 76309, y0 = full ? 0 : 16;
        const int rv = hd ? (full ? 103206 : 117489) : (full ? 91881 : 104597);
        const int gu = hd ? (full ? 12276 : 13975) : (full ? 22554 : 25675);
        const int gv = hd ? (full ? 30679 : 34925) : (full ? 46802 : 53279);
        const int bu = hd ? (full ? 121609 : 138438) : (full ? 116130 : 132201);
        auto clamp = [light](int v) { return uint32_t(std::clamp(v >> 16, 0, 255) * light >> 8); };
        const bool exact_1to1 = (from.width == win_w && from.height == win_h);
        const int max_sx = std::max(0, pic.width - 1);
        const int max_sy = std::max(0, pic.height - 1);
        for (int y = 0; y < win_h; ++y) {
            uint32_t* out = rgb_.data() + size_t(y) * size_t(win_w);
            if (exact_1to1) {
                const int sy = std::min(from.y + y, max_sy);
                const uint8_t* yp = pic.data[0] + ptrdiff_t(sy) * pic.linesize[0];
                const uint8_t* up = pic.data[1] + ptrdiff_t(sy / 2) * pic.linesize[1];
                const uint8_t* vp = pairs ? up + 1 : pic.data[2] + ptrdiff_t(sy / 2) * pic.linesize[2];
                for (int x = 0; x < win_w; ++x) {
                    const int sx = std::min(from.x + x, max_sx);
                    const int c = pairs ? sx / 2 * 2 : sx / 2;
                    const int l = (yp[sx] - y0) * ys + 32768, u = up[c] - 128, v = vp[c] - 128;
                    out[x] = (clamp(l + rv * v) << 16) | (clamp(l - gu * u - gv * v) << 8) | clamp(l + bu * u);
                }
                continue;
            }
            // Fast fixed-point bilinear luma interpolation so scaled text & maps stay crisp on CPU fallback.
            const int64_t fy_fixed = (int64_t(from.y) << 8) + ((int64_t(y) * from.height << 8) / win_h);
            const int sy0 = std::min(int(fy_fixed >> 8), max_sy);
            const int sy1 = std::min(sy0 + 1, max_sy);
            const int wy = int(fy_fixed & 255);
            const int iwy = 256 - wy;
            const uint8_t* yp0 = pic.data[0] + ptrdiff_t(sy0) * pic.linesize[0];
            const uint8_t* yp1 = pic.data[0] + ptrdiff_t(sy1) * pic.linesize[0];
            const uint8_t* up = pic.data[1] + ptrdiff_t(sy0 / 2) * pic.linesize[1];
            const uint8_t* vp = pairs ? up + 1 : pic.data[2] + ptrdiff_t(sy0 / 2) * pic.linesize[2];
            for (int x = 0; x < win_w; ++x) {
                const int64_t fx_fixed = (int64_t(from.x) << 8) + ((int64_t(x) * from.width << 8) / win_w);
                const int sx0 = std::min(int(fx_fixed >> 8), max_sx);
                const int sx1 = std::min(sx0 + 1, max_sx);
                const int wx = int(fx_fixed & 255);
                const int iwx = 256 - wx;
                const int y_top = yp0[sx0] * iwx + yp0[sx1] * wx;
                const int y_bot = yp1[sx0] * iwx + yp1[sx1] * wx;
                const int y_interp = (y_top * iwy + y_bot * wy + 32768) >> 16;
                const int c = pairs ? sx0 / 2 * 2 : sx0 / 2;
                const int l = (y_interp - y0) * ys + 32768, u = up[c] - 128, v = vp[c] - 128;
                out[x] = (clamp(l + rv * v) << 16) | (clamp(l - gu * u - gv * v) << 8) | clamp(l + bu * u);
            }
        }
        const int screen = DefaultScreen(dpy_);
        XImage* img = XCreateImage(dpy_, DefaultVisual(dpy_, screen), unsigned(DefaultDepth(dpy_, screen)), ZPixmap, 0,
                                   reinterpret_cast<char*>(rgb_.data()), unsigned(win_w), unsigned(win_h), 32, 0);
        if (!img) return false;
        XPutImage(dpy_, win_, gc_, img, 0, 0, to.x, to.y, unsigned(win_w), unsigned(win_h));
        img->data = nullptr;
        XDestroyImage(img);
        return true;
    }

    Display* dpy_;
    Window win_;
    GC gc_;
    VADisplay va_dpy_ = nullptr;
    bool va_ready_ = false;
    bool va_hq_scaling_ = true;
    bool bars_valid_ = false;
    evui::tesla::Area bars_target_{};
    evui::tesla::Area bars_to_{};
    unsigned long bars_color_ = 0;
    unsigned long backdrop_ = 0;
    bool still_ = false;
    AVBufferRef* hw_dev_ = nullptr;
    AVCodecContext* ctx_ = nullptr;
    AVPacket* pkt_ = nullptr;
    AVFrame* frame_ = nullptr;
    AVFrame* last_ = nullptr;
    AVFrame* copy_ = nullptr;
    evui::tesla::Placement placement_;
    evui::tesla::Placement local_placement_;
    // While the phone has yet to draw for a new window: what it drew for the last one, and how that lay there.
    bool follows_window_ = true; // Lays itself out anew for each window. Every new format is another chance.
    int64_t stay_until_ = 0;
    evui::tesla::Placement before_;
    int before_width_ = 0;
    std::pair<int, int> before_picture_;
    bool may_pad_ = false;
    bool upright_ = false;
    int upright_looks_ = 0;
    int steady_looks_ = 0;
    std::pair<int, int> looked_size_{0, 0};
    int column_ = 0;
    int64_t next_look_ = 0;
    bool look_again_ = false;
    static constexpr int kEdgeSlack = 32;
    std::vector<uint8_t> input_;
    std::vector<uint32_t> rgb_;
};

/// XInput2 multitouch, loaded at run time so a car image without libXi still gets single touch.
class MultiTouch {
public:
    bool enable(Display* dpy, Window win) {
        void* lib = ::dlopen("libXi.so.6", RTLD_NOW | RTLD_LOCAL);
        if (!lib) return false;
        auto query = reinterpret_cast<decltype(&XIQueryVersion)>(::dlsym(lib, "XIQueryVersion"));
        auto select = reinterpret_cast<decltype(&XISelectEvents)>(::dlsym(lib, "XISelectEvents"));
        int event = 0, error = 0, major = 2, minor = 2;
        if (!query || !select || !XQueryExtension(dpy, "XInputExtension", &opcode_, &event, &error) ||
            query(dpy, &major, &minor) != Success || major * 10 + minor < 22) {
            opcode_ = -1;
            return false;
        }
        select_ = select;
        return listen(dpy, win);
    }

    /// Touches on a child window count for that child only.
    bool listen(Display* dpy, Window win) {
        if (!select_) return false;
        unsigned char bits[XIMaskLen(XI_TouchEnd)]{};
        XISetMask(bits, XI_TouchBegin);
        XISetMask(bits, XI_TouchUpdate);
        XISetMask(bits, XI_TouchEnd);
        XIEventMask mask{XIAllMasterDevices, int(sizeof(bits)), bits};
        return select_(dpy, win, &mask, 1) == Success;
    }

    int opcode() const { return opcode_; }

    /// Maps X touch IDs (which only grow) to the pointer slots 0..9 the phone expects; -1 when all are taken.
    int slot_for(uint32_t touch_id, bool begin) {
        int free = -1;
        for (int i = 0; i < int(ids_.size()); ++i) {
            if (ids_[size_t(i)] == touch_id) return i;
            if (ids_[size_t(i)] == 0 && free < 0) free = i;
        }
        if (begin && free >= 0) ids_[size_t(free)] = touch_id;
        return begin ? free : -1;
    }

    void release(int slot) { ids_[size_t(slot)] = 0; }

private:
    decltype(&XISelectEvents) select_ = nullptr;
    int opcode_ = -1;
    std::array<uint32_t, 10> ids_{};
};

/// Tesla AMD V12 Xorg exposes no XInput2 touchscreen; QtCar and Tesla Chromium read Linux evdev
/// `/dev/input/touch` directly. Mirror that read-only multitouch feed here so projection, the edge
/// grip, Quick Settings, and standby controls ("收起") respond immediately on real vehicles.
class EvdevTouch {
public:
    void open(int screen_w, int screen_h) {
        screen_w_ = std::max(screen_w, 1);
        screen_h_ = std::max(screen_h, 1);
        const char* env = std::getenv("EVUI_TOUCH_DEVICE");
        const char* path = (env && env[0]) ? env : "/dev/input/touch";
        fd_ = ::open(path, O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (fd_ < 0) return;

        auto load_abs = [&](int mt_code, int st_code, int32_t& lo, int32_t& hi, int32_t def_hi) {
            input_absinfo info{};
            if (::ioctl(fd_, EVIOCGABS(mt_code), &info) == 0 && info.maximum > info.minimum) {
                lo = info.minimum;
                hi = info.maximum;
            } else if (::ioctl(fd_, EVIOCGABS(st_code), &info) == 0 && info.maximum > info.minimum) {
                lo = info.minimum;
                hi = info.maximum;
            } else {
                lo = 0;
                hi = def_hi;
            }
        };
        load_abs(ABS_MT_POSITION_X, ABS_X, min_x_, max_x_, screen_w_ - 1);
        load_abs(ABS_MT_POSITION_Y, ABS_Y, min_y_, max_y_, screen_h_ - 1);
        std::fprintf(stderr, "[evui-presenter] evdev touch opened: %s x=[%d..%d] y=[%d..%d] screen=%dx%d\n",
                     path, min_x_, max_x_, min_y_, max_y_, screen_w_, screen_h_);
    }

    ~EvdevTouch() { close(); }

    void close() {
        if (fd_ >= 0) {
            ::close(fd_);
            fd_ = -1;
        }
        cur_slot_ = 0;
        for (auto& s : slots_) s = Slot{};
    }

    int fd() const { return fd_; }

    void try_reopen_if_needed(int64_t now_ms) {
        if (fd_ >= 0 || now_ms < next_reopen_ms_) return;
        next_reopen_ms_ = now_ms + 2000;
        open(screen_w_, screen_h_);
    }

    template <typename Fn>
    void drain(Fn&& on_event) {
        if (fd_ < 0) return;
        input_event evs[64];
        for (;;) {
            const ssize_t n = ::read(fd_, evs, sizeof(evs));
            if (n <= 0) {
                if (n < 0 && (errno == EAGAIN || errno == EWOULDBLOCK || errno == EINTR)) break;
                // Release any active fingers before closing so nothing stays stuck down.
                for (int idx = 0; idx < int(slots_.size()); ++idx) {
                    auto& s = slots_[size_t(idx)];
                    if (s.was_down) {
                        const double sx = scale(s.raw_x, min_x_, max_x_, screen_w_);
                        const double sy = scale(s.raw_y, min_y_, max_y_, screen_h_);
                        s.was_down = false;
                        s.pending_move = false;
                        on_event(kUp, idx, sx, sy);
                    }
                }
                close();
                break;
            }
            const size_t count = size_t(n) / sizeof(input_event);
            for (size_t i = 0; i < count; ++i) {
                const auto& ev = evs[i];
                if (ev.type == EV_ABS) {
                    if (ev.code == ABS_MT_SLOT) {
                        cur_slot_ = ev.value;
                    } else if (cur_slot_ >= 0 && cur_slot_ < int(slots_.size())) {
                        auto& s = slots_[size_t(cur_slot_)];
                        if (ev.code == ABS_MT_TRACKING_ID) {
                            s.tracking_id = ev.value;
                            s.dirty = true;
                            saw_mt_ = true;
                        } else if (ev.code == ABS_MT_POSITION_X) {
                            s.raw_x = ev.value;
                            s.dirty = true;
                            saw_mt_ = true;
                        } else if (ev.code == ABS_MT_POSITION_Y) {
                            s.raw_y = ev.value;
                            s.dirty = true;
                            saw_mt_ = true;
                        }
                    }
                    if (!saw_mt_) {
                        if (ev.code == ABS_X) {
                            slots_[0].raw_x = ev.value;
                            slots_[0].dirty = true;
                        } else if (ev.code == ABS_Y) {
                            slots_[0].raw_y = ev.value;
                            slots_[0].dirty = true;
                        }
                    }
                } else if (ev.type == EV_KEY && ev.code == BTN_TOUCH && !saw_mt_) {
                    slots_[0].tracking_id = ev.value ? 1 : -1;
                    slots_[0].dirty = true;
                } else if (ev.type == EV_SYN && ev.code == SYN_DROPPED) {
                    for (int idx = 0; idx < int(slots_.size()); ++idx) {
                        auto& s = slots_[size_t(idx)];
                        if (s.was_down) {
                            const double sx = scale(s.raw_x, min_x_, max_x_, screen_w_);
                            const double sy = scale(s.raw_y, min_y_, max_y_, screen_h_);
                            s.was_down = false;
                            s.tracking_id = -1;
                            s.dirty = false;
                            s.pending_move = false;
                            on_event(kUp, idx, sx, sy);
                        }
                    }
                } else if (ev.type == EV_SYN && ev.code == SYN_REPORT) {
                    for (int idx = 0; idx < int(slots_.size()); ++idx) {
                        auto& s = slots_[size_t(idx)];
                        if (!s.dirty) continue;
                        s.dirty = false;
                        const bool down = s.tracking_id >= 0;
                        const double sx = scale(s.raw_x, min_x_, max_x_, screen_w_);
                        const double sy = scale(s.raw_y, min_y_, max_y_, screen_h_);
                        if (!s.was_down && down) {
                            s.was_down = true;
                            s.pending_move = false;
                            on_event(kDown, idx, sx, sy);
                        } else if (s.was_down && !down) {
                            // Flush any coalesced movement before lifting so fast swipes preserve displacement.
                            if (s.pending_move) {
                                s.pending_move = false;
                                on_event(kMove, idx, s.move_x, s.move_y);
                            }
                            s.was_down = false;
                            on_event(kUp, idx, sx, sy);
                        } else if (s.was_down && down) {
                            // Coalesce burst kMove reports within the same evdev drain batch.
                            s.pending_move = true;
                            s.move_x = sx;
                            s.move_y = sy;
                        }
                    }
                }
            }
        }
        for (int idx = 0; idx < int(slots_.size()); ++idx) {
            auto& s = slots_[size_t(idx)];
            if (s.pending_move) {
                s.pending_move = false;
                on_event(kMove, idx, s.move_x, s.move_y);
            }
        }
    }

private:
    static double scale(int32_t raw, int32_t lo, int32_t hi, int dim) {
        if (hi <= lo) return std::clamp(double(raw), 0.0, double(dim - 1));
        const double t = double(raw - lo) / double(hi - lo);
        return std::clamp(t * double(dim - 1), 0.0, double(dim - 1));
    }

    struct Slot {
        int32_t tracking_id = -1;
        int32_t raw_x = 0;
        int32_t raw_y = 0;
        double move_x = 0.0;
        double move_y = 0.0;
        bool was_down = false;
        bool dirty = false;
        bool pending_move = false;
    };

    int fd_ = -1;
    int screen_w_ = 1920;
    int screen_h_ = 1200;
    int32_t min_x_ = 0;
    int32_t max_x_ = 1919;
    int32_t min_y_ = 0;
    int32_t max_y_ = 1199;
    int cur_slot_ = 0;
    bool saw_mt_ = false;
    int64_t next_reopen_ms_ = 0;
    std::array<Slot, 10> slots_{};
};

class Presenter {
public:
    Presenter(Display* dpy, const char* sock_path, evui::tesla::ViewportRect rect)
        : dpy_(dpy),
          link_(sock_path),
          rect_(rect),
          video_rect_{0, 0, rect.width, rect.height},
          win_(create_window(rect)),
          decoder_(dpy, win_),
          mic_([this](uint16_t samples, bool opus, const uint8_t* data, size_t len) {
              std::vector<uint8_t> body;
              body.reserve(4 + len);
              put_be16(body, samples);
              body.push_back(uint8_t(opus ? 1 : 0));
              body.push_back(0);
              body.insert(body.end(), data, data + len);
              link_.send(kMsgMicFrame, body, /*nonblocking=*/true);
          }) {
        full_.attach(dpy_, win_);
        XSetWindowAttributes attrs{};
        attrs.event_mask = ExposureMask | ButtonPressMask | ButtonReleaseMask | Button1MotionMask;
        overlay_win_ = XCreateWindow(dpy_, win_, 0, 0, 1, 1, 0, CopyFromParent, InputOutput, CopyFromParent, CWEventMask, &attrs);
        overlay_.attach(dpy_, overlay_win_);
        edge_win_ = XCreateWindow(dpy_, win_, 0, 0, 1, 1, 0, CopyFromParent, InputOutput, CopyFromParent, CWEventMask, &attrs);
        edge_.attach(dpy_, edge_win_);
        keyboard_win_ = XCreateWindow(dpy_, win_, 0, 0, 1, 1, 0, CopyFromParent, InputOutput, CopyFromParent, CWEventMask, &attrs);
        keyboard_.attach(dpy_, keyboard_win_);
        const bool multi = touch_.enable(dpy_, win_);
        touch_.listen(dpy_, keyboard_win_); // Fast typing presses the next key before it lets go of the last one.
        evdev_touch_.open(DisplayWidth(dpy_, DefaultScreen(dpy_)), DisplayHeight(dpy_, DefaultScreen(dpy_)));
        std::fprintf(stderr, "[evui-presenter] touch input: %s%s\n",
                     multi ? "multitouch" : "single pointer",
                     evdev_touch_.fd() >= 0 ? " + evdev" : "");
    }

    ~Presenter() {
        link_.shutdown_socket();
        mic_.stop();
        audio_.stop_all();
        XDestroyWindow(dpy_, win_);
    }

    void run() {
        int64_t next_attempt = 0;
        while (!g_stop) {
            if (link_.broken()) {
                mic_.stop();
                audio_.stop_all();
                decoder_.clear(/*free_ctx=*/true);
                link_.close();
            }
            if (!link_.connected() && monotonic_ms() >= next_attempt) {
                next_attempt = monotonic_ms() + 500;
                if (link_.try_connect()) {
                    if (!tab_) send_window_size();
                    told_upright_ = false;
                    follow_picture();
                }
            }
            // Without the daemon nobody watches the gear: give the screen back. It repeats the layout four times a second.
            if (!link_.connected() || monotonic_ms() - last_layout_ > 2000) show(false);
            // The car's UI raises itself now and then. At most once a second, stack above QtCar while remaining
            // strictly below any mapped `EvuiOS` overlays, and pause raising completely when `no_raise_` is active.
            if (shown_ && covered_ && !no_raise_ && monotonic_ms() >= next_raise_) {
                next_raise_ = monotonic_ms() + 1000;
                raise_below_evuios_overlays();
            }
            evdev_touch_.try_reopen_if_needed(monotonic_ms());
            handle_x_events();
            evdev_touch_.drain([this](uint8_t phase, int slot, double sx, double sy) {
                on_evdev_touch(phase, slot, sx, sy);
            });
            if (!tab_ && !full_.visible() && (decoder_.wants_another_look() || decoder_.stayed_too_long())) redraw();
            XFlush(dpy_);
            pollfd fds[3] = {
                {ConnectionNumber(dpy_), POLLIN, 0},
                {link_.fd(), POLLIN, 0},
                {evdev_touch_.fd(), POLLIN, 0},
            };
            nfds_t nfds = 1;
            int link_idx = -1;
            int evdev_idx = -1;
            if (link_.connected()) {
                link_idx = int(nfds);
                fds[nfds++] = {link_.fd(), POLLIN, 0};
            }
            if (evdev_touch_.fd() >= 0) {
                evdev_idx = int(nfds);
                fds[nfds++] = {evdev_touch_.fd(), POLLIN, 0};
            }
            if (::poll(fds, nfds, 250) < 0 && errno != EINTR) return;
            if (fds[0].revents & (POLLHUP | POLLERR)) return; // The X server is gone.
            // Process X11 events (especially VisibilityNotify / ConfigureNotify) BEFORE draining evdev
            // so the first tap after a popup or QtCar raise sees up-to-date occlusion state.
            if (fds[0].revents & POLLIN) handle_x_events();
            if (link_idx >= 0 && (fds[link_idx].revents & (POLLIN | POLLHUP | POLLERR))) handle_daemon();
            if (evdev_idx >= 0 && (fds[evdev_idx].revents & (POLLIN | POLLHUP | POLLERR))) {
                handle_x_events();
                evdev_touch_.drain([this](uint8_t phase, int slot, double sx, double sy) {
                    on_evdev_touch(phase, slot, sx, sy);
                });
            }
        }
    }

private:
    Window create_window(const evui::tesla::ViewportRect& r) {
        const int screen = DefaultScreen(dpy_);
        Window w = XCreateSimpleWindow(dpy_, RootWindow(dpy_, screen), r.x, r.y, unsigned(r.width), unsigned(r.height), 0,
                                       BlackPixel(dpy_, screen), BlackPixel(dpy_, screen));
        // Tesla Infoz `QtCar` runs `SystemWindowManager` (`SubstructureRedirectMask`), which strips
        // `override_redirect` and banishes any top-level window whose `WM_NAME` is not in `isSpecialWindow`
        // (such as `"TeslaTest"`) off-screen to `(0, -height)` underneath `QtCar`.
        // Use `"TeslaTest"` as `WM_NAME` (with empty `WM_CLASS`, matching native diagnostic overlays)
        // so `SystemWindowManager` honors our on-screen geometry & Z-order above `QtCar`.
        XStoreName(dpy_, w, "TeslaTest");
        XSetWindowAttributes attrs{};
        attrs.override_redirect = True;
        XChangeWindowAttributes(dpy_, w, CWOverrideRedirect, &attrs);
        // Video overwrites every pixel; a background repaint before each resize would only flash black.
        XSetWindowBackgroundPixmap(dpy_, w, None);
        XSelectInput(dpy_, w, ExposureMask | ButtonPressMask | ButtonReleaseMask | Button1MotionMask | StructureNotifyMask | VisibilityChangeMask);
        return w;
    }

    void send_window_size() {
        std::vector<uint8_t> body;
        put_be16(body, uint16_t(video_rect_.width));
        put_be16(body, uint16_t(video_rect_.height));
        link_.send(kMsgWindowSize, body);
    }

    void send_touch(uint8_t phase, int slot, double x, double y) {
        // Throttle high-rate touchscreen move bursts (~83 Hz max per finger) so 200+ Hz evdev sensors
        // never flood wireless CarWith/CarPlay TCP channels or Android's 60 Hz UI thread.
        if (slot >= 0 && slot < int(last_move_ms_.size())) {
            const int64_t now_mono = monotonic_ms();
            if (phase == kMove) {
                if (now_mono - last_move_ms_[size_t(slot)] < 12) return;
                last_move_ms_[size_t(slot)] = now_mono;
            } else {
                last_move_ms_[size_t(slot)] = 0;
            }
        }
        std::vector<uint8_t> body{phase, uint8_t(slot)};
        double nx = 0, ny = 0;
        decoder_.locate(x, y, nx, ny);
        put_be_float(body, float(nx));
        put_be_float(body, float(ny));
        const uint64_t now = wall_ms();
        put_be32(body, uint32_t(now >> 32));
        put_be32(body, uint32_t(now));
        link_.send(kMsgTouchEvent, body);
    }

    bool on_picture(double x, double y) const {
        double nx = 0, ny = 0;
        return decoder_.locate(x, y, nx, ny);
    }

    void send_tap(uint8_t surface, int x, int y) {
        std::vector<uint8_t> body{surface};
        put_be16(body, uint16_t(std::max(x, 0)));
        put_be16(body, uint16_t(std::max(y, 0)));
        link_.send(kMsgUiTap, body);
    }

    /// Moves do not matter: a key counts where it was pressed.
    void send_key(uint8_t phase, int slot, double x, double y) {
        if (phase == kMove) return;
        std::vector<uint8_t> body{phase, uint8_t(slot)};
        put_be16(body, uint16_t(std::max(x, 0.0)));
        put_be16(body, uint16_t(std::max(y, 0.0)));
        link_.send(kMsgKeyboardTouch, body);
    }

    void request_keyframe() {
        const int64_t now = monotonic_ms();
        if (now - last_keyframe_request_ < 500) return;
        last_keyframe_request_ = now;
        link_.send(kMsgRequestKeyframe, {});
    }

    void handle_daemon() {
        const bool alive = link_.fill();
        uint8_t kind = 0, flags = 0;
        uint32_t len = 0;
        while (link_.connected()) {
            const uint8_t* body = link_.next(kind, flags, len);
            if (!body) break;
            switch (kind) {
                case kMsgVideoConfig:
                    if (len >= 4 && !decoder_.configure(flags == 1, read_be16(body), read_be16(body + 2), len >= 8 && read_be16(body + 6) == 1)) {
                        log_presenter_error("[evui-presenter] no decoder for this video format\n");
                    }
                    break;
                case kMsgVideoFrame:
                    // The daemon sends the next frames only as fast as these answers come back.
                    link_.send(kMsgVideoDone, {uint8_t(len > 12 && on_video(body + 12, len - 12))});
                    break;
                case kMsgAudioFrame:
                    if (len > 8) {
                        audio_.feed(flags, read_be32(body), body + 8, len - 8);
                    }
                    break;
                case kMsgAudioControl:
                    if (len >= 1) {
                        const uint8_t action = body[0];
                        if (action == 0) {
                            mic_.stop();
                            audio_.stop_all();
                        } else if (action == 1 && len >= 8) {
                            mic_.start(read_be32(body + 1), read_be16(body + 5), body[7] != 0);
                        } else if (action == 2) {
                            mic_.stop();
                        } else if (action == 3 && len >= 4) {
                            audio_.set_media_duck(body[1], read_be16(body + 2));
                        } else if (action == 4) {
                            audio_.flush_media();
                        }
                    }
                    break;
                case kMsgUiSurface:
                    if (len >= 4) on_ui_surface(flags, read_be16(body), read_be16(body + 2), body + 4, len - 4);
                    break;
                case kMsgUiSurfacePatch:
                    if (len >= 8) {
                        on_ui_surface_patch(flags, read_be16(body), read_be16(body + 2),
                                            read_be16(body + 4), read_be16(body + 6), body + 8, len - 8);
                    }
                    break;
                case kMsgLayout:
                    if (len == 6) {
                        const bool colour = decoder_.set_backdrop(unsigned(body[1]) << 16 | unsigned(body[2]) << 8 | body[3]);
                        const bool stands = decoder_.set_still(flags & kStill); // The note that says so comes right after this.
                        on_layout(body[0], flags, 0, 0, read_be16(body + 4));
                        if ((colour || stands) && !tab_ && !full_.visible()) redraw();
                    } else if (len == 1) on_layout(body[0], flags, 0, 0, 0);
                    else if (len == 7) on_layout(body[0], flags, read_be16(body + 1), read_be16(body + 3), read_be16(body + 5));
                    break;
                default:
                    break;
            }
        }
        if (!alive || !link_.connected()) {
            mic_.stop();
            audio_.stop_all();
            decoder_.clear(/*free_ctx=*/true);
            link_.close();
        }
    }

    /// Returns whether the picture went to the screen.
    bool on_video(const uint8_t* data, size_t len) {
        // Decode even under the UI, so the picture is ready the moment the UI goes away.
        // With a newer one waiting, showing this one would only put the screen further behind the finger.
        const bool show = !tab_ && !full_.visible() && !link_.has_newer_frame();
        const auto result = decoder_.decode(data, len, video_rect_, show);
        follow_picture();
        if (result == VideoDecoder::Result::kShown) {
            if (show) XFlush(dpy_);
            pending_since_ = -1;
            return show;
        }
        // One packet without a picture is normal decoder delay; half a second is a lost reference.
        const int64_t now = monotonic_ms();
        if (pending_since_ < 0) pending_since_ = now;
        if (result == VideoDecoder::Result::kBroken || now - pending_since_ > 500) request_keyframe();
        return false;
    }

    void on_ui_surface(uint8_t surface, int w, int h, const uint8_t* px, size_t bytes) {
        if (bytes != size_t(w) * size_t(h) * 4) return;
        if (surface == kSurfaceFull) {
            const bool was_visible = full_.visible();
            full_.update(w, h, px, bytes);
            if (full_.visible()) slim_ = false;
            shape_window();
            if (full_.visible()) full_.draw(tab_ ? 0 : video_rect_.x, tab_ ? 0 : video_rect_.y);
            else {
                if (was_visible && shown_ && !tab_ && !no_raise_) {
                    raise_below_evuios_overlays();
                }
                if (!tab_) redraw();
            }
            // The tab is one single button; it may change its looks under the finger.
            if (press_.on == kSurfaceFull && !tab_) press_.active = false;
        } else if (surface == kSurfaceOverlay || surface == kSurfaceEdge) {
            const Window win = surface == kSurfaceEdge ? edge_win_ : overlay_win_;
            UiSurface& shown = surface_of(win);
            shown.update(w, h, px, bytes);
            if (!shown.visible()) {
                XUnmapWindow(dpy_, win);
                if (slim_) shape_window();
                return;
            }
            if (surface == kSurfaceEdge && h >= rect_.height - 4) {
                shown.clear_shape();
            } else {
                shown.apply_shape();
            }
            const bool edge_mismatch = surface == kSurfaceEdge
                && ((side_cluster_ && h < rect_.height - 4) || (!side_cluster_ && h >= rect_.height - 4));
            if (edge_mismatch) {
                XUnmapWindow(dpy_, win);
                return;
            }
            place_children();
            XMapRaised(dpy_, win);
            shown.draw();
        } else if (surface == kSurfaceKeyboard) {
            const bool resized = w != keyboard_.width() || h != keyboard_.height();
            keyboard_.update(w, h, px, bytes);
            if (resized) place_children(); // The grip makes room.
            if (!keyboard_.visible()) {
                XUnmapWindow(dpy_, keyboard_win_);
                if (slim_) shape_window();
                return;
            }
            if (resized) {
                place_keyboard();
                keyboard_.apply_shape();
            }
            if (slim_) shape_window();
            XMapWindow(dpy_, keyboard_win_);
            keyboard_.draw();
        }
    }

    void on_ui_surface_patch(uint8_t surface, int total_w, int total_h, int y0, int band_h, const uint8_t* px, size_t bytes) {
        if (surface == kSurfaceFull) {
            if (!full_.patch(total_w, total_h, y0, band_h, px, bytes)) {
                request_keyframe();
                return;
            }
            if (tab_) full_.apply_shape();
            full_.draw_band(tab_ ? 0 : video_rect_.x, tab_ ? 0 : video_rect_.y, y0, band_h);
        } else if (surface == kSurfaceOverlay || surface == kSurfaceEdge) {
            const Window win = surface == kSurfaceEdge ? edge_win_ : overlay_win_;
            UiSurface& shown = surface_of(win);
            if (!shown.patch(total_w, total_h, y0, band_h, px, bytes)) return;
            const bool full_height_edge = (surface == kSurfaceEdge && total_h >= rect_.height - 4);
            if (!full_height_edge) {
                shown.apply_shape();
                if (slim_) shape_window();
            }
            shown.draw_band(0, 0, y0, band_h);
        } else if (surface == kSurfaceKeyboard) {
            if (!keyboard_.patch(total_w, total_h, y0, band_h, px, bytes)) return;
            keyboard_.draw_band(0, 0, y0, band_h);
        }
    }

    /// The same place on the screen in both windows. Navigation apps list what they find at the left, where it stays in sight.
    void place_keyboard() {
        keyboard_at_ = {
            video_rect_.x + video_rect_.width - keyboard_.width(),
            video_rect_.y + video_rect_.height - keyboard_.height(),
            keyboard_.width(),
            keyboard_.height(),
        };
        XMoveResizeWindow(dpy_, keyboard_win_,
                          keyboard_at_.x,
                          keyboard_at_.y,
                          unsigned(keyboard_at_.width), unsigned(keyboard_at_.height));
    }

    bool is_side_cluster_strip() const { return side_cluster_ && edge_.visible() && edge_.height() >= rect_.height - 4; }

    /// Everything else that hangs on the edge is at least one button wide.
    bool is_grip() const { return !side_cluster_ && edge_.visible() && edge_.width() < 76; }

    /// Where an upright phone's picture begins, or the projection area.
    int left_edge() const { return slim_ && !full_.visible() ? slim_area_.x : video_rect_.x; }

    /// Notes stand at the right: navigation apps show the next turn at the top left. The one about a picture that stands
    /// still belongs in the middle of it. What hangs on the left edge keeps to its row, also when it grows. `pulled`: how
    /// far the finger has taken the grip. To the left it only gives a little, or it would slip out of the window.
    void place_children(int pulled = 0) {
        using namespace evui::tesla;
        if (overlay_.visible()) {
            const int right = video_rect_.x + video_rect_.width - overlay_.width() - 24;
            const int keys = keyboard_.visible() ? keyboard_.height() : 0;
            const bool still = decoder_.still();
            overlay_at_ = {std::max(video_rect_.x, still ? std::min((left_edge() + video_rect_.x + video_rect_.width - overlay_.width()) / 2, right) : right),
                           still ? std::max(24, (video_rect_.height - keys - overlay_.height()) / 2) : 24, overlay_.width(), overlay_.height()};
            place(overlay_win_, overlay_at_);
        }
        if (edge_.visible()) {
            const bool full_height_edge = edge_.height() >= rect_.height - 4;
            if (side_cluster_ != full_height_edge) {
                XUnmapWindow(dpy_, edge_win_);
            } else if (side_cluster_) {
                const int cx = side_cluster_rhd_ ? std::max(0, rect_.width - edge_.width()) : 0;
                edge_at_ = {cx, 0, edge_.width(), edge_.height()};
                place(edge_win_, edge_at_);
                XMapRaised(dpy_, edge_win_);
                edge_.draw();
            } else {
                const int x = std::max(video_rect_.x, std::min(left_edge(), video_rect_.x + video_rect_.width - edge_.width()));
                const bool above_keys = keyboard_.visible() && x + edge_.width() > video_rect_.x + video_rect_.width - keyboard_.width();
                const int y = beside_edge(edge_.height(), tab_y_, above_keys ? keyboard_.height() : 0) - kFullWidthRect.y;
                edge_at_ = {x + std::max(pulled, -10), y, edge_.width(), edge_.height()};
                place(edge_win_, edge_at_);
                if (!pulled) {
                    XMapRaised(dpy_, edge_win_);
                    edge_.draw();
                }
            }
        }
        if (slim_) shape_window();
    }

    void place(Window win, const evui::tesla::Area& at) {
        XMoveResizeWindow(dpy_, win, at.x, at.y, unsigned(at.width), unsigned(at.height));
    }

    /// The grip is thinner than a finger, so what lands beside it counts as well.
    bool near_grip(double x, double y) const {
        return is_grip() && x >= edge_at_.x - 24 && x < edge_at_.x + edge_at_.width + 24 && y >= edge_at_.y - 24 && y < edge_at_.y + edge_at_.height + 24;
    }

    void redraw() {
        decoder_.show_again(video_rect_);
        follow_picture();
    }

    /// An upright phone takes only as much of the screen as it fills; the car's map stays visible and usable beside it.
    void follow_picture() {
        if (decoder_.upright() != told_upright_ && link_.connected()) {
            told_upright_ = decoder_.upright();
            link_.send(kMsgUpright, {uint8_t(told_upright_)});
        }
        const bool slim = decoder_.upright() && !full_.visible() && decoder_.picture_area().width > 0;
        if (slim == slim_ && (!slim || decoder_.picture_area() == slim_area_)) return;
        slim_ = slim;
        slim_area_ = decoder_.picture_area();
        place_children();
        shape_window();
    }

    /// The tab has a shape of its own, and so has a picture with something floating over it.
    void shape_window() {
        if (slim_ && !full_.visible()) {
            XRectangle r{int16_t(slim_area_.x), 0, uint16_t(slim_area_.width), uint16_t(slim_area_.y + slim_area_.height)};
            XShapeCombineRectangles(dpy_, win_, ShapeBounding, 0, 0, &r, 1, ShapeSet, Unsorted);
            if (overlay_.visible()) XShapeCombineShape(dpy_, win_, ShapeBounding, overlay_at_.x, overlay_at_.y, overlay_win_, ShapeBounding, ShapeUnion);
            if (edge_.visible()) XShapeCombineShape(dpy_, win_, ShapeBounding, edge_at_.x, edge_at_.y, edge_win_, ShapeBounding, ShapeUnion);
            if (keyboard_.visible()) XShapeCombineShape(dpy_, win_, ShapeBounding, keyboard_at_.x, keyboard_at_.y, keyboard_win_, ShapeBounding, ShapeUnion);
            shaped_ = true;
            return;
        }
        const bool tab = tab_ && full_.visible() && full_.width() == rect_.width && full_.height() == rect_.height;
        if (tab) full_.apply_shape();
        else if (shaped_) XShapeCombineMask(dpy_, win_, ShapeBounding, 0, 0, None, ShapeSet);
        shaped_ = tab;
    }

    /// Ensures `win_` sits strictly above `QtCar` while remaining strictly below all mapped statusbar/HUD
    /// overlays (`WM_NAME` starting with `"EvuiOs"`, `WM_CLASS` starting with `"evuios"`, or compact `"TeslaTest"`
    /// statusbar/panel windows).
    ///
    /// Performs zero X11 stack changes when the invariant already holds (eliminating 1 Hz `ConfigureRequest`
    /// traffic in `QtCar` `SystemWindowManager` logs).
    void raise_below_evuios_overlays() {
        XSync(dpy_, False);
        auto prev_handler = XSetErrorHandler([](Display*, XErrorEvent*) -> int { return 0; });

        const Window root = DefaultRootWindow(dpy_);
        Window root_ret = None, parent_ret = None;
        Window* children = nullptr;
        unsigned int nchildren = 0;
        std::vector<Window> mapped_overlays;
        int my_idx = -1;
        int qtcar_idx = -1;
        bool overlay_below_us = false;

        if (XQueryTree(dpy_, root, &root_ret, &parent_ret, &children, &nchildren) && children) {
            for (unsigned int i = 0; i < nchildren; ++i) {
                if (children[i] == win_) {
                    my_idx = int(i);
                    break;
                }
            }
            for (unsigned int i = 0; i < nchildren; ++i) {
                const Window cand = children[i];
                if (cand == win_) continue;
                XWindowAttributes attr{};
                if (!XGetWindowAttributes(dpy_, cand, &attr) || attr.map_state != IsViewable) {
                    continue;
                }
                char* wm_name = nullptr;
                const bool has_name = (XFetchName(dpy_, cand, &wm_name) && wm_name != nullptr);
                const bool is_qtcar = has_name && std::strcmp(wm_name, "QtCar") == 0;
                bool is_overlay = has_name && (std::strncmp(wm_name, "EvuiOs", 6) == 0
                    || (std::strcmp(wm_name, "TeslaTest") == 0 && attr.height < 900));
                if (wm_name) XFree(wm_name);

                if (!is_overlay) {
                    XClassHint ch{};
                    if (XGetClassHint(dpy_, cand, &ch)) {
                        if ((ch.res_name && std::strncmp(ch.res_name, "evuios", 6) == 0)
                            || (ch.res_class && std::strncmp(ch.res_class, "EvuiOs", 6) == 0)) {
                            is_overlay = true;
                        }
                        if (ch.res_name) XFree(ch.res_name);
                        if (ch.res_class) XFree(ch.res_class);
                    }
                }

                if (is_qtcar) {
                    qtcar_idx = int(i);
                } else if (is_overlay) {
                    mapped_overlays.push_back(cand);
                    if (my_idx >= 0 && int(i) < my_idx) {
                        overlay_below_us = true;
                    }
                }
            }
            XFree(children);
        } else {
            qtcar_idx = 0;
        }

        const bool qtcar_above_us = (my_idx < 0) || (qtcar_idx >= 0 && qtcar_idx > my_idx);
        if (qtcar_above_us || overlay_below_us) {
            if (qtcar_above_us) {
                XRaiseWindow(dpy_, win_);
            }
            for (Window ew : mapped_overlays) {
                XRaiseWindow(dpy_, ew);
            }
        }

        XSync(dpy_, False);
        XSetErrorHandler(prev_handler);
    }

    /// The daemon decides from gear and cameras; hidden is the default.
    void show(bool wanted) {
        if (wanted == shown_) return;
        shown_ = wanted;
        if (wanted) {
            XMapWindow(dpy_, win_);
            if (!no_raise_) {
                raise_below_evuios_overlays();
            }
        } else {
            evdev_owned_.fill(false);
            evdev_on_keyboard_.fill(false);
            on_phone_.fill(false);
            ui_touch_slot_ = -1;
            press_.active = false;
            video_pressed_ = false;
            covered_ = false;
            fully_obscured_ = false;
            XUnmapWindow(dpy_, win_);
        }
    }

    /// The tab grows to the left when it has something to say, so it comes with its size.
    void on_layout(uint8_t mode, uint8_t flags, int tab_w, int tab_h, int tab_y) {
        using namespace evui::tesla;
        constexpr uint8_t kTab = 3;
        last_layout_ = monotonic_ms();
        no_raise_ = (flags & kNoRaise) != 0;
        // Under the finger, and until the daemon has heard about it, the tab and the grip stay where they were dragged.
        const bool dragged = (press_.active && press_.sliding) || last_layout_ < tab_moved_until_;
        const bool moved = mode != 0 && !dragged && std::exchange(tab_y_, tab_y) != tab_y;
        ViewportRect r{};
        bool next_cluster = false;
        bool next_rhd = false;
        switch (mode) {
            case uint8_t(ViewportMode::RightSplit): r = kRightSplitRect; break;
            case uint8_t(ViewportMode::FullWidth): r = kFullWidthRect; break;
            case uint8_t(ViewportMode::SideCluster):
                r = kFullWidthRect;
                next_cluster = true;
                next_rhd = (flags & kRhd) != 0;
                break;
            case kTab:
                if (tab_w <= 0 || tab_h <= 0) return;
                r = tab_rect(tab_w, tab_h, tab_y_);
                break;
            default: show(false); return;
        }
        const bool was_tab = tab_;
        const bool next_tab = (mode == kTab);
        // Mark `tab_` BEFORE resizing so collapsing into an 88x128 tab never redraws video or reports
        // tab dimensions as the projection viewport size.
        tab_ = next_tab;

        const Area next_video = next_cluster
            ? (next_rhd ? Area{0, 0, std::max(1, r.width - kSideClusterWidth), r.height}
                        : Area{kSideClusterWidth, 0, std::max(1, r.width - kSideClusterWidth), r.height})
            : Area{0, 0, r.width, r.height};
        const bool cluster_changed = (side_cluster_ != next_cluster) || (side_cluster_rhd_ != next_rhd) || !(video_rect_ == next_video);
        const int old_video_w = video_rect_.width;
        side_cluster_ = next_cluster;
        side_cluster_rhd_ = next_rhd;
        video_rect_ = next_video;

        if (r.x != placed_x_ || r.y != placed_y_ || r.width != rect_.width || r.height != rect_.height) {
            placed_x_ = r.x;
            placed_y_ = r.y;
            XMoveResizeWindow(dpy_, win_, r.x, r.y, unsigned(r.width), unsigned(r.height));
        }
        // Not left to ConfigureNotify: what floats over the picture is placed relative to this size.
        const bool size_changed = (r.width != rect_.width || r.height != rect_.height);
        resized(r.width, r.height, old_video_w, was_tab);
        if (!tab_ && cluster_changed && !size_changed) {
            if (!was_tab && !full_.visible()) decoder_.window_changed(old_video_w);
            send_window_size();
            if (!full_.visible()) redraw();
            else full_.draw(video_rect_.x, video_rect_.y);
            if (keyboard_.visible()) place_keyboard();
            place_children();
        } else if (!tab_ && was_tab && !size_changed) {
            send_window_size();
            if (!full_.visible()) redraw();
            else full_.draw(video_rect_.x, video_rect_.y);
        } else if (moved) {
            if (keyboard_.visible()) place_keyboard();
            place_children();
        }
        if (was_tab != next_tab) {
            shape_window();
        }
        const bool was_shown = shown_;
        show(true);
        // If `win_` was already mapped (e.g. as a minimized `ThinTab` while QtCar raised above it),
        // `show(true)` is a no-op; explicitly ensure active projection raises above QtCar immediately.
        if (was_shown && !next_tab && !no_raise_ && (was_tab || size_changed || cluster_changed)) {
            raise_below_evuios_overlays();
        }
    }

    void resized(int w, int h, int prev_video_w = -1, bool from_tab = false) {
        if (w == rect_.width && h == rect_.height) return;
        const int old_video_w = prev_video_w > 0 ? prev_video_w : video_rect_.width;
        if (!tab_ && !from_tab && !full_.visible()) decoder_.window_changed(old_video_w);
        rect_.width = std::max(w, 1);
        rect_.height = std::max(h, 1);
        if (side_cluster_) {
            video_rect_ = side_cluster_rhd_
                ? evui::tesla::Area{0, 0, std::max(1, rect_.width - evui::tesla::kSideClusterWidth), rect_.height}
                : evui::tesla::Area{evui::tesla::kSideClusterWidth, 0, std::max(1, rect_.width - evui::tesla::kSideClusterWidth), rect_.height};
        } else {
            video_rect_ = {0, 0, rect_.width, rect_.height};
        }
        if (!tab_) {
            send_window_size();
            if (!full_.visible()) redraw();
        }
        if (keyboard_.visible()) place_keyboard();
        place_children();
    }

    void handle_x_events() {
        while (XPending(dpy_)) {
            XEvent ev;
            XNextEvent(dpy_, &ev);
            if (ev.type == GenericEvent && ev.xcookie.extension == touch_.opcode()) {
                if (XGetEventData(dpy_, &ev.xcookie)) {
                    on_multitouch(ev.xcookie.evtype, *static_cast<XIDeviceEvent*>(ev.xcookie.data));
                    XFreeEventData(dpy_, &ev.xcookie);
                }
                continue;
            }
            switch (ev.type) {
                case VisibilityNotify:
                    if (ev.xvisibility.window == win_) {
                        covered_ = ev.xvisibility.state != VisibilityUnobscured;
                        fully_obscured_ = ev.xvisibility.state == VisibilityFullyObscured;
                    }
                    break;
                case Expose:
                    if (ev.xexpose.count != 0) break;
                    if (ev.xexpose.window == win_ && !tab_ && !full_.visible()) redraw();
                    else if (ev.xexpose.window == win_ && full_.visible()) full_.draw(tab_ ? 0 : video_rect_.x, tab_ ? 0 : video_rect_.y);
                    else if (ev.xexpose.window != win_) surface_of(ev.xexpose.window).draw();
                    break;
                case ConfigureNotify:
                    if (ev.xconfigure.window == win_) resized(ev.xconfigure.width, ev.xconfigure.height);
                    break;
                case ButtonPress:
                    if (ev.xbutton.button == Button1) on_pointer(kDown, ev.xbutton.window, ev.xbutton.x, ev.xbutton.y, ev.xbutton.x_root, ev.xbutton.y_root);
                    break;
                case MotionNotify:
                    on_pointer(kMove, ev.xmotion.window, ev.xmotion.x, ev.xmotion.y, ev.xmotion.x_root, ev.xmotion.y_root);
                    break;
                case ButtonRelease:
                    if (ev.xbutton.button == Button1) on_pointer(kUp, ev.xbutton.window, ev.xbutton.x, ev.xbutton.y, ev.xbutton.x_root, ev.xbutton.y_root);
                    break;
                default: break;
            }
        }
    }

    UiSurface& surface_of(Window w) { return w == edge_win_ ? edge_ : w == overlay_win_ ? overlay_ : w == keyboard_win_ ? keyboard_ : full_; }

    void on_multitouch(int type, const XIDeviceEvent& e) {
        const int slot = touch_.slot_for(uint32_t(e.detail), type == XI_TouchBegin);
        if (slot < 0) return;
        const uint8_t phase = type == XI_TouchBegin ? kDown : type == XI_TouchUpdate ? kMove : kUp;
        if (e.event == keyboard_win_) {
            send_key(phase, slot, e.event_x, e.event_y);
            if (phase == kUp) touch_.release(slot);
            return;
        }
        bool& on_phone = on_phone_[size_t(slot)];
        // Whichever window the server picks for a touch: what floats over the picture is not the phone.
        const auto [over, at] = floating_at(e.event_x, e.event_y);
        if (phase == kDown) on_phone = !full_.visible() && over == win_ && on_picture(e.event_x, e.event_y) && !press_.active && !(slot == 0 && near_grip(e.event_x, e.event_y));
        if (on_phone) {
            send_touch(phase, slot, e.event_x, e.event_y);
        } else if (slot == 0) {
            // The daemon-drawn UI only knows one finger.
            on_pointer(phase, over, int(e.event_x) - at.x, int(e.event_y) - at.y, int(e.root_x), int(e.root_y));
        }
        if (phase == kUp) touch_.release(slot);
    }

    /// Returns true when screen coordinate `(sx, sy)` is occluded by ANY viewable top-level X11 window
    /// stacked strictly above `win_` (including QtCar, EvuiOS QuickPanel, HUDs, or other EvuiOS apps).
    bool point_occluded_by_window_above(double sx, double sy) {
        if (fully_obscured_) return true;
        if (!covered_) return false;
        static thread_local bool s_x11_err = false;
        s_x11_err = false;
        auto prev_handler = XSetErrorHandler([](Display*, XErrorEvent*) -> int {
            s_x11_err = true;
            return 0;
        });
        bool hit = false;
        Window root_ret = None, parent_ret = None;
        Window* children = nullptr;
        unsigned int nchildren = 0;
        if (XQueryTree(dpy_, DefaultRootWindow(dpy_), &root_ret, &parent_ret, &children, &nchildren) && children) {
            unsigned int start_idx = nchildren;
            for (unsigned int i = 0; i < nchildren; ++i) {
                if (children[i] == win_) {
                    start_idx = i + 1;
                    break;
                }
            }
            for (unsigned int i = start_idx; i < nchildren; ++i) {
                const Window cand = children[i];
                s_x11_err = false;
                XWindowAttributes attr{};
                if (!XGetWindowAttributes(dpy_, cand, &attr) || s_x11_err ||
                    attr.map_state != IsViewable || attr.c_class == InputOnly) {
                    continue;
                }
                if (sx < attr.x || sx >= attr.x + attr.width || sy < attr.y || sy >= attr.y + attr.height) {
                    continue;
                }
                int nrects = -1, ordering = 0;
                const double rx = sx - double(attr.x);
                const double ry = sy - double(attr.y);
                s_x11_err = false;
                XRectangle* rects = XShapeGetRectangles(dpy_, cand, ShapeBounding, &nrects, &ordering);
                if (s_x11_err) {
                    if (rects) XFree(rects);
                    continue; // Window vanished (BadWindow); do not swallow taps for closed popups.
                }
                bool in_bounds = false;
                if (rects && nrects > 0) {
                    for (int j = 0; j < nrects; ++j) {
                        if (rx >= rects[j].x && rx < rects[j].x + rects[j].width &&
                            ry >= rects[j].y && ry < rects[j].y + rects[j].height) {
                            in_bounds = true;
                            break;
                        }
                    }
                    XFree(rects);
                } else {
                    if (rects) XFree(rects);
                    in_bounds = (nrects < 0); // nrects == 0 means empty shape; < 0 (no X error) means XShape unsupported.
                }
                if (!in_bounds) continue;
                int in_nrects = -1, in_ordering = 0;
                s_x11_err = false;
                XRectangle* in_rects = XShapeGetRectangles(dpy_, cand, ShapeInput, &in_nrects, &in_ordering);
                if (s_x11_err) {
                    if (in_rects) XFree(in_rects);
                    continue;
                }
                if (in_rects && in_nrects > 0) {
                    for (int j = 0; j < in_nrects; ++j) {
                        if (rx >= in_rects[j].x && rx < in_rects[j].x + in_rects[j].width &&
                            ry >= in_rects[j].y && ry < in_rects[j].y + in_rects[j].height) {
                            hit = true;
                            break;
                        }
                    }
                    XFree(in_rects);
                } else {
                    if (in_rects) XFree(in_rects);
                    // in_nrects == 0 means explicitly click-through transparent overlay (e.g. non-interactive HUD).
                    if (in_nrects < 0) hit = true;
                }
                if (hit) break;
            }
            XFree(children);
        }
        XSetErrorHandler(prev_handler);
        return hit;
    }

    void on_evdev_touch(uint8_t phase, int slot, double sx, double sy) {
        if (slot < 0 || slot >= int(evdev_owned_.size())) return;
        const double lx = sx - double(placed_x_);
        const double ly = sy - double(placed_y_);
        auto in_area = [](double x, double y, const evui::tesla::Area& a) {
            return a.width > 0 && a.height > 0 && x >= a.x && x < a.x + a.width && y >= a.y && y < a.y + a.height;
        };
        if (phase == kDown) {
            bool hit = shown_ && !fully_obscured_ && !(no_raise_ && covered_) && placed_x_ >= 0 &&
                       lx >= 0.0 && lx < double(rect_.width) && ly >= 0.0 && ly < double(rect_.height);
            if (hit && point_occluded_by_window_above(sx, sy)) {
                hit = false;
            }
            if (hit && slim_ && !full_.visible()) {
                hit = in_area(lx, ly, slim_area_) ||
                      (overlay_.visible() && in_area(lx, ly, overlay_at_)) ||
                      (edge_.visible() && in_area(lx, ly, edge_at_)) ||
                      (keyboard_.visible() && in_area(lx, ly, keyboard_at_));
            }
            evdev_owned_[size_t(slot)] = hit;
            evdev_on_keyboard_[size_t(slot)] = hit && keyboard_.visible() && in_area(lx, ly, keyboard_at_);
        }
        if (!evdev_owned_[size_t(slot)]) return;
        if (evdev_on_keyboard_[size_t(slot)]) {
            send_key(phase, slot, lx - double(keyboard_at_.x), ly - double(keyboard_at_.y));
            if (phase == kUp) {
                evdev_owned_[size_t(slot)] = false;
                evdev_on_keyboard_[size_t(slot)] = false;
            }
            return;
        }
        bool& on_phone = on_phone_[size_t(slot)];
        const auto [over, at] = floating_at(lx, ly);
        if (phase == kDown) {
            const bool near_edge_grip = (ui_touch_slot_ < 0 || ui_touch_slot_ == slot) && near_grip(lx, ly);
            on_phone = !tab_ && !full_.visible() && over == win_ && on_picture(lx, ly) && !press_.active && !near_edge_grip;
            if (!on_phone && ui_touch_slot_ < 0) {
                ui_touch_slot_ = slot;
            }
        }
        if (on_phone) {
            send_touch(phase, slot, lx, ly);
        } else if (slot == ui_touch_slot_) {
            on_pointer(phase, over, int(lx) - at.x, int(ly) - at.y, int(sx), int(sy));
        }
        if (phase == kUp) {
            evdev_owned_[size_t(slot)] = false;
            evdev_on_keyboard_[size_t(slot)] = false;
            on_phone = false;
            if (slot == ui_touch_slot_) ui_touch_slot_ = -1;
        }
    }

    /// What lies there over the picture, and where it begins.
    std::pair<Window, evui::tesla::Area> floating_at(double x, double y) const {
        auto holds = [&](const evui::tesla::Area& a) { return x >= a.x && x < a.x + a.width && y >= a.y && y < a.y + a.height; };
        if (edge_.visible() && holds(edge_at_)) return {edge_win_, edge_at_};
        if (overlay_.visible() && holds(overlay_at_)) return {overlay_win_, overlay_at_};
        return {win_, {}};
    }

    void on_pointer(uint8_t phase, Window target, int x, int y, int root_x, int root_y) {
        if (target == keyboard_win_) {
            send_key(phase, 0, x, y);
            return;
        }
        const uint8_t on = target == overlay_win_ ? kSurfaceOverlay
                           : target == edge_win_ || (target == win_ && near_grip(x, y)) ? kSurfaceEdge
                                                                                          : kSurfaceFull;
        if (phase == kDown) press_.active = false; // Its end got lost, for instance with the window.
        if (!press_.active && !full_.visible() && (phase != kDown || on == kSurfaceFull)) {
            // A press that started on the UI must not end as a lone "up" on the phone.
            if (phase == kDown) video_pressed_ = on_picture(x, y);
            if (video_pressed_) send_touch(phase, 0, x, y);
            if (phase == kUp) video_pressed_ = false;
            return;
        }
        if (phase == kDown) {
            press_ = {true, false, false, false, on, 0, x, y, root_x, root_y};
        } else if (press_.active && phase == kMove) {
            const int dx = root_x - press_.root_x, dy = root_y - press_.root_y;
            if (std::abs(dx) > kDragSlop || std::abs(dy) > kDragSlop) press_.dragged = true;
            const bool tab = tab_ && press_.on == kSurfaceFull;
            const bool edge = press_.on == kSurfaceEdge && !is_side_cluster_strip();
            if (press_.pulled || (!tab && !edge)) return;
            if ((tab || is_grip()) && (press_.sliding || (std::abs(dy) > kDragSlop && std::abs(dy) > std::abs(dx)))) {
                slide(dy);
            } else if (std::abs(dx) >= (tab ? kPullTab : kPullGrip)) {
                // Answered while the finger is still down; one drag is one step.
                press_.pulled = true;
                link_.send(kMsgUiPull, {uint8_t(dx > 0)});
                place_children();
            } else if (edge && press_.dragged) {
                place_children(dx);
            }
        } else if (press_.active && phase == kUp) {
            press_.active = false;
            if (press_.sliding) {
                press_.sliding = false;
                tab_moved_until_ = monotonic_ms() + 1000;
                link_.send(kMsgTabMoved, {uint8_t(tab_y_ >> 8), uint8_t(tab_y_)});
            } else if (press_.dragged) {
                if (press_.on == kSurfaceEdge && !press_.pulled) place_children();
            } else if (tab_ && press_.on == kSurfaceFull) {
                send_tap(kSurfaceFull, rect_.width / 2, rect_.height / 2);
            } else if (press_.on == kSurfaceEdge && is_grip()) {
                send_tap(kSurfaceEdge, edge_.width() / 2, edge_.height() / 2);
            } else if (press_.on == kSurfaceFull && !tab_) {
                send_tap(kSurfaceFull, press_.x - video_rect_.x, press_.y - video_rect_.y);
            } else {
                send_tap(press_.on, press_.x, press_.y);
            }
        }
    }

    /// Along the edge only, following the finger.
    void slide(int dy) {
        using namespace evui::tesla;
        const int height = tab_ ? rect_.height : edge_.height();
        if (!press_.sliding) {
            press_.sliding = true;
            press_.from_y = tab_ ? tab_y_ : edge_at_.y + kFullWidthRect.y + height / 2; // Where it is seen, above the keyboard too.
        }
        const int top = beside_edge(height, press_.from_y + dy);
        tab_y_ = top + height / 2;
        if (tab_) {
            placed_y_ = top;
            XMoveWindow(dpy_, win_, kFullWidthRect.width - rect_.width, top);
        } else {
            place_children();
        }
    }

    static constexpr int kDragSlop = 16;
    static constexpr int kPullGrip = 90;
    static constexpr int kPullTab = 40;

    struct Press {
        bool active = false;
        bool dragged = false;
        bool pulled = false;
        bool sliding = false;
        uint8_t on = kSurfaceFull;
        int from_y = 0;
        int x = 0, y = 0, root_x = 0, root_y = 0;
    };

    Display* dpy_;
    DaemonLink link_;
    evui::tesla::ViewportRect rect_;
    evui::tesla::Area video_rect_;
    Window win_;
    Window overlay_win_ = None;
    Window edge_win_ = None;
    Window keyboard_win_ = None;
    VideoDecoder decoder_;
    evui::tesla::TeslaAudioEngine audio_;
    evui::tesla::TeslaMicCapture mic_;
    UiSurface full_;
    UiSurface overlay_;
    UiSurface edge_;
    UiSurface keyboard_;
    MultiTouch touch_;
    EvdevTouch evdev_touch_;
    Press press_;
    bool video_pressed_ = false;
    bool shown_ = false;
    bool covered_ = false;
    bool fully_obscured_ = false;
    bool no_raise_ = false;
    int ui_touch_slot_ = -1;
    int64_t next_raise_ = 0;
    int64_t last_layout_ = 0;
    bool tab_ = false;
    int tab_y_ = 0;
    int64_t tab_moved_until_ = 0;
    int placed_x_ = -1;
    int placed_y_ = -1;
    bool side_cluster_ = false;
    bool side_cluster_rhd_ = false;
    bool shaped_ = false;
    bool slim_ = false;
    evui::tesla::Area slim_area_{};
    evui::tesla::Area overlay_at_{};
    evui::tesla::Area edge_at_{};
    evui::tesla::Area keyboard_at_{};
    bool told_upright_ = false;
    std::array<bool, 10> on_phone_{};
    std::array<bool, 10> evdev_owned_{};
    std::array<bool, 10> evdev_on_keyboard_{};
    std::array<int64_t, 10> last_move_ms_{};
    int64_t pending_since_ = -1;
    int64_t last_keyframe_request_ = -1000;
};

int check_vaapi(Display* dpy) {
    VADisplay va_dpy = vaGetDisplay(dpy);
    int major = 0, minor = 0;
    if (!va_dpy || vaInitialize(va_dpy, &major, &minor) != VA_STATUS_SUCCESS) {
        log_presenter_error("[evui-presenter] vaInitialize failed\n");
        return 2;
    }
    const char* vendor = vaQueryVendorString(va_dpy);
    const bool h264 = avcodec_find_decoder(AV_CODEC_ID_H264) != nullptr;
    const bool hevc = avcodec_find_decoder(AV_CODEC_ID_HEVC) != nullptr;
    std::printf("VA-API %d.%d vendor=\"%s\" h264=%s hevc=%s\n", major, minor, vendor ? vendor : "unknown",
                h264 ? "ok" : "missing", hevc ? "ok" : "missing");
    vaTerminate(va_dpy);
    return (h264 && hevc) ? 0 : 3;
}

} // namespace

int main(int argc, char** argv) {
    const char* sock_path = "/run/evui-tesla-presenter.sock";
    auto rect = evui::tesla::kFullWidthRect;
    bool check_only = false;
    bool check_audio = false;
    bool check_mic = false;
    for (int i = 1; i < argc; ++i) {
        if (!std::strcmp(argv[i], "--version") || !std::strcmp(argv[i], "-V")) {
            std::puts("0.11.4 (x11-vaapi-pipewire)");
            return 0;
        } else if (!std::strcmp(argv[i], "--check-vaapi")) {
            check_only = true;
        } else if (!std::strcmp(argv[i], "--check-audio")) {
            check_audio = true;
        } else if (!std::strcmp(argv[i], "--check-mic")) {
            check_mic = true;
        } else if (!std::strcmp(argv[i], "--ipc-socket") && i + 1 < argc) {
            sock_path = argv[++i];
        } else if (!std::strcmp(argv[i], "--split")) {
            rect = evui::tesla::kRightSplitRect;
        }
    }
    if (check_audio) return evui::tesla::TeslaAudioEngine::self_test();
    if (check_mic) return evui::tesla::TeslaMicCapture::self_test();

    // Suppress noisy FFmpeg AV_LOG_INFO frame-drop chatter so EvuiOS's 1 MiB log ring retains real faults.
    av_log_set_level(AV_LOG_ERROR);

    struct sigaction sa{};
    sa.sa_handler = [](int) { g_stop = 1; };
    ::sigaction(SIGTERM, &sa, nullptr);
    ::sigaction(SIGINT, &sa, nullptr);

    XInitThreads();
    Display* dpy = XOpenDisplay(nullptr);
    if (!dpy) {
        log_presenter_error("[evui-presenter] failed to open X11 DISPLAY\n");
        return 1;
    }
    if (check_only) {
        const int rc = check_vaapi(dpy);
        XCloseDisplay(dpy);
        return rc;
    }
    { Presenter(dpy, sock_path, rect).run(); }
    XCloseDisplay(dpy);
    return 0;
}

#else
int main() { return 0; }
#endif
