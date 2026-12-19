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
  }
]
