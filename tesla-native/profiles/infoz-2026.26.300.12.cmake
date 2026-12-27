# Verified offline from local Spinach RootFS dump (firmware 2026.26.300.12, Linux 5.4.302-INFOZ, Qt 4.8.7)
# Source dump SHA-256: ee04ecb7533c348e1840cde1069b37cea220ff1e91e4a0c42c4fe9a7252ad200

set(EVUI_TARGET_FIRMWARE_VERSION "2026.26.300.12")

# 1. ELF NT_GNU_BUILD_ID fingerprints (verified via PT_NOTE)
set(EVUI_QTCAR_GUI_BUILD_ID       "0147f4ffc29fd026a514be5731fd1538eccc12e4") # usr/tesla/UI/lib/libQtCarGUI.so.1.0.0
set(EVUI_QTCAR_FRAMEWORK_BUILD_ID "59308955e11b64e2b641d7768ef6b83e52dbbd03") # usr/tesla/UI/lib/libQtCarUIFramework.so.1.0.0
set(EVUI_QTCAR_QTCORE_BUILD_ID    "1891d29cc9aa122792d193171e69eab2ee0be90b") # usr/lib/libQtCore.so.4.8.7
set(EVUI_LIBC_BUILD_ID            "9c60f27eedd997c4e28965b4d5ca8da954acf093") # lib/libc.so.6 (glibc 2.41)

# 2. Private C++ ABI object offsets (disassembly-verified)
# _ZN23ExternalInteractiveViewD0Ev @ 0x62dfaa: movl $0x968, %esi
set(EVUI_QTCAR_VIEW_SIZE          "0x968")

# _ZN28SteeringWheelControlsManagerC2Ev @ 0x34dca22..0x34dd21b & updateVoiceRecButtonListener @ 0x34dad8d
set(EVUI_STW_VOLUME_TARGET_OFFSET "0x68")
set(EVUI_STW_VOLUME_SOURCE_OFFSET "0x90")
set(EVUI_STW_BUTTON_TOP_OFFSET    "0x98")  # STW_leftTop    (-0xa0(%rbp))
set(EVUI_STW_BUTTON_BOTTOM_OFFSET "0x100") # STW_leftBottom (-0xa8(%rbp))
set(EVUI_STW_BUTTON_MIDDLE_OFFSET "0x168") # STW_leftMiddle (-0xb0(%rbp))
set(EVUI_STW_BUTTON_VOICE_OFFSET  "0x308") # STW_voiceRec   (-0x78(%rbp))

# 3. libc dynamic symbol st_value offsets for AppBox ptrace registration
set(EVUI_LIBC_DLOPEN_OFFSET       "0x8f720")
set(EVUI_LIBC_DLERROR_OFFSET      "0x8efc0")
