# FilmBox 影音工具箱

基于 **Tauri 2 + 纯 Rust** 构建的可扩展 macOS 风格桌面工具箱集合，单文件轻量运行，无需 Node.js / Python 环境。

## 内置工具
1. **视频下载**（`video-download`）：多源番号磁力搜索、智能画质/字幕优选、Everything 本地查重、内置窗口取 Cookie、批量推送下载器、托盘与全局快捷键。
2. **视频分类**（`video-classify`）：纯 Rust 本地 ONNX Runtime 抽帧检测有码/无码，支持按演员 / 有码无码 / 二级目录自定义归档、单文件勾选、拖入导入与安全跨盘移动。

## 内置依赖（开箱即用）
- `bin/ffmpeg.exe`（FFmpeg Essentials 精简版）：用于 AI 有码/无码检测的时长读取与关键帧抽帧，**已内置，无需额外安装 FFmpeg 或 `ffprobe.exe`**。
- `onnxruntime.dll` + `models/lada_mosaic_detection_model_v4_fast.onnx`：本地 AI 马赛克检测引擎与模型。
- `bin/es.exe`：Everything 命令行查重工具（本机运行 Everything 时自动秒查重）。

## 在线更新
- 仓库地址：`https://github.com/Aimer1210/Film-Box`
- 点击顶部右侧 **「检查更新」** 即可检测 GitHub Release 最新版本，支持带代理下载、SHA256 校验与原子热替换重启。

## 工具扩展架构
- 前端采用 `ui/tools.js` 注册表 + 保活独立视图（`ui/tools/<id>/index.html`），切换工具时后台搜索或 AI 检测不中断，深浅主题实时同步。
- 新增工具只需在 `ui/tools/<id>/` 添加页面并在 `ui/tools.js` 注册元数据，首页卡片、搜索、分类、收藏与侧边栏自动生效。

## 构建
```powershell
cd src-tauri
cargo test
cargo build --release
```
