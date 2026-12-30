#pragma once

#if defined(__linux__)

#include <alsa/asoundlib.h>
#include <opus/opus.h>
extern "C" {
#include <libavcodec/avcodec.h>
#include <libavutil/channel_layout.h>
#include <libavutil/opt.h>
#include <libswresample/swresample.h>
}

#include <algorithm>
#include <array>
#include <atomic>
#include <cerrno>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstring>
#include <deque>
#include <functional>
#include <mutex>
#include <sstream>
#include <string>
#include <sys/socket.h>
#include <sys/un.h>
#include <thread>
#include <unistd.h>
#include <vector>

namespace evui::tesla {

/// Safe ref-counted acquisition of Tesla's `mediaserver` cabin audio route via `/var/run/audiod/audiod.sock`.
/// Never disables a stream owned by Tesla native media or another service.
class AudiodRoute {
public:
    explicit AudiodRoute(const char* sock_path = "/var/run/audiod/audiod.sock") : path_(sock_path) {}

    bool acquire() {
        std::lock_guard<std::mutex> lock(mu_);
        if (users_ == 0) {
            auto st = query_status();
            if (st == State::Absent) {
                std::string reply;
                if (!request("stream evui enable mediaserver cabin\n", reply)) {
                    disable_if_owned();
                    return false;
                }
                st = State::Owned;
            }
            if (st != State::Owned && st != State::Shared) return false;
            owned_ = (st == State::Owned);
            std::fprintf(stderr, "[evui-audio] audiod mediaserver cabin %s\n", owned_ ? "acquired" : "shared");
        }
        ++users_;
        return true;
    }

    void release() {
        std::lock_guard<std::mutex> lock(mu_);
        if (users_ > 0 && --users_ == 0 && owned_) {
            disable_if_owned();
            owned_ = false;
        }
    }

    void recover() {
        std::lock_guard<std::mutex> lock(mu_);
        if (users_ == 0) disable_if_owned();
    }

private:
    enum class State { Absent, Owned, Shared, Busy, Error };

    bool request(const char* cmd, std::string& reply) const {
        sockaddr_un addr{};
        addr.sun_family = AF_UNIX;
        if (path_.size() >= sizeof(addr.sun_path)) return false;
        std::memcpy(addr.sun_path, path_.c_str(), path_.size() + 1);
        int fd = ::socket(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0);
        if (fd < 0) return false;
        struct Guard {
            int fd;
            ~Guard() { ::close(fd); }
        } guard{fd};
        timeval tv{0, 150000};
        const size_t len = std::strlen(cmd);
        if (::setsockopt(fd, SOL_SOCKET, SO_SNDTIMEO, &tv, sizeof(tv)) != 0 ||
            ::setsockopt(fd, SOL_SOCKET, SO_RCVTIMEO, &tv, sizeof(tv)) != 0 ||
            ::connect(fd, reinterpret_cast<sockaddr*>(&addr), sizeof(addr)) != 0 ||
            ::send(fd, cmd, len, MSG_NOSIGNAL) != ssize_t(len)) {
            return false;
        }
        reply.clear();
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(200);
        while (reply.size() < 65536 && std::chrono::steady_clock::now() < deadline) {
            char buf[4096];
            const ssize_t n = ::recv(fd, buf, sizeof(buf), 0);
            if (n <= 0) return false;
            reply.append(buf, size_t(n));
            if (reply == "ok\n" ||
                (reply.size() >= 4 && reply.compare(reply.size() - 4, 4, "\nok\n") == 0)) {
                return true;
            }
            if (reply.rfind("error ", 0) == 0) return false;
        }
        return false;
    }

    State query_status() const {
        std::string reply;
        if (!request("stream-dump\n", reply) || reply.find("stream list:") == std::string::npos) {
            return State::Error;
        }
        std::istringstream lines(reply);
        std::string line, name, owner, sink, pcm;
        bool enabled = false;
        State result = State::Absent;
        while (std::getline(lines, line)) {
            std::istringstream fields(line);
            std::string key, value;
            fields >> key >> value;
            if (key == "stream:" || key.empty() || key == "ok") {
                if (name == "mediaserver" || pcm == "mediaserver") {
                    if (owner.empty() || pcm.empty() || sink.empty()) return State::Error;
                    if (name == "mediaserver" && owner == "evui") return State::Owned;
                    if (enabled && sink == "SINK_CABIN") result = State::Shared;
                    else if (name == "mediaserver") return State::Busy;
                }
                name = (key == "stream:") ? value : "";
                owner.clear();
                pcm.clear();
                sink.clear();
                enabled = false;
            } else if (key == "owner:") {
                owner = value;
            } else if (key == "pcm:") {
                pcm = value;
            } else if (key == "sink:") {
                sink = value;
            } else if (key == "enabled:") {
                enabled = (value == "1");
            }
        }
        return result;
    }

    void disable_if_owned() {
        if (query_status() == State::Owned) {
            std::string reply;
            const bool ok = request("stream evui disable mediaserver\n", reply);
            std::fprintf(stderr, "[evui-audio] audiod mediaserver cabin %s\n", ok ? "released" : "release failed");
        }
    }

    std::string path_;
    std::mutex mu_;
    int users_ = 0;
    bool owned_ = false;
};

/// Dual-sink Tesla PipeWire/ALSA audio output:
/// - Navigation / Voice prompts -> `app_out_announcement` (mono 48 kHz, mixes over Tesla native music!)
/// - Media / Telephony -> `mediaserver` (stereo 48 kHz + safe `AudiodRoute` cabin acquire)
class TeslaAudioEngine {
public:
    static constexpr int kOutRate = 48000;

    enum Codec : uint8_t { kPcmS16Le = 0, kPcmS16Be = 1, kAacLc = 2, kOpus = 3 };
    enum Role : uint8_t { kMedia = 0, kNavigationTts = 1, kVoicePrompt = 2, kTelephony = 3 };

    TeslaAudioEngine() {
        ensure_pipewire_env();
        route_.recover();
        media_ = std::make_unique<Channel>(this, false);
        prompt_ = std::make_unique<Channel>(this, true);
    }

    ~TeslaAudioEngine() {
        media_.reset();
        prompt_.reset();
        route_.recover();
    }

    void feed(uint8_t flags, uint32_t sample_rate, const uint8_t* payload, size_t len) {
        if (!payload || len == 0) return;
        const uint8_t codec = (flags >> 4) & 0x03;
        const uint8_t role = (flags >> 2) & 0x03;
        const int channels = std::clamp<int>(flags & 0x03, 1, 2);
        const int rate = sample_rate >= 8000 && sample_rate <= 96000 ? int(sample_rate) : kOutRate;
        const bool is_prompt = (role == kNavigationTts || role == kVoicePrompt);
        if (is_prompt) {
            prompt_duck_until_ms_.store(steady_ms() + 450, std::memory_order_relaxed);
            prompt_->push(codec, rate, channels, payload, len);
        } else {
            media_->push(codec, rate, channels, payload, len);
        }
    }

    /// Smoothly attenuate (`gain_pct` < 100) or restore (`gain_pct` == 100) the media channel
    /// in response to CarPlay `duckAudio` / `unduckAudio` commands.
    void set_media_duck(uint8_t gain_pct, uint16_t ramp_ms) {
        const uint8_t clamped = std::clamp<uint8_t>(gain_pct, 5, 100);
        explicit_duck_pct_.store(clamped, std::memory_order_relaxed);
        duck_ramp_ms_.store(std::clamp<uint16_t>(ramp_ms, 20, 3000), std::memory_order_relaxed);
    }

    /// Clear queued buffered media audio immediately (e.g. RTSP FLUSH on track skip/seek)
    /// without cutting off an in-progress navigation prompt.
    void flush_media() {
        if (media_) media_->reset_stream();
    }

    void stop_all() {
        explicit_duck_pct_.store(100, std::memory_order_relaxed);
        prompt_duck_until_ms_.store(0, std::memory_order_relaxed);
        if (media_) media_->reset_stream();
        if (prompt_) prompt_->reset_stream();
    }

    static int64_t steady_ms() {
        return std::chrono::duration_cast<std::chrono::milliseconds>(
                   std::chrono::steady_clock::now().time_since_epoch())
            .count();
    }

    float target_media_gain() const {
        float g = float(explicit_duck_pct_.load(std::memory_order_relaxed)) / 100.0f;
        if (steady_ms() < prompt_duck_until_ms_.load(std::memory_order_relaxed)) {
            g = std::min(g, 0.25f);
        }
        return std::clamp(g, 0.05f, 1.0f);
    }

    uint16_t duck_ramp_ms() const {
        return duck_ramp_ms_.load(std::memory_order_relaxed);
    }

    static void ensure_pipewire_env() {
        if (!std::getenv("PIPEWIRE_RUNTIME_DIR") && ::access("/var/run/pipewire/pipewire-0", F_OK) == 0) {
            ::setenv("PIPEWIRE_RUNTIME_DIR", "/var/run/pipewire", 0);
        }
        if (!std::getenv("PIPEWIRE_CONFIG_NAME") && ::access("/var/run/pipewire/pipewire-0", F_OK) == 0) {
            ::setenv("PIPEWIRE_CONFIG_NAME", "client.conf", 0);
        }
    }

    static int self_test() {
        ensure_pipewire_env();
        AudiodRoute route;
        route.recover();
        const int r1 = probe_sink("app_out_announcement", 1, nullptr);
        const int r2 = probe_sink("mediaserver", 2, &route);
        route.recover();
        std::printf("audio self-test: app_out_announcement=%s mediaserver=%s\n",
                    r1 == 0 ? "ok" : "failed", r2 == 0 ? "ok" : "failed");
        return (r1 == 0 || r2 == 0) ? 0 : 2;
    }

private:
    struct PcmSink {
        snd_pcm_t* handle = nullptr;
        std::string device;
        int channels = 2;
        AudiodRoute* route = nullptr;

        ~PcmSink() { close(); }

        void close() {
            if (!handle) return;
            snd_pcm_drop(handle);
            snd_pcm_close(handle);
            handle = nullptr;
            if (route) route->release();
            route = nullptr;
        }

        bool open(const char* dev, int ch, AudiodRoute* r) {
            if (handle && device == dev && channels == ch) return true;
            close();
            int rc = snd_pcm_open(&handle, dev, SND_PCM_STREAM_PLAYBACK, SND_PCM_NONBLOCK);
            if (rc >= 0) {
                rc = snd_pcm_set_params(handle, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED,
                                        unsigned(ch), kOutRate, 1, 120000);
            }
            if (rc < 0) {
                std::fprintf(stderr, "[evui-audio] open %s failed: %s\n", dev, snd_strerror(rc));
                close();
                return false;
            }
            if (r && !r->acquire()) {
                std::fprintf(stderr, "[evui-audio] audiod cabin acquire failed for %s\n", dev);
                close();
                return false;
            }
            device = dev;
            channels = ch;
            route = r;
            std::fprintf(stderr, "[evui-audio] opened %s rate=%d ch=%d\n", dev, kOutRate, ch);
            return true;
        }

        int write(const std::vector<int16_t>& block, const std::atomic<bool>& stop) {
            if (!handle) return -ENODEV;
            size_t offset = 0;
            const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(400);
            while (offset < block.size() && !stop.load()) {
                if (std::chrono::steady_clock::now() >= deadline) return -ETIMEDOUT;
                const snd_pcm_sframes_t rc =
                    snd_pcm_writei(handle, block.data() + offset, (block.size() - offset) / size_t(channels));
                if (rc > 0) {
                    offset += size_t(rc) * size_t(channels);
                    continue;
                }
                if (rc == 0 || rc == -EAGAIN) {
                    if (snd_pcm_wait(handle, 20) >= 0) continue;
                }
                if (rc == -EINTR) continue;
                if (rc != -EPIPE || snd_pcm_prepare(handle) < 0) return int(rc);
            }
            return int(offset / size_t(channels));
        }
    };

    static int probe_sink(const char* dev, int ch, AudiodRoute* route) {
        PcmSink pcm;
        if (!pcm.open(dev, ch, route)) return 1;
        std::vector<int16_t> silence(size_t(kOutRate / 50) * size_t(ch), 0); // 20 ms
        std::atomic<bool> stop{false};
        for (int i = 0; i < 10; ++i) {
            if (pcm.write(silence, stop) <= 0) return 2;
        }
        return 0;
    }

    /// Stateful per-channel decoder (LPCM / Opus / AAC-LC -> stereo 48 kHz S16_LE) + ALSA writer thread.
    ///
    /// Architectural invariant: `push()` is called on the X11/VA-API main loop and ONLY enqueues the raw
    /// compressed packet (< 1 us). All FFmpeg/Opus decoding and `swr_convert` resampling execute exclusively
    /// inside `worker_` so audio never blocks 60 fps video presentation or touch events, and decoder contexts
    /// have single-threaded ownership from creation to teardown.
    class Channel {
    public:
        struct RawPacket {
            uint8_t codec;
            int rate;
            int channels;
            std::vector<uint8_t> payload;
        };

        Channel(TeslaAudioEngine* owner, bool is_prompt)
            : owner_(owner), is_prompt_(is_prompt), worker_([this] { run(); }) {}

        ~Channel() {
            {
                std::lock_guard<std::mutex> lock(mu_);
                quit_ = true;
                reset_ = true;
                raw_queue_.clear();
            }
            cv_.notify_one();
            if (worker_.joinable()) worker_.join();
        }

        void push(uint8_t codec, int rate, int channels, const uint8_t* data, size_t len) {
            if (!data || len == 0) return;
            RawPacket pkt{codec, rate, channels, std::vector<uint8_t>(data, data + len)};
            std::lock_guard<std::mutex> lock(mu_);
            constexpr size_t kMaxRawPackets = 48; // ~500-960 ms cap before decode
            while (raw_queue_.size() >= kMaxRawPackets) {
                raw_queue_.pop_front();
            }
            raw_queue_.push_back(std::move(pkt));
            cv_.notify_one();
        }

        void reset_stream() {
            std::lock_guard<std::mutex> lock(mu_);
            reset_ = true;
            raw_queue_.clear();
            cv_.notify_one();
        }

    private:
        void flush_decoders() {
            if (aac_ctx_) avcodec_flush_buffers(aac_ctx_);
            if (opus_dec_) opus_decoder_ctl(opus_dec_, OPUS_RESET_STATE);
            if (swr_) swr_free(&swr_);
        }
        void cleanup_decoders() {
            if (opus_dec_) {
                opus_decoder_destroy(opus_dec_);
                opus_dec_ = nullptr;
            }
            if (aac_ctx_) avcodec_free_context(&aac_ctx_);
            if (aac_frame_) av_frame_free(&aac_frame_);
            if (aac_pkt_) av_packet_free(&aac_pkt_);
            if (swr_) swr_free(&swr_);
        }

        bool resample_to_stereo48(AVSampleFormat src_fmt, int src_rate, int src_ch,
                                  const uint8_t* const* src_data, int src_frames,
                                  std::vector<int16_t>& out) {
            if (src_frames <= 0) return false;
            if (src_fmt == AV_SAMPLE_FMT_S16 && src_rate == kOutRate && src_ch == 2) {
                const auto* p = reinterpret_cast<const int16_t*>(src_data[0]);
                out.assign(p, p + size_t(src_frames) * 2);
                return true;
            }
            if (!swr_ || swr_fmt_ != src_fmt || swr_rate_ != src_rate || swr_ch_ != src_ch) {
                if (swr_) swr_free(&swr_);
                AVChannelLayout in_ch{}, out_ch{};
                av_channel_layout_default(&in_ch, src_ch);
                av_channel_layout_default(&out_ch, 2);
                if (swr_alloc_set_opts2(&swr_, &out_ch, AV_SAMPLE_FMT_S16, kOutRate,
                                        &in_ch, src_fmt, src_rate, 0, nullptr) < 0 ||
                    swr_init(swr_) < 0) {
                    if (swr_) swr_free(&swr_);
                    av_channel_layout_uninit(&in_ch);
                    av_channel_layout_uninit(&out_ch);
                    return false;
                }
                av_channel_layout_uninit(&in_ch);
                av_channel_layout_uninit(&out_ch);
                swr_fmt_ = src_fmt;
                swr_rate_ = src_rate;
                swr_ch_ = src_ch;
            }
            const int max_out = int(av_rescale_rnd(swr_get_delay(swr_, src_rate) + src_frames, kOutRate, src_rate, AV_ROUND_UP)) + 64;
            out.resize(size_t(max_out) * 2);
            uint8_t* dst = reinterpret_cast<uint8_t*>(out.data());
            const int got = swr_convert(swr_, &dst, max_out, const_cast<const uint8_t**>(src_data), src_frames);
            if (got <= 0) {
                out.clear();
                return false;
            }
            out.resize(size_t(got) * 2);
            return true;
        }

        bool decode_to_stereo48(uint8_t codec, int rate, int ch, const uint8_t* data, size_t len,
                                std::vector<int16_t>& out) {
            if (codec == kPcmS16Le || codec == kPcmS16Be) {
                const size_t sample_count = len / 2;
                const int frames = int(sample_count / size_t(ch));
                if (frames <= 0) return false;
                std::vector<int16_t> pcm(sample_count);
                if (codec == kPcmS16Le) {
                    std::memcpy(pcm.data(), data, sample_count * 2);
                } else {
                    for (size_t i = 0; i < sample_count; ++i) {
                        pcm[i] = int16_t((uint16_t(data[2 * i]) << 8) | uint16_t(data[2 * i + 1]));
                    }
                }
                const uint8_t* ptr = reinterpret_cast<const uint8_t*>(pcm.data());
                return resample_to_stereo48(AV_SAMPLE_FMT_S16, rate, ch, &ptr, frames, out);
            }
            if (codec == kOpus) {
                const int op_rate = (rate == 8000 || rate == 12000 || rate == 16000 || rate == 24000 || rate == 48000) ? rate : 48000;
                if (!opus_dec_ || opus_rate_ != op_rate || opus_ch_ != ch) {
                    if (opus_dec_) opus_decoder_destroy(opus_dec_);
                    int err = 0;
                    opus_dec_ = opus_decoder_create(op_rate, ch, &err);
                    opus_rate_ = op_rate;
                    opus_ch_ = ch;
                }
                if (!opus_dec_) return false;
                std::vector<int16_t> pcm(size_t(5760) * size_t(ch));
                const int got = opus_decode(opus_dec_, data, opus_int32(len), pcm.data(), 5760, 0);
                if (got <= 0) return false;
                const uint8_t* ptr = reinterpret_cast<const uint8_t*>(pcm.data());
                return resample_to_stereo48(AV_SAMPLE_FMT_S16, op_rate, ch, &ptr, got, out);
            }
            if (codec == kAacLc) {
                if (!aac_ctx_ || aac_rate_ != rate || aac_ch_ != ch) {
                    if (aac_ctx_) avcodec_free_context(&aac_ctx_);
                    const AVCodec* dec = avcodec_find_decoder(AV_CODEC_ID_AAC);
                    if (!dec) return false;
                    aac_ctx_ = avcodec_alloc_context3(dec);
                    if (!aac_ctx_) return false;
                    // Build 2-byte AudioSpecificConfig for raw AAC-LC (objectType=2)
                    static constexpr int kFreqTable[13] = {
                        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350
                    };
                    int freq_idx = 3; // 48 kHz
                    for (int i = 0; i < 13; ++i) {
                        if (kFreqTable[i] == rate) { freq_idx = i; break; }
                    }
                    aac_ctx_->extradata = static_cast<uint8_t*>(av_mallocz(2 + AV_INPUT_BUFFER_PADDING_SIZE));
                    aac_ctx_->extradata_size = 2;
                    aac_ctx_->extradata[0] = uint8_t((2 << 3) | ((freq_idx >> 1) & 0x07));
                    aac_ctx_->extradata[1] = uint8_t(((freq_idx & 1) << 7) | ((ch & 0x0F) << 3));
                    if (avcodec_open2(aac_ctx_, dec, nullptr) < 0) {
                        avcodec_free_context(&aac_ctx_);
                        return false;
                    }
                    if (!aac_frame_) aac_frame_ = av_frame_alloc();
                    if (!aac_pkt_) aac_pkt_ = av_packet_alloc();
                    aac_rate_ = rate;
                    aac_ch_ = ch;
                }
                if (!aac_ctx_ || !aac_frame_ || !aac_pkt_) return false;
                av_packet_unref(aac_pkt_);
                if (av_new_packet(aac_pkt_, int(len)) < 0) return false;
                std::memcpy(aac_pkt_->data, data, len);
                if (avcodec_send_packet(aac_ctx_, aac_pkt_) < 0) return false;
                out.clear();
                std::vector<int16_t> chunk;
                while (avcodec_receive_frame(aac_ctx_, aac_frame_) == 0) {
                    chunk.clear();
                    if (resample_to_stereo48(
                            static_cast<AVSampleFormat>(aac_frame_->format),
                            aac_frame_->sample_rate > 0 ? aac_frame_->sample_rate : rate,
                            aac_frame_->ch_layout.nb_channels > 0 ? aac_frame_->ch_layout.nb_channels : ch,
                            const_cast<const uint8_t* const*>(aac_frame_->extended_data),
                            aac_frame_->nb_samples,
                            chunk)) {
                        out.insert(out.end(), chunk.begin(), chunk.end());
                    }
                }
                return !out.empty();
            }
            return false;
        }

        void run() {
            PcmSink pcm;
            std::atomic<bool> stop_write{false};
            std::deque<std::vector<int16_t>> pcm_queue;
            size_t queued_samples = 0;
            bool prebuffer = true;

            auto drain_raw_locked = [&](std::deque<RawPacket>& out) {
                out.swap(raw_queue_);
            };
            auto decode_batch = [&](std::deque<RawPacket>& batch) {
                constexpr size_t kMaxQueuedSamples = kOutRate * 2 / 2; // 500 ms stereo cap
                while (!batch.empty()) {
                    RawPacket pkt = std::move(batch.front());
                    batch.pop_front();
                    std::vector<int16_t> stereo48;
                    if (!decode_to_stereo48(pkt.codec, pkt.rate, pkt.channels, pkt.payload.data(), pkt.payload.size(), stereo48)
                        || stereo48.empty()) {
                        continue;
                    }
                    while (!pcm_queue.empty() && queued_samples + stereo48.size() > kMaxQueuedSamples) {
                        queued_samples -= pcm_queue.front().size();
                        pcm_queue.pop_front();
                    }
                    queued_samples += stereo48.size();
                    pcm_queue.push_back(std::move(stereo48));
                }
            };

            while (true) {
                std::deque<RawPacket> pending_raw;
                bool do_reset = false;
                bool do_close = false;
                {
                    std::unique_lock<std::mutex> lock(mu_);
                    if (raw_queue_.empty() && pcm_queue.empty() && !quit_ && !reset_) {
                        if (pcm.handle) {
                            // Close idle PCM after 2 seconds so audiod cabin route is promptly released.
                            if (!cv_.wait_for(lock, std::chrono::seconds(2), [&] {
                                    return quit_ || reset_ || !raw_queue_.empty();
                                })) {
                                do_close = true;
                                prebuffer = true;
                            }
                        } else {
                            cv_.wait(lock, [&] { return quit_ || reset_ || !raw_queue_.empty(); });
                        }
                    }
                    if (quit_) break;
                    if (reset_) {
                        reset_ = false;
                        raw_queue_.clear();
                        do_reset = true;
                    } else if (!raw_queue_.empty()) {
                        drain_raw_locked(pending_raw);
                    }
                }

                if (do_reset) {
                    flush_decoders();
                    pcm_queue.clear();
                    queued_samples = 0;
                    prebuffer = true;
                    current_gain_ = owner_->target_media_gain();
                    pcm.close();
                    continue;
                }
                if (do_close) {
                    pcm.close();
                    continue;
                }

                if (!pending_raw.empty()) {
                    decode_batch(pending_raw);
                }

                if (prebuffer && queued_samples < 3840 * 2) {
                    const auto pre_deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(65);
                    while (queued_samples < 3840 * 2) {
                        std::deque<RawPacket> more_raw;
                        bool interrupted = false;
                        {
                            std::unique_lock<std::mutex> lock(mu_);
                            if (!cv_.wait_until(lock, pre_deadline, [&] {
                                    return quit_ || reset_ || !raw_queue_.empty();
                                })) {
                                break;
                            }
                            if (quit_ || reset_) {
                                interrupted = true;
                            } else {
                                drain_raw_locked(more_raw);
                            }
                        }
                        if (interrupted) break;
                        decode_batch(more_raw);
                    }
                    prebuffer = false;
                } else {
                    prebuffer = false;
                }

                {
                    std::lock_guard<std::mutex> lock(mu_);
                    if (quit_ || reset_) continue;
                }
                if (pcm_queue.empty()) continue;

                std::vector<int16_t> block = std::move(pcm_queue.front());
                pcm_queue.pop_front();
                queued_samples -= block.size();

                bool opened = false;
                if (is_prompt_) {
                    opened = pcm.open("app_out_announcement", 1, nullptr);
                    if (!opened) opened = pcm.open("mediaserver", 2, &owner_->route_);
                } else {
                    opened = pcm.open("mediaserver", 2, &owner_->route_);
                }
                if (!opened) continue;

                if (pcm.channels == 1) {
                    const size_t frames = block.size() / 2;
                    for (size_t i = 0; i < frames; ++i) {
                        block[i] = int16_t((int(block[2 * i]) + int(block[2 * i + 1])) / 2);
                    }
                    block.resize(frames);
                }
                if (!is_prompt_) {
                    apply_smooth_duck(block, pcm.channels);
                }
                if (pcm.write(block, stop_write) < 0) {
                    pcm.close();
                    prebuffer = true;
                }
            }
            pcm.close();
            cleanup_decoders();
        }

        void apply_smooth_duck(std::vector<int16_t>& block, int ch) {
            const float target = owner_->target_media_gain();
            if (current_gain_ >= 0.999f && target >= 0.999f) {
                current_gain_ = 1.0f;
                return;
            }
            const float ramp_frames = std::max(1.0f, float(kOutRate) * float(owner_->duck_ramp_ms()) / 1000.0f);
            const float step = 1.0f / ramp_frames;
            const size_t frames = block.size() / size_t(std::max(ch, 1));
            for (size_t f = 0; f < frames; ++f) {
                if (current_gain_ < target) {
                    current_gain_ = std::min(target, current_gain_ + step);
                } else if (current_gain_ > target) {
                    current_gain_ = std::max(target, current_gain_ - step);
                }
                for (int c = 0; c < ch; ++c) {
                    const size_t idx = f * size_t(ch) + size_t(c);
                    const int v = int(float(block[idx]) * current_gain_);
                    block[idx] = int16_t(std::clamp(v, -32768, 32767));
                }
            }
        }

        TeslaAudioEngine* owner_;
        bool is_prompt_;
        float current_gain_ = 1.0f;
        std::mutex mu_;
        std::condition_variable cv_;
        std::deque<RawPacket> raw_queue_;
        bool quit_ = false;
        bool reset_ = false;
        std::thread worker_;

        OpusDecoder* opus_dec_ = nullptr;
        int opus_rate_ = 0;
        int opus_ch_ = 0;
        AVCodecContext* aac_ctx_ = nullptr;
        AVFrame* aac_frame_ = nullptr;
        AVPacket* aac_pkt_ = nullptr;
        int aac_rate_ = 0;
        int aac_ch_ = 0;
        SwrContext* swr_ = nullptr;
        AVSampleFormat swr_fmt_ = AV_SAMPLE_FMT_NONE;
        int swr_rate_ = 0;
        int swr_ch_ = 0;
    };

    AudiodRoute route_;
    std::atomic<uint8_t> explicit_duck_pct_{100};
    std::atomic<uint16_t> duck_ramp_ms_{250};
    std::atomic<int64_t> prompt_duck_until_ms_{0};
    std::unique_ptr<Channel> media_;
    std::unique_ptr<Channel> prompt_;
};

/// Tesla native cabin microphone capture (`plug:speechrec`) for CarPlay Siri & telephony uplink.
class TeslaMicCapture {
public:
    using FrameCallback = std::function<void(uint16_t samples, bool opus, const uint8_t* data, size_t len)>;

    explicit TeslaMicCapture(FrameCallback cb) : cb_(std::move(cb)) {}
    ~TeslaMicCapture() { stop(); }

    void start(uint32_t sample_rate, uint16_t spf, bool opus) {
        stop();
        if (spf == 0 || spf > 2880) return;
        stopping_.store(false);
        worker_ = std::thread([this, sample_rate, spf, opus] { run(sample_rate, spf, opus); });
    }

    void stop() {
        stopping_.store(true);
        if (worker_.joinable()) worker_.join();
    }

    static int self_test() {
        TeslaAudioEngine::ensure_pipewire_env();
        snd_pcm_t* pcm = nullptr;
        int rc = snd_pcm_open(&pcm, "plug:speechrec", SND_PCM_STREAM_CAPTURE, SND_PCM_NONBLOCK);
        if (rc >= 0) {
            rc = snd_pcm_set_params(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED, 1, 16000, 1, 120000);
        }
        if (rc >= 0) rc = snd_pcm_start(pcm);
        if (rc < 0) {
            std::printf("mic self-test: plug:speechrec failed (%s)\n", snd_strerror(rc));
            if (pcm) snd_pcm_close(pcm);
            return 2;
        }
        std::array<int16_t, 320> buf{};
        int ok_frames = 0;
        const auto deadline = std::chrono::steady_clock::now() + std::chrono::milliseconds(600);
        while (ok_frames < 5 && std::chrono::steady_clock::now() < deadline) {
            const snd_pcm_sframes_t n = snd_pcm_readi(pcm, buf.data(), buf.size());
            if (n > 0) {
                ++ok_frames;
            } else if (n == -EAGAIN || n == 0) {
                snd_pcm_wait(pcm, 30);
            } else if (n == -EPIPE) {
                snd_pcm_prepare(pcm);
                snd_pcm_start(pcm);
            } else {
                break;
            }
        }
        snd_pcm_drop(pcm);
        snd_pcm_close(pcm);
        std::printf("mic self-test: plug:speechrec=%s (reads=%d)\n", ok_frames > 0 ? "ok" : "timeout", ok_frames);
        return ok_frames > 0 ? 0 : 3;
    }

private:
    void run(uint32_t rate, uint16_t spf, bool opus) {
        TeslaAudioEngine::ensure_pipewire_env();
        const unsigned capture_rate = opus ? 48000u : unsigned(rate);
        const size_t capture_frames = size_t(spf) * size_t(capture_rate) / std::max<size_t>(rate, 1);
        if (capture_frames == 0 || capture_frames > 5760) return;

        OpusEncoder* enc = nullptr;
        if (opus) {
            int err = 0;
            enc = opus_encoder_create(int(capture_rate), 1, OPUS_APPLICATION_VOIP, &err);
            if (!enc || err != OPUS_OK) {
                if (enc) opus_encoder_destroy(enc);
                return;
            }
            const int bw = rate == 16000 ? OPUS_BANDWIDTH_WIDEBAND
                         : rate == 24000 ? OPUS_BANDWIDTH_SUPERWIDEBAND
                                         : OPUS_BANDWIDTH_FULLBAND;
            opus_encoder_ctl(enc, OPUS_SET_MAX_BANDWIDTH(bw));
            opus_encoder_ctl(enc, OPUS_SET_BITRATE(32000));
        }

        snd_pcm_t* pcm = nullptr;
        int rc = snd_pcm_open(&pcm, "plug:speechrec", SND_PCM_STREAM_CAPTURE, SND_PCM_NONBLOCK);
        if (rc >= 0) {
            rc = snd_pcm_set_params(pcm, SND_PCM_FORMAT_S16_LE, SND_PCM_ACCESS_RW_INTERLEAVED,
                                    1, capture_rate, 1, 120000);
        }
        if (rc >= 0) rc = snd_pcm_start(pcm);
        if (rc < 0) {
            std::fprintf(stderr, "[evui-mic] open plug:speechrec failed: %s\n", snd_strerror(rc));
            if (pcm) snd_pcm_close(pcm);
            if (enc) opus_encoder_destroy(enc);
            return;
        }
        std::fprintf(stderr, "[evui-mic] opened plug:speechrec codec=%s rate=%u spf=%u capture=%u\n",
                     opus ? "Opus" : "LPCM", rate, spf, capture_rate);

        std::vector<int16_t> samples(capture_frames);
        std::vector<uint8_t> out(std::max<size_t>(2048, capture_frames * 2));
        while (!stopping_.load()) {
            size_t got = 0;
            while (got < capture_frames && !stopping_.load()) {
                const snd_pcm_sframes_t n = snd_pcm_readi(pcm, samples.data() + got, capture_frames - got);
                if (n > 0) {
                    got += size_t(n);
                } else if (n == 0 || n == -EAGAIN) {
                    snd_pcm_wait(pcm, 20);
                } else if (n == -EINTR) {
                    continue;
                } else if (n == -EPIPE) {
                    got = 0;
                    if (snd_pcm_prepare(pcm) < 0 || snd_pcm_start(pcm) < 0) break;
                } else {
                    break;
                }
            }
            if (stopping_.load() || got < capture_frames) break;

            size_t bytes = 0;
            if (enc) {
                const int encoded = opus_encode(enc, samples.data(), int(capture_frames), out.data(), 1275);
                if (encoded <= 0) break;
                bytes = size_t(encoded);
            } else {
                bytes = capture_frames * 2;
                for (size_t i = 0; i < capture_frames; ++i) {
                    out[2 * i] = uint8_t(uint16_t(samples[i]) >> 8);
                    out[2 * i + 1] = uint8_t(samples[i] & 0xFF);
                }
            }
            if (cb_) cb_(spf, opus, out.data(), bytes);
        }

        snd_pcm_drop(pcm);
        snd_pcm_close(pcm);
        if (enc) opus_encoder_destroy(enc);
    }

    FrameCallback cb_;
    std::atomic<bool> stopping_{true};
    std::thread worker_;
};

} // namespace evui::tesla

#endif
