/**
 * FilmBox 工具箱注册表
 * ------------------------------------------------------------------
 * 新增内置工具只需：
 *   1. 在 ui/tools/<id>/index.html 放入工具页面；
 *   2. 在下方数组添加一条注册信息，首页卡片、搜索、分类、收藏和侧边栏会自动生效。
 */
window.DEVBOX_CATEGORIES = [
  { id: 'all', name: '全部工具' },
  { id: 'media', name: '影音处理' },
  { id: 'file', name: '文件整理' }
]

window.DEVBOX_TOOLS = [
  {
    id: 'video-download',
    name: '视频下载',
    subtitle: '多源磁力搜索与批量下载',
    desc: '聚合多源番号搜索、画质与字幕智能优选、Everything 本地查重、内置窗口取 Cookie 及批量推送下载器。',
    category: 'media',
    categoryName: '影音处理',
    icon: '⬇',
    accent: 'linear-gradient(145deg, #007aff, #00c7be)',
    entry: './tools/video-download/index.html',
    tags: ['番号', '磁力', '搜索', '下载', '去重', 'Everything', 'Cookie'],
    badge: '已内置'
  },
  {
    id: 'video-classify',
    name: '视频分类',
    subtitle: '演员归档与 AI 有码/无码检测',
    desc: '内置纯 Rust ONNX 模型本地抽帧识别有码/无码，支持按演员、有码/无码或二级目录自定义归档、单文件勾选与安全跨盘移动。',
    category: 'file',
    categoryName: '文件整理',
    icon: '🗂',
    accent: 'linear-gradient(145deg, #5856d6, #af52de)',
    entry: './tools/video-classify/index.html',
    tags: ['分类', '归档', '演员', '无码', '有码', 'AI', 'ONNX', '整理'],
    badge: '本地 AI'
  },
  {
    id: 'video-concat',
    name: '视频拼接',
    subtitle: '智能排序、无损合并与自动补音',
    desc: '基于内置 FFmpeg 自动探测视频/音频参数，同规格零转码秒级合并，异构规格自动重编码（支持 QSV 硬件加速与缺音轨静音补齐），支持拖拽调序与完整性校验。',
    category: 'media',
    categoryName: '影音处理',
    icon: '🎬',
    accent: 'linear-gradient(145deg, #ff9500, #ff3b30)',
    entry: './tools/video-concat/index.html',
    tags: ['拼接', '合并', '无损', '转码', 'QSV', 'FFmpeg'],
    badge: '内置 FFmpeg'
  },
  {
    id: 'video-compress',
    name: '视频压缩',
    subtitle: '硬件加速批量压缩与灵活输出目录',
    desc: '参考 HandBrake 工作流设计，支持输出到指定文件夹（保留子目录结构）或源文件夹（追加后缀/安全替换/子目录），内置 QSV AV1/HEVC/H.264 多任务并发压缩与体积对比。',
    category: 'media',
    categoryName: '影音处理',
    icon: '🗜',
    accent: 'linear-gradient(145deg, #007aff, #5856d6)',
    entry: './tools/video-compress/index.html',
    tags: ['压缩', 'AV1', 'HEVC', 'H.264', 'QSV', 'HandBrake', 'FFmpeg', '批量'],
    badge: 'QSV 硬件加速'
  },
  {
    id: 'video-rename',
    name: '视频命名',
    subtitle: 'JAV / FC2 番号规范化批量改名',
    desc: '先扫描预览再执行：统一 FC2 编号与 JAV 番号格式，去下载站前缀、剥离版本标记，支持 JavBus（JAV）与 JavDB（FC2）双源在线补演员并与本地译名库联动，支持行内改名、冲突校验与安全改名护栏。',
    category: 'file',
    categoryName: '文件整理',
    icon: '✏️',
    accent: 'linear-gradient(145deg, #34c759, #00c7be)',
    entry: './tools/video-rename/index.html',
    tags: ['重命名', '番号', 'FC2', 'JAV', '演员', '译名库', '整理'],
    badge: '先预览后执行'
  }
]
