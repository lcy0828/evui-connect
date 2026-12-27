<h1 align="center">EVUI Connect (<code>evui.connect</code>)</h1>

<p align="center"><b>特斯拉 AMD Ryzen (INFOZ) 原生车机投屏客户端（EVUI / 无线 CarPlay / CarLife）</b></p>

<p align="center">
不经过车机浏览器，直接通过 VA-API 硬件解码渲染到车机原生窗口，<br>
可作为 <a href="https://github.com/lcy0828/evuios">EvuiOS</a> 官方内置应用打包，也可在商店独立更新。
</p>

## 这是什么

`evui-connect` 是 **EVUI 车机端投屏引擎** 的公开源码仓库，负责在特斯拉 AMD Ryzen（MCU3 / INFOZ）车机上运行 `evui.connect`：

- **无线 CarPlay**：支持车载板载 Apple Auth 3.0 MFi 芯片（`/dev/i2c-2@0x10`）及离线 P-256 兜底、RAM-only `bluez-qca` 蓝牙切换与 iAP2 引导、`AF_PACKET` + `SOCK_RAW` mDNS 旁路、SRP-6a 配对、AirPlay 2 RTSP、ChaCha20-Poly1305 H.264 / HEVC 硬件解码、多点触控 HID、EVUI OEM 返回图标、iAP2 EV 电量/续航/温度与 `PASCD` 车速透传，以及日夜与左右舵自动联动。
- **车机直出混音与车内麦克风**：支持在「原车蓝牙」与「车机直出混音（PipeWire/ALSA）」间一键切换——导航播报走 `app_out_announcement` 自动与原车音乐混音，媒体走 `mediaserver`（经 `/var/run/audiod/audiod.sock` 安全引用计数管理），CarPlay Siri 与通话支持车机头顶麦克风（`plug:speechrec`）Opus/LPCM 上行。
- **EVUI 协议投屏**：对接 EVUI 协议 v1（`:8786` 发现、`:8787` 信令、`RDV1`/`RDA1` 音视频帧、10 指触控与日夜外观同步 `display-appearance-v1`）。
- **CarLife / CarWith 与方向盘按键**：内置 CarLife 协议接收栈，并通过 EvuiOS `media_keys` 桥接方向盘滚轮切歌与播放暂停。
- **复用车机独立热点**：通过 `--external-hotspot /run/evuios/hotspot/state.json` 自动复用 [EvuiOS](https://github.com/lcy0828/evuios) 提供的 `evui.hotspot` 5 GHz 热点；未启用外部热点时也可独立拉起并发 SoftAP。
- **驾驶布局保护**：倒车、摄像头界面弹出或读不到挡位时自动隐藏投屏窗口；行驶中限制显示在右侧安全区域。

> **开源边界说明**：本仓库公开**车机端**全部源码（`evui-core/` 与 `tesla-native/`），与 [EvuiOS](https://github.com/lcy0828/evuios) 和 [evuios-store](https://github.com/lcy0828/evuios-store) 协同工作；EVUI **手机端 App 与云端服务**为独立闭源产品，不在此仓库中。

## 仓库结构

| 目录 | 说明 |
| --- | --- |
| `evui-core/crates/evui-carplay` | 无线 CarPlay 完整协议栈（MFi 3.0、SRP-6a、RTSP、mDNS 旁路、iAP2、H.264/HEVC、HID） |
| `evui-core/crates/evui-carlife` | CarLife 协议接收实现 |
| `evui-core/crates/evui-proto` | EVUI 车机端接收协议（发现、信令、视频/音频解包与触控回传） |
| `evui-core/crates/evui-media-bus` | 音视频帧总线、H.264/HEVC Annex-B 注入与会话状态机 |
| `evui-core/crates/evui-tesla-daemon` | 车机端主守护进程（静态 `x86_64-unknown-linux-musl`） |
| `tesla-native/presenter` | C++20 VA-API → X11 硬件解码展示器与 PipeWire/ALSA 音频/车内麦克风引擎（`evui-tesla-presenter`） |
| `tesla-native/qtcar-plugin` | QtCar 原生视图插件与 ABI 校验工具 |
| `tesla-native/evpkg` | EvuiOS `evui.connect` 应用包清单、前端页面与服务启动脚本 |
| `tesla-native/scripts` | 交叉编译、`.evpkg` 目录构建与实车辅助脚本 |

## 本地测试与构建

### 1. 运行 Rust 单元测试（macOS / Linux 均可）

```bash
cd evui-core
cargo test --workspace
```

### 2. 交叉编译车机产物并生成 `evui.connect` 包目录

需要安装 Rust（含 `x86_64-unknown-linux-musl` 目标）以及 Docker（用于编译 Linux `amd64` 的 C++20 VA-API 展示器）：

```bash
rustup target add x86_64-unknown-linux-musl
./tesla-native/scripts/build_evpkg.sh
```

构建完成后，会在 `tesla-native/dist/evui.connect/` 生成可直接交给 `evpkg pack` 打包签名的应用目录。

### 3. 与 EvuiOS 一起构建

在同级的 [EvuiOS](https://github.com/lcy0828/evuios) 仓库的 `scripts/local.env` 中配置：

```bash
: "${EVUIOS_CONNECT_DIR:=/path/to/evui-connect/tesla-native/dist/evui.connect}"
```

随后运行 EvuiOS 的 `./scripts/build_linux_amd64.sh` 即可将 `evui.connect` 签名并打包进 EvuiOS 安装包。

## 使用前提与安全声明

- 仅适用于已具备合法 root SSH 访问权限的 AMD Ryzen（MCU3 / INFOZ）特斯拉车机。本项目不提供、也不讨论任何车机越狱或漏洞利用方法。
- 不修改只读根分区 `/`；蓝牙驱动切换（`bluez-qca`）等系统覆写全部采用内存 `tmpfs` bind-mount，重启即恢复原厂状态。
- 处于测试阶段，请勿在驾驶中操作或观看视频，使用风险由车主自行承担。

## 许可

与 [EvuiOS](https://github.com/lcy0828/evuios/blob/main/LICENSE) 采用相同的**非商业源码公开许可**，详情见 [LICENSE](LICENSE)：

- 可以自用、修改并免费分享；
- **不得销售，不得用于任何商业产品或商业活动**；
- 修改后再分发须附带完整源码并保留许可声明。

本项目为非官方社区项目，与 Tesla, Inc. 和 Apple Inc. 没有任何关联，亦未获其授权或认可。
