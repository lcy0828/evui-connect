#pragma once

#include <cstring>
#include <string_view>

#if defined(__linux__)
#include <elf.h>
#include <link.h>
#endif

namespace evui::tesla {

struct ExpectedBuildIds {
    std::string_view qtcar_gui_hex;       // 40-char hex
    std::string_view qtcar_framework_hex; // 40-char hex
    std::string_view qtcore_hex;          // 40-char hex
};

#if defined(__linux__)
namespace detail {

inline void bytes_to_hex(const uint8_t* src, size_t len, char* out_hex) noexcept {
    static constexpr char kHex[] = "0123456789abcdef";
    for (size_t i = 0; i < len; ++i) {
        out_hex[i * 2] = kHex[(src[i] >> 4) & 0x0F];
        out_hex[i * 2 + 1] = kHex[src[i] & 0x0F];
    }
    out_hex[len * 2] = '\0';
}

inline bool extract_loaded_build_id(const dl_phdr_info* info, char out_hex[41]) noexcept {
    for (int i = 0; i < info->dlpi_phnum; ++i) {
        const auto& ph = info->dlpi_phdr[i];
        if (ph.p_type != PT_NOTE || ph.p_memsz < 36) {
            continue;
        }
        const auto* ptr = reinterpret_cast<const uint8_t*>(info->dlpi_addr + ph.p_vaddr);
        const auto* end = ptr + ph.p_memsz;
        while (ptr + sizeof(Elf64_Nhdr) <= end) {
            const auto* nh = reinterpret_cast<const Elf64_Nhdr*>(ptr);
            ptr += sizeof(Elf64_Nhdr);
            const size_t name_aligned = (nh->n_namesz + 3U) & ~size_t(3U);
            const size_t desc_aligned = (nh->n_descsz + 3U) & ~size_t(3U);
            if (ptr + name_aligned + desc_aligned > end) {
                break;
            }
            const char* name = reinterpret_cast<const char*>(ptr);
            const uint8_t* desc = ptr + name_aligned;
            if (nh->n_type == NT_GNU_BUILD_ID && nh->n_namesz == 4 &&
                std::memcmp(name, "GNU\0", 4) == 0 && nh->n_descsz == 20) {
                bytes_to_hex(desc, 20, out_hex);
                return true;
            }
            ptr += name_aligned + desc_aligned;
        }
    }
    return false;
}

struct BuildIdMatchState {
    ExpectedBuildIds expected;
    bool gui_matched = false;
    bool framework_matched = false;
    bool qtcore_matched = false;
    bool mismatch_seen = false;
};

inline int verify_phdr_cb(dl_phdr_info* info, size_t, void* data) noexcept {
    auto* st = static_cast<BuildIdMatchState*>(data);
    if (!info->dlpi_name || !info->dlpi_name[0]) {
        return 0;
    }
    std::string_view path(info->dlpi_name);
    char actual[41]{};
    if (path.find("libQtCarGUI.so") != std::string_view::npos) {
        if (extract_loaded_build_id(info, actual) && st->expected.qtcar_gui_hex == actual) {
            st->gui_matched = true;
        } else {
            st->mismatch_seen = true;
        }
    } else if (path.find("libQtCarUIFramework.so") != std::string_view::npos) {
        if (extract_loaded_build_id(info, actual) && st->expected.qtcar_framework_hex == actual) {
            st->framework_matched = true;
        } else {
            st->mismatch_seen = true;
        }
    } else if (path.find("libQtCore.so.4") != std::string_view::npos) {
        if (extract_loaded_build_id(info, actual) && st->expected.qtcore_hex == actual) {
            st->qtcore_matched = true;
        } else {
            st->mismatch_seen = true;
        }
    }
    return st->mismatch_seen ? 1 : 0;
}

} // namespace detail

/// Strictly verifies all three host QtCar Build IDs in memory before touching any private C++ offset.
inline bool verify_host_qtcar_build_ids(const ExpectedBuildIds& expected) noexcept {
    detail::BuildIdMatchState st{expected};
    dl_iterate_phdr(detail::verify_phdr_cb, &st);
    return !st.mismatch_seen && st.gui_matched && st.framework_matched && st.qtcore_matched;
}
#endif

} // namespace evui::tesla
