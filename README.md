# scrcpy-mask (个人改进版)

> **原项目：[AkiChase/scrcpy-mask](https://github.com/AkiChase/scrcpy-mask)**
> 本仓库是基于上游 master（`f490d8b`，PR #140 合并点）的个人 fork，在其基础上围绕**投屏延迟、屏幕指针、adb 稳定性、构建体验**做了 6 项改动。
> 原项目的功能介绍、使用教程、构建说明请参考原仓库及其中文文档。

## 与原项目的差异

### 1. 屏幕指针覆盖层（MaskPointer）

原项目只把映射光标画在 PC 镜像窗口里，手机自身屏幕上看不到指针位置。本 fork 通过一个可选的 **MaskPointer APK**，把映射光标以悬浮窗形式实时绘制在**手机自己的屏幕上**，且天然绝对精确（PC 侧算出什么坐标，手机就显示什么坐标，不依赖 Android 输入增益模型）。

- **链路**：PC 侧监听 `tcp:27182`，通过 `adb reverse` 建立设备 `tcp:27183 → PC tcp:27182` 隧道；APK 连接后以 8 字节小端帧 `[u16 x][u16 y][u16 flags][u16 seq]` 流式接收坐标，按设备当前旋转直接移动一个自尺寸化的悬浮窗（纯合成器移动，无重绘）。
- **三个坐标生产者**：映射模式每帧流式发送虚拟光标；普通触摸控制镜像注入坐标，但在光标流 300ms 内的新鲜期让位；FPS 视角锁定时压制图标（避免开火触摸把指针拽到准星处）。
- **无线延迟加固**（基于 3 分钟级 dbg.txt 实测数据驱动）：
  - 发送侧去重 + 200ms 保活——实测 39% 的帧是重复坐标，原来纯属空耗 WMS/SurfaceFlinger；
  - 接收侧 8ms 微批聚合——8 字节微包会被 adbd/wifi 凑批成约 9 帧一簇、以 77-83ms 抖动到达，聚合成单次写后骤停率 0.83/s → 0.24/s；
  - 1.5s 贴边宽限——光标滑出窗口边缘时不再立即停流（曾造成指针"冻结→消失→跳回"17 次/轮）；
  - 映射常态下**常驻光标抓取**——物理光标完全无法离开 mask 窗口，从根源上消除贴边问题（Alt+Tab 经失焦→Stop→回焦链路仍然可用）。
- 静默 250ms 后自动隐藏图标；APK 缺失时全部路径 best-effort 降级，**绝不阻塞控制链路**。

> 注意：MaskPointer APK 不在本仓库内（源码与构建脚本在开发机 `local/apk/`，未入库），需要随发布包单独分发。

### 2. 视频延迟与码率优化

针对无线 adb + 高帧率高码率场景（120fps 重度运动画面实测）：

- **CBR 强制恒定码率**：向 scrcpy server 追加 `video_codec_options=bitrate-mode=2,i-frame-interval=10`。实测 VBR 在运动峰值可达码率目标的 130%（40 Mbps 目标冲到 130.7 Mbps），引发 adbd 排队延迟尖峰；改 CBR 后峰值 45.4 Mbps（1.13 倍目标），手机侧编码器负载 27% → 15%。
- **PresentMode 改为 `AutoNoVsync`**：节省约 2ms 呈现延迟（副作用：渲染循环不再被垂直同步约束，CPU 占用会升高）。
- 推荐运行配置：H265 + 40 Mbps + max_size 1440 + 120 fps。
- **修复视频 FPS 统计错误**：原实现用"累计帧数 ÷ 当前窗口时长"，数值只增不减；改为按窗口计数，恢复真实帧率。

### 3. adb 通信重写（智能插座协议直连）

弃用 `adb_client` crate 对 host 服务的封装，改为直接与 adb server 的 smart socket 对话（hex 长度前缀请求、正确的 `FAIL` 原因提取、自动 `start-server`、支持 `ANDROID_ADB_SERVER_HOST/PORT`）。修复两个真实场景 bug：

- 设备列表解析：serial 含空格的设备（如 mDNS 去重后的 `"adb-<guid> (2)._adb-tls-connect._tcp"` 无线设备）会炸掉 `host:devices` 的正则，导致整个设备列表报错；
- `host:connect` / `host:pair`：这两个服务在 `OKAY` 之后才以 `FAIL + hex长度 + 原因` 报错，crate 误把原因当长度解析，抛出莫名其妙的 "invalid digit found in string"。

新增 en/ja/zh 三语错误文案。

### 4. 构建与发布体验

- **编译提速**：dev profile 只留行号级调试信息（原来 >100MB DWARF）；release 用 thin-LTO + 16 codegen units + incremental（链接 ~6min → ~1-2min）；MSVC 下启用 rust-lld 链接器。
- **`scripts/build-app.ps1` 一键构建部署**，并对预编译 FFmpeg `.a` 做哈希校验——cargo 会静默复用旧的 ffmpeg-sys 缓存（曾导致"测试二进制是新的 ffmpeg、应用里却是旧的"这一确切陷阱），哈希变化时自动清除缓存。
- **release 版资产查找**：从 exe 位置向上逐级查找 `assets/web/index.html`，`target/release/` 直跑不再出现 web UI 404 / scrcpy server jar 找不到；找不到时回退旧逻辑以保留原有报错。

## 提交对照

| 提交 | 内容 |
| --- | --- |
| `f46fd73` | 编译提速 + ffmpeg-sys 陈旧缓存防护 |
| `55191ea` | 修复视频 FPS 统计窗口计算 |
| `f825423` | CBR 编码选项 + AutoNoVsync 延迟尖峰缓解 |
| `e905f3f` | adb host 命令重写为 smart-socket 直连 |
| `8e8fb4e` | release 版从 exe 向上查找 assets |
| `53a5f5e` | 屏幕指针覆盖层 + 无线延迟加固 |

## 行为变化提示

- 映射模式（`MappingState::Normal`）下鼠标被**常驻抓取**在 mask 窗口内，无法移出——这是指针方案的配套设计；
- 视频呈现不再垂直同步，GPU/CPU 占用与画面撕裂感知可能与原版不同，介意可在 `src/main.rs` 改回 `AutoVsync`。

## 致谢

- 原项目 [AkiChase/scrcpy-mask](https://github.com/AkiChase/scrcpy-mask) 及其配套 [scrcpy-mask-server](https://github.com/AkiChase/scrcpy-mask-server)；
- [scrcpy](https://github.com/Genymobile/scrcpy) —— 一切的基础。
