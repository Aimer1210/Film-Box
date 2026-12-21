# FilmBox 影音工具箱 v2.1.0

基于 **Tauri 2 + 纯 Rust** 构建的 macOS 风格可扩展桌面工具箱，单包开箱即用，无需安装 Node.js / Python / FFmpeg / MySQL。

## 内置四大功能模块

### 1. 视频下载（`video-download`）
- 多源番号 / FC2 磁力搜索，自动探测系统代理，支持智能画质与中字/无码标签优选排序。
- 集成 Everything（`bin/es.exe`）本地快速查重，避免重复下载。
- 内置 WebView2 验证窗口一键获取站点 Cookie（严格同主机作用域校验，防跨站泄露）。
- 支持批量推送至迅雷 / 系统默认下载协议，支持全局快捷键与托盘后台保活。

### 2. 视频分类（`video-classify`）
- 内置纯 Rust ONNX Runtime 本地抽帧 AI 检测有码 / 无码 / 疑似，支持点击标签手动改标及结果缓存。
- 支持「按演员名」「按有码/无码」「有码/无码 → 演员」三种归档模式，可自定义目录名与文件名后缀标记。
- 支持单文件勾选、一键清空、同批次重名自动避让、安全跨盘分块复制（支持中途取消与退出确认）。

### 3. 视频拼接（`video-concat`）
- 基于内置 FFmpeg 自动探测视频/音频流参数，实时检查片段兼容性。
- 同规格零转码秒级无损合并；异构规格自动重编码，支持 Intel QSV / NVENC / AMF 硬件加速与缺音轨等长静音补齐（缺时长无声视频显式报错不盲拼）。
- 支持 Pointer Events 拖拽调序（兼容 Windows 文件拖放）、键盘上下移、边缘自动滚动、历史记录与取消/退出保护。

### 4. 视频命名（`video-rename`）
- 统一整合 **JAV** 与 **FC2** 命名规范化（提供「自动识别 / 仅 JAV / 仅 FC2」三种模式），坚持**先只读扫描预览、再确认执行**。
- **FC2 规则**：统一 `FC2-数字编号[-后缀]` 格式，清理下载站前缀，支持短编号 `fc数字`、编号后 `_` 转 `-`、删除结尾「合并」标记，并在执行后自动做残留旧格式复核。
- **JAV 规则**：统一 `系列(大写)-编号-演员名`，自动清理前缀域名与按词元剥离版本标记（`-C`/`_CH`/`-UC`/`4K`/`AI`/`LTX` 等），支持文件夹同步改名（含单选视频文件或单个同番号目录联动）。
- **预览交互与译名库**：支持行内手动修改新名（IME 安全回车 + 非法字符实时拦截）、单行/批量勾选、冲突跳过与 Windows 大小写两步改名（`MoveFileExW` 不覆盖）；复用 JavBus Cookie 在线补演员，配套纯本地 JSON 译名库（支持导入 `actor_map.json` / `actor_conflicts.json`，冲突不自动裁决）。

## 平台特性与安全加固
- macOS 风格无边框界面，浅色 / 深色主题实时同步，工具切换后台保活，支持直接拖入视频文件或文件夹。
- 独立 **「设置」** 页面（双列自适应 Grid + 分段单选）：管理关闭按钮行为、动态展示当前版本号、GitHub Release 在线检查更新与仓库一键跳转。
- 严格 CSP 策略（禁止内联脚本注入）、`postMessage` 同源校验、`shell_open` 白名单校验、强制 Rust 侧 SHA-256 更新包校验与全量配置原子写入。

## 内置依赖（开箱即用）
- `bin/ffmpeg.exe`（FFmpeg Essentials 精简版）：用于视频拼接与 AI 有码/无码检测抽帧，**已内置，无需额外安装**。
- `onnxruntime.dll` + `models/lada_mosaic_detection_model_v4_fast.onnx`：本地 AI 马赛克检测引擎与模型。
- `bin/es.exe`：Everything 命令行查重工具。

## 在线更新
- 仓库地址：https://github.com/Aimer1210/Film-Box
- 打开左侧栏底部 **「设置」→「检查更新」** 即可检测 GitHub Release 最新版本，支持带代理下载、SHA-256 校验与一键热替换重启。

## 构建与测试
```powershell
cd src-tauri
cargo test
cargo build --release
```
