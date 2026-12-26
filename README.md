<p align="center">
  <img src=".github/assets/icon.png" width="128" alt="Infuse Player">
</p>

<h1 align="center">Infuse Player · Windows 私人影库播放器</h1>

<p align="center">
  <img src="https://img.shields.io/badge/platform-Windows-blue?style=flat-square" alt="Platform">
  <img src="https://img.shields.io/badge/engine-mpv-orange?style=flat-square" alt="Engine">
  <img src="https://img.shields.io/badge/license-GPL_v3-blue?style=flat-square" alt="License">
  <img src="https://img.shields.io/badge/UI-9%20languages-success?style=flat-square" alt="Languages">
</p>

<p align="center">
  <img src=".github/assets/screenshot.png" width="800" alt="剧集海报墙">
</p>

一个基于 **mpv + Tauri** 的 Windows 本地 WebDAV 影库播放器。它把 mpv 的全格式播放能力、OpenList 的多网盘聚合、TMDB 海报墙刮削，以及一整套为「沉浸看片」打磨的交互（无边框、智能隐藏、窗口自适应、全局快捷键）整合在一起。零遥测、完全本地运行。

**这是经过大量深度定制的个人版本**，不是上游原版——从播放内核的行为、海报墙的识别规则，到每一处交互细节（无边框沉浸、全局热键、屏幕自适应、CC 字幕渲染、OpenList 自动更新等）都做了重新打磨。下面的功能列表里，标注「本分支定制」的就是原版没有、专门加上的改动。

<p align="center">
  <img src=".github/assets/screenshot-home.png" width="800" alt="首页历史与播放记录">
</p>

> 本项目基于开源项目 [BrushLLM Player](https://github.com/BrushLLM/brushllm-player)（GPL-3.0）深度定制，已做大量功能增强与问题修复。上游许可证与署名见 [`LICENSE`](LICENSE) 与 [`README.upstream.md`](README.upstream.md)。

---

## 本分支定制改进清单

相对上游原版，这个分支做了以下重新打磨（不是简单换皮，涉及 Rust 后端、React 前端、窗口系统集成多处代码）：

| 模块 | 改进 |
| --- | --- |
| 无边框沉浸 | 静止 5 秒隐藏鼠标+标题栏+控制栏；解决隐藏系统标题栏导致的画面跳动（按标题栏高度精确补偿视频窗口坐标） |
| 鼠标自动隐藏 | 加大静止判定阈值 + 前端节流，修复鼠标微抖导致计时器不断重置、永不隐藏的问题 |
| CC 字幕黑屏 | 重写视频窗口「挖洞」逻辑：只选可见菜单、去重、关闭强制重绘，彻底消除字幕菜单滚动黑屏 |
| TMDB 识别 | 双语（zh-CN + en-US）双搜合并，让英文原名（如 Gachiakuta）也能正确识别 |
| 季集解析 | 新增 `3x05`、`5季`、`五季` 等季号格式识别，修复 `s5e2` 被误判为第 1 季 |
| 窗口缩放 | Ctrl + 主键盘 +/- 缩放，设合理下限，放大到近满屏自动进入全屏 |
| 窗口置顶 | Ctrl + A 全局开关，默认关闭、记住用户选择，不再自动改回 |
| 屏幕自适应 | 按 13-14" 至 34" 分档设定启动/画中画窗口大小 |
| 窗口拖拽 | 画面上按住左键（触控板双击按住）拖动窗口，且不误触发播放/暂停 |
| 全屏切换 | 修复从全屏退回默认模式后 idle 隐藏失效的问题 |
| OpenList 更新 | 改为启动时检测，有新版弹 5 秒无按钮小提示，无新版完全静默 |
| 打开方式 | 绿色版启动即自动注册到视频文件的「打开方式」（22 种格式），不抢默认播放器 |
| 在线弹幕 | 按片名自动从公开弹幕库匹配并加载滚动弹幕，走字幕通道、跟随无边框/全屏/画中画 |
| 性能 | 海报异步解码，滚动更顺 |
| 稳定性 | 修复编译白屏（去除 devUrl、改用 tauri build 正式打包） |

---

## 核心功能

### 播放
- **全格式**：基于 mpv，MKV / MP4 / MOV / WebM / ISO 蓝光镜像 / FLAC / MP3 等通吃
- **硬件解码**：D3D11VA 硬解，可实时切换
- **高规格片源**：支持 HDR 输出、杜比视界等 mpv 可处理格式
- **播放控制**：倍速、A-B 循环、逐帧步进、章节、断点续播、观看历史、书签
- **缓存策略**：本地/网络自动切换缓冲（本地 64 MiB / 远程 512 MiB），拖动进度条不卡顿
- **75% 预读下一集**：当前集播到 75% 时后台预热下一集前 6 MB，切集近乎瞬时

### 片库与刮削
- **海报墙**：TMDB 自动刮削海报、简介、剧集信息
- **双语智能识别**：中文名 + 英文原名双搜合并，中文片名和 `Gachiakuta` 这类英文原名都能识别
- **剧集识别**：支持 `S01E02`、`第2季`、`3x05`、`5季` 等多种季集命名格式
- **媒体源**：WebDAV / OpenList 挂载，多网盘聚合（阿里/百度/115 等经 OpenList）
- **局域网 / 流媒体**：HTTP(S)、m3u8/HLS，可调预读缓冲与 User-Agent

### 字幕
- **自动挂载**：同名外挂字幕自动加载，ASS/SSA 原生渲染（libass）
- **实时样式**：字体、大小、颜色、位置即时调整
- **轨道菜单**：多语言字幕轨切换，长列表滚动流畅（针对黑屏闪烁做了专门修复）

### 沉浸交互（本分支重点定制）
- **无边框沉浸**：默认播放时鼠标静止 5 秒 → 鼠标 + 顶部标题栏 + 底部控制栏全部隐藏，画面尺寸与位置纹丝不动；动一下鼠标全部恢复
- **Ctrl + 主键盘 + / -**：调整窗口大小。缩到 960×600 停（不会太小），放大到接近整屏自动进入全屏。（小键盘 +/- 仍是音量）
- **Ctrl + A**：全局置顶开关。默认不置顶，手动开启后自动记住，程序不会自己关掉
- **屏幕尺寸自适应**：按 13-14" / 15.6" / 16-17" / 21.5-24" / 27" / 32" / 34" 分档设定启动窗口大小（以分辨率推算档位）
- **拖拽移动**：在画面上按住左键（触控板双击后按住）即可拖动窗口，纯单击仍是播放/暂停、纯双击仍是全屏
- **画中画**：小窗浮动，独立尺寸档位

### 其他
- **在线弹幕**：控制栏点弹幕按钮，按当前片名自动从公开弹幕库搜索匹配并加载滚动弹幕；内置多个免费弹幕源自动切换，无需自建服务器、无需填 key；弹幕通过 ASS 字幕通道渲染，跟随无边框/全屏/画中画，再点一次关闭
- **OpenList 自动更新**：每次启动检测内核新版，有新版弹 5 秒小提示（无新版完全静默），自动下载验证后替换
- **防休眠保活**：配合 AListHelper 实现息屏/合盖场景下的网络保活
- **9 国语言**：界面多语言即时切换
- **零遥测**：不上传任何使用数据

---

## 快捷键

| 快捷键 | 功能 |
| --- | --- |
| `Ctrl` + `A` | 开启/关闭窗口置顶（全局生效，任何页面） |
| `Ctrl` + 主键盘 `+` / `-` | 放大/缩小窗口（缩到 960×600 停，放大到近满屏自动全屏） |
| 小键盘 `+` / `-` | 音量 +/- |
| 鼠标静止 5 秒 | 隐藏鼠标 + 控制栏 + 标题栏（无边框沉浸） |
| 画面上按住左键拖动 | 移动窗口 |
| 单击画面 / 双击画面 | 播放暂停 / 全屏切换 |

---

## 从源码编译

> 编译环境：Windows + Node.js 18+ + Rust + WebView2 + MinGW 的 `windres`

```bash
cd tauri
npm install
npx vite build          # 构建前端

# 后端 + 打包（必须用 tauri build，不能只 cargo build）
npx tauri build
```

**重要**：必须用 `npx tauri build` 正式打包。只跑 `cargo build --release` 会让程序去连 `localhost:5173` 开发地址，打开白屏。

**运行时依赖**：`mpv.exe` 与 `openlist.exe` 为独立运行时程序，需放在 `src-tauri/bin/` 目录（绿色版中已附带）。

**TMDB Key**：本项目不在源码中内置任何 API Key。运行时在「设置」中自行填入 TMDB Key（仅保存在本机）。

---

## 目录结构

```
├── tauri/                      # Tauri 主程序（Windows 版）
│   ├── src/                    # React + TypeScript 前端
│   │   ├── App.tsx             # 主逻辑：沉浸交互、快捷键、片库
│   │   ├── components/         # UI 组件（LibraryScreen 海报墙等）
│   │   └── index.css           # 样式（无边框 idle 规则在此）
│   └── src-tauri/
│       ├── src/
│       │   ├── lib.rs          # 后端命令：屏幕适配、置顶、更新提示
│       │   ├── video_host.rs   # 原生视频窗口：挖洞、拖拽、缩放、热键
│       │   ├── tmdb.rs         # TMDB 双语识别与海报刮削
│       │   ├── preload.rs      # 75% 预读下一集
│       │   ├── openlist.rs     # OpenList 内核自动更新
│       │   └── mpv/            # mpv IPC 控制与缓存策略
│       └── tauri.conf.json     # 窗口配置
├── Sources/                    # 原始 Swift/macOS 实现（上游保留）
├── Tests/                      # 测试（上游保留）
├── docs/                       # 多语言 README（上游保留）
├── LICENSE                     # GPL-3.0（上游）
└── README.upstream.md          # 上游原版 README
```

---

## 隐私

- 无遥测、无数据上报
- 不内置任何 API Key / 账号密码
- TMDB Key、WebDAV 账号等敏感信息均保存在本机，不随源码分发

---

## 许可证

GPL-3.0。基于 [BrushLLM Player](https://github.com/BrushLLM/brushllm-player) 修改，保留上游版权声明。

## 在线弹幕（弹弹play 开放弹幕网络）

播放时点控制栏「弹幕」按钮即可加载在线弹幕。官方接口需要一个免费的 AppId / AppSecret：

1. 访问 [弹弹play 开放弹幕网络开发者中心](https://dev.dandanplay.com)，注册并创建应用
   - 应用类型：`弹幕工具`；项目类型：`个人开发者学习 / 测试` 或 `开源项目（非商业）`
   - 提交审核，通过后获得 `AppId` 与两个 `AppSecret`（任选其一）
2. 打开播放器 → 设置 → **「弹弹play 弹幕 API 凭证」**，填入 `AppId` 和 `AppSecret` 并保存
3. 凭证只保存在本机（`<app_data_dir>/danmaku.json`），也可放 `danmaku.json` 到 `Infuse.exe` 同目录：
   `{"app_id": "...", "app_secret": "..."}`
4. 请求采用官方签名模式（`X-AppId` / `X-Timestamp` / `X-Signature`），`AppSecret` 不随请求明文发送，也不会写入本仓库

未填写凭证时会尝试内置公开弹幕源，可用性取决于网络环境。

弹幕服务由 [弹弹play 开放弹幕网络](https://www.dandanplay.com) 提供。
