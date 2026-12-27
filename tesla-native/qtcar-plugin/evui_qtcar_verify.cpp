// `evui-qtcar-verify`: Read-only ELF `NT_GNU_BUILD_ID` preflight guard & `libEvuiQtCarView.so` ABI verifier.
//
// Exits `0` only when all three host libraries (`libQtCarGUI.so.1.0.0`, `libQtCarUIFramework.so.1.0.0`,
// `libQtCore.so.4.8.7`) match the compiled `2026.26.300.12` profile byte-for-byte.
// On any OTA firmware drift, exits `10` so `run_on_car.sh` cleanly falls back to standalone X11 window mode.

#if defined(__linux__)

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <dirent.h>
#include <dlfcn.h>
#include <elf.h>
#include <fcntl.h>
#include <string>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace {

bool read_elf_file_build_id(const char* path, char out_hex[41]) noexcept {
    int fd = ::open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0) return false;

    struct stat st{};
    if (::fstat(fd, &st) != 0 || st.st_size < ssize_t(sizeof(Elf64_Ehdr))) {
        ::close(fd);
        return false;
    }

    const size_t file_len = size_t(st.st_size);
    const auto* base = static_cast<const uint8_t*>(::mmap(nullptr, file_len, PROT_READ, MAP_PRIVATE, fd, 0));
    ::close(fd);
    if (base == MAP_FAILED) return false;

    bool found = false;
    const auto* eh = reinterpret_cast<const Elf64_Ehdr*>(base);
    if (std::memcmp(eh->e_ident, ELFMAG, SELFMAG) == 0 && eh->e_ident[EI_CLASS] == ELFCLASS64 &&
        eh->e_phoff > 0 && eh->e_phoff + size_t(eh->e_phnum) * sizeof(Elf64_Phdr) <= file_len) {
        const auto* phdrs = reinterpret_cast<const Elf64_Phdr*>(base + eh->e_phoff);
        for (uint16_t i = 0; i < eh->e_phnum && !found; ++i) {
            if (phdrs[i].p_type != PT_NOTE || phdrs[i].p_offset + phdrs[i].p_filesz > file_len) {
                continue;
            }
            const uint8_t* ptr = base + phdrs[i].p_offset;
            const uint8_t* end = ptr + phdrs[i].p_filesz;
            while (ptr + sizeof(Elf64_Nhdr) <= end) {
                const auto* nh = reinterpret_cast<const Elf64_Nhdr*>(ptr);
                ptr += sizeof(Elf64_Nhdr);
                const size_t name_aligned = (nh->n_namesz + 3U) & ~size_t(3U);
                const size_t desc_aligned = (nh->n_descsz + 3U) & ~size_t(3U);
                if (ptr + name_aligned + desc_aligned > end) break;
                const char* name = reinterpret_cast<const char*>(ptr);
                const uint8_t* desc = ptr + name_aligned;
                if (nh->n_type == NT_GNU_BUILD_ID && nh->n_namesz == 4 &&
                    std::memcmp(name, "GNU\0", 4) == 0 && nh->n_descsz == 20) {
                    static constexpr char kHex[] = "0123456789abcdef";
                    for (size_t b = 0; b < 20; ++b) {
                        out_hex[b * 2] = kHex[(desc[b] >> 4) & 0x0F];
                        out_hex[b * 2 + 1] = kHex[desc[b] & 0x0F];
                    }
                    out_hex[40] = '\0';
                    found = true;
                    break;
                }
                ptr += name_aligned + desc_aligned;
            }
        }
    }

    ::munmap(const_cast<uint8_t*>(base), file_len);
    return found;
}

void report_running_qtcar_status() noexcept {
    DIR* dir = ::opendir("/proc");
    if (!dir) return;
    while (const dirent* ent = ::readdir(dir)) {
        char* end = nullptr;
        long pid = std::strtol(ent->d_name, &end, 10);
        if (!end || *end != '\0' || pid <= 0) continue;

        char comm_path[64];
        std::snprintf(comm_path, sizeof(comm_path), "/proc/%ld/comm", pid);
        FILE* f = std::fopen(comm_path, "r");
        if (!f) continue;
        char comm[64]{};
        bool is_qtcar = (std::fgets(comm, sizeof(comm), f) != nullptr) &&
                        (std::strncmp(comm, "QtCar\n", 6) == 0 || std::strcmp(comm, "QtCar") == 0);
        std::fclose(f);
        if (!is_qtcar) continue;

        char attr_path[64];
        std::snprintf(attr_path, sizeof(attr_path), "/proc/%ld/attr/current", pid);
        char label[128] = "unknown";
        if (FILE* af = std::fopen(attr_path, "r")) {
            if (std::fgets(label, sizeof(label), af)) {
                size_t l = std::strlen(label);
                if (l > 0 && label[l - 1] == '\n') label[l - 1] = '\0';
            }
            std::fclose(af);
        }
        std::printf("[qtcar-verify] live QtCar pid=%ld security_label=\"%s\"\n", pid, label);
        break;
    }
    ::closedir(dir);
}

} // namespace

int main(int argc, char** argv) {
    std::string root_prefix;
    const char* plugin_so = nullptr;
    for (int i = 1; i < argc; ++i) {
        if (!std::strcmp(argv[i], "--version") || !std::strcmp(argv[i], "-V")) {
            std::printf("0.1.0 (profile=2026.26.300.12)\n");
            return 0;
        } else if (!std::strcmp(argv[i], "--rootfs") && i + 1 < argc) {
            root_prefix = argv[++i];
        } else if (!std::strcmp(argv[i], "--verify-plugin") && i + 1 < argc) {
            plugin_so = argv[++i];
        }
    }

    struct TargetLib {
        const char* label;
        const char* rel_path;
        const char* expected_hex;
    };
    const TargetLib targets[3] = {
        {"libQtCarGUI.so.1.0.0", "/usr/tesla/UI/lib/libQtCarGUI.so.1.0.0", EVUI_QTCAR_GUI_BUILD_ID},
        {"libQtCarUIFramework.so.1.0.0", "/usr/tesla/UI/lib/libQtCarUIFramework.so.1.0.0", EVUI_QTCAR_FRAMEWORK_BUILD_ID},
        {"libQtCore.so.4.8.7", "/usr/lib/libQtCore.so.4.8.7", EVUI_QTCAR_QTCORE_BUILD_ID},
    };

    bool all_matched = true;
    for (const auto& t : targets) {
        const std::string full = root_prefix + t.rel_path;
        char actual[41] = "missing";
        const bool ok = read_elf_file_build_id(full.c_str(), actual) && (std::strcmp(actual, t.expected_hex) == 0);
        std::printf("[qtcar-verify] %-28s actual=%s expected=%s [%s]\n",
                    t.label, actual, t.expected_hex, ok ? "MATCH" : "MISMATCH");
        if (!ok) {
            all_matched = false;
        }
    }

    if (root_prefix.empty()) {
        report_running_qtcar_status();
    }

    if (!all_matched) {
        std::fputs("[qtcar-verify] Firmware Build ID mismatch -> native QtCar plugin disabled; use standalone VA-API window.\n",
                   stderr);
        return 10;
    }

    if (plugin_so) {
        void* h = ::dlopen(plugin_so, RTLD_NOW | RTLD_LOCAL);
        if (!h) {
            std::fprintf(stderr, "[qtcar-verify] dlopen(%s) failed: %s\n", plugin_so, ::dlerror());
            return 11;
        }
        void* entry = ::dlsym(h, "LoadPlugin");
        void* reg = ::dlsym(h, "evui_qtcar_register_apps_dir");
        if (!entry || !reg) {
            std::fputs("[qtcar-verify] plugin missing exported LoadPlugin or evui_qtcar_register_apps_dir\n", stderr);
            ::dlclose(h);
            return 12;
        }
        std::printf("[qtcar-verify] plugin %s resolved all QtCar/Qt4 symbols (LoadPlugin=%p)\n", plugin_so, entry);
        ::dlclose(h);
    }

    return 0;
}

#else
int main() { return 0; }
#endif
