# BrushLLM Player — 源码说明（v0.0.75）

Windows x64 的 AList/WebDAV 视频播放器：Tauri 2 + React 19 + TypeScript + Rust，
播放由内置 mpv 子进程（JSON IPC）完成，视频用原生子窗口（--wid）绘制。

## 目录
- `tauri/` — 前端（React/TS/Vite）与 Rust 后端（`tauri/src-tauri/`）
  - `tauri/src/` 界面：`App.tsx`（播放器）、`components/LibraryScreen.tsx`（片库/首页）
  - `tauri/src-tauri/src/`：`lib.rs`（命令与窗口）、`servers/`（WebDAV/队列/字幕）、
    `catalog.rs`（片库扫描与剧集识别）、`mpv/`（mpv 控制与 IPC）、`video_host.rs`（原生画面窗口）
- `Sources/`、`Package.swift` — macOS 开发用外壳（Windows 交付物不使用）
- `WINDOWS-PORTABLE.md` — 便携版使用说明

## 构建（Windows 目标，可在 macOS 交叉编译）
```bash
# 前端
cd tauri
npm install
npx tsc --noEmit
npx vite build

# Rust（需要 rustup target add x86_64-pc-windows-msvc；macOS 上可用 cargo-xwin）
cd src-tauri
BRUSHLLM_TMDB_KEY=<your tmdb v3 key> \
  cargo xwin build --release --features custom-protocol --target x86_64-pc-windows-msvc
```
产物：`tauri/src-tauri/target/x86_64-pc-windows-msvc/release/brushllm-player.exe`

## 运行时依赖（不在本压缩包内）
`tauri/src-tauri/bin/` 需要放入：
- `mpv.exe`（Windows x64 版 mpv）
- 可选的 `ffmpeg`/`ffprobe`
构建脚本会把这些资源打包进安装目录。

## 测试
```bash
cd tauri && node --test tests/*.test.mjs        # 前端 57 项
cd tauri/src-tauri && TAURI_CONFIG='{"bundle":{"resources":[]}}' cargo test   # 后端 89 项
```

## 日志
运行日志：`%APPDATA%\dev.brushllm.player\logs\brushllm.log`
应用内「设置 → 日志」可复制 / 导出 txt。
