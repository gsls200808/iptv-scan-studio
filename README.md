# IPTV 直播源检验与盲扫工具

基于 **Rust + Tauri 2 + Vue 3** 的桌面工具：批量生成/导入直播源地址，检测可用性，自动抓帧截图，并用本地 ONNX 模型识别台标、输出频道名；导入播放列表时可对原有频道名做模型纠错。

- 项目路径：`D:\code\iptv-scan-studio`
- 发布程序：`src-tauri\target\release\iptv-scan-studio.exe`（同目录需带 `models\` 与 `onnxruntime.dll`）

## 功能

### 1. 盲扫
- 地址表达式 `(起始-结束)` 递归展开，支持多段区间，先匹配先展开（两段及以上做笛卡尔积），例如：
  - `http://39.134.52.153/PLTV/88888888/224/3221225(001-999)/index.m3u8`
  - `http://host/(1-99)/(a-f)/index.m3u8`（两个变量同时循环，共 594 条）
  - 起止位数相同且以 `0` 开头时才补零，否则按整数递增。
- 支持十六进制循环：区间任一端含 `a`-`f` 时按 16 进制展开，例如 `(0-f)`、`(00-ff)`、`(0a-1f)`；两端都是纯数字时仍按十进制处理。
- 内置运营商预设（辽宁移动等），可估算地址总数。
- 并发数、单条超时、最大地址数可调，支持中途停止。

### 2. 播放列表导入
- 支持本地文件或远程 URL：`m3u` / `m3u8` / `txt` / `pls`。
- 自动识别 `#EXTINF` 的 `group-title`、频道名与后续 URL；UTF-8 失败时回退 GBK。

### 3. 可用性校验
| 协议 | 判定方式 |
| --- | --- |
| http/https | GET 返回 200/206，带浏览器 UA，最多跟随 8 次重定向 |
| rtsp | OPTIONS → 跟随 302 → DESCRIBE，要求返回 `application/sdp` |
| rtp/udp | 加入组播组后接收数据包（超时内收到即有效） |
| rtmp/tcp | TCP 连接成功 |

### 4. 自动截图
- 有效源用 ffmpeg 抓 3 帧，列表显示缩略图，点击「放大」查看原图（Esc 关闭）。
- HTTP 追加 UA、`-rw_timeout` 与断线重连；RTSP 走 TCP 传输；UDP 使用 `-timeout` + `-f mpegts`。
- 截图保存在 `%APPDATA%\com.admin.iptv-scan-studio\scans\scan_<时间戳>\<序号>\`，前端通过 `convertFileSrc` 读取。

### 5. 台标识别与频道名纠错
- 盲扫结果直接调用模型识别频道名。
- 播放列表模式先识别，再与原始频道名比对：规范化后两者不互相包含且置信度 ≥ 0.45 时给出「建议改为 …」，可筛选「待纠错」。
- 识别结果含频道名、置信度、来源（baseline / corner / hier / paid_text / paid）、Top-5 候选。

### 6. 导出
- 仅导出有效条目为 m3u，优先使用识别/纠错后的频道名。

## 模型

### 资产清单（`models/logo/`）

| 文件 | 说明 |
| --- | --- |
| `clip_vision.onnx` | CLIP 视觉塔，动态 batch，输入 `pixel_values [N,3,224,224]` → `embedding [N,512]`（已 L2 归一化），约 345 MB |
| `yolo_logo.onnx` | 台标检测，输入 `images [1,3,640,640]` → `output0 [1,5,8400]`，约 12.6 MB |
| `hier.onnx` | 央视子分类（mobilenet_v2），`[1,3,64,192]` → `[1,20]` |
| `paid.onnx` | 付费频道子分类，`[1,3,64,192]` → `[1,24]` |
| `logo_meta.json` | 词表、归一化参数、融合权重、阈值、各分支配置 |
| `head_weight.f32` / `head_bias.f32` | 线性分类头（137×512） |
| `classvec.f32` / `textvec.f32` | zero-shot 类向量与文本向量 |

OCR 模型在 `models/ocr/`：`det.onnx`（DB 检测）、`rec.onnx`（CTC 识别）、`keys.txt`（字典），来自 umiocr-http-rs 的 PaddleOCR 资产。

### 推理流程

```
YOLO 640 letterbox → 框过滤(conf/aspect/area，必要时 relax) → NMS 0.5
→ 跨帧聚类(IoU 0.3) → 中值框 + 4% padding → CLIP 裁片(短边 224)
→ 线性头 + zero-shot 融合(0.5·p_head + 0.5·p_zs) → 多帧投票
→ 决策链：baseline → corner OCR(CGTN/CETV) → hier → paid_text → paid CNN
```

融合与阈值：`zs_scale=10.0`、`fusion_w=0.5`；默认 `min_prob=0.11`、`min_margin=0.045`，按类别在 `logo_meta.json` 的 `class_overrides` 中放宽。

## 模型支持的词表

主词表共 **137 类**（以 `models/logo/logo_meta.json` 的 `classes` 为准）。仅这些频道名可被识别或纠错，词表外的频道会返回「未知」或仅给出相近候选。

### 央视（18）

```
CCTV1  CCTV2  CCTV3  CCTV4  CCTV5  CCTV5+  CCTV6  CCTV7  CCTV8  CCTV9
CCTV10 CCTV11 CCTV12 CCTV13 CCTV14 CCTV15 CCTV16 CCTV17
```

### 教育 / 国际（5）

```
CETV1  CETV2  CETV3  CETV4  CGTN
```

### 付费与专业频道（24）

```
CHC动作电影  CHC家庭影院  CHC影迷电影  世界地理  兵器科技  国学
央视台球  央视文化精品  女性时尚  快乐垂钓  怀旧剧场  文物宝库
梨园  武术世界  电视指南  第一剧场  老故事  风云剧场  风云足球
风云音乐  高尔夫网球  睛彩广场舞  睛彩竞技  睛彩篮球
```

### 省级卫视（38）

```
三沙卫视  东南卫视  东方卫视  云南卫视  内蒙古卫视  兵团卫视  农林卫视
北京卫视  吉林卫视  厦门卫视  四川卫视  天津卫视  宁夏卫视  安多藏语卫视
安徽卫视  山东卫视  山东教育卫视  山西卫视  广东卫视  广西卫视  康巴卫视
新疆卫视  江苏卫视  江西卫视  河北卫视  河南卫视  浙江卫视  海南卫视
深圳卫视  湖北卫视  湖南卫视  甘肃卫视  西藏卫视  西藏藏语卫视  贵州卫视
辽宁卫视  重庆卫视  陕西卫视
```

> 词表按实际频道名收录：上海、福建、黑龙江、青海等省份的卫视以「东方卫视」「东南卫视」等名称出现，没有以省名命名的条目。

### 购物频道（7）

```
优购物  好享购物  好易购  宜佳购物  家有购物  央广购物  聚鲨环球精选
```

### 卡通 / 少儿（6）

```
优漫卡通  卡酷少儿  嘉佳卡通  金鹰卡通  江西少儿  浙江少儿
```

### 纪实 / 科教（3）

```
金鹰纪实  北京纪实科教  之江纪录
```

### 省级地面 / 城市 / 专业频道（36）

```
广东新闻  广东民生  广东珠江
江苏体育休闲  江苏国际  江苏城市  江苏影视  江苏教育  江苏新闻  江苏综艺
江西公共农业  江西新闻  江西移动电视  江西经济生活  江西都市  江西陶瓷
沈阳新闻综合  盘锦新闻综合  盘锦都市  阜新综合
辽宁公共  辽宁北方  辽宁影视剧  辽宁教育青少  辽宁移动电视  辽宁经济  辽宁都市
浙江国际  浙江教科影视  浙江新闻  浙江民生休闲  浙江经济生活  重庆新闻  钱江都市
咪咕  咪视界
```

### 子分类词表

| 分支 | 类数 | 词表 |
| --- | --- | --- |
| `hier`（央视子头） | 20 | CCTV1–CCTV17、CCTV4K、`__neg__` |
| `paid`（付费子头） | 23 + 1 | 电视指南、怀旧剧场、高尔夫网球、老故事、CHC家庭影院、梨园、家庭理财、风云足球、文物宝库、兵器科技、第一剧场、世界地理、央视文化精品、风云剧场、CHC影迷电影、风云音乐、快乐垂钓、女性时尚、CHC动作电影、书画、武术世界、国学、央视台球、`__neg__` |
| `corner`（角标 OCR） | — | 仅 `CGTN`；CETV 系列走 OCR 文本匹配，不依赖固定词表（`min_score=0.80`，完全匹配 `0.95`） |

> 注意：`paid` 子头中的「家庭理财」「书画」不在主词表 137 类内，只作为付费子头的内部类；`hier` 中的 `CCTV4K` 同样不在主词表。

## 目录结构

```
iptv-scan-studio/
├── models/                 # 模型资源（构建时随包）
│   ├── logo/               # CLIP / YOLO / hier / paid / 元数据 / 权重
│   └── ocr/                # det.onnx / rec.onnx / keys.txt
├── runtime/
│   └── onnxruntime.dll     # 动态加载的推理运行时
├── src/                    # Vue 前端
│   ├── App.vue             # 主界面（盲扫/播放列表、列表、放大、导出）
│   ├── api.ts              # 命令封装
│   ├── types.ts            # 前后端数据类型
│   └── styles.css
├── src-tauri/              # Rust 后端
│   ├── src/
│   │   ├── commands.rs     # 7 个 Tauri 命令与扫描编排
│   │   ├── scan/           # expr 表达式、playlist 解析、validate 校验
│   │   ├── media.rs        # ffmpeg 抓帧
│   │   ├── infer/logo.rs   # 台标识别与决策链
│   │   ├── ocr/            # PaddleOCR det/rec ONNX 推理
│   │   ├── imageutil.rs    # 缩放/裁剪/letterbox/归一化
│   │   ├── models.rs       # logo_meta.json 结构与权重加载
│   │   └── state.rs        # 路径解析、引擎缓存、扫描会话
│   ├── capabilities/       # 权限（窗口尺寸调整等）
│   └── tauri.conf.json     # 打包资源与 assetProtocol 配置
└── tools/
    └── export_models.py    # 训练包 → ONNX 导出脚本
```

## 运行依赖 ffmpeg

抓帧截图与频道名识别依赖 ffmpeg（程序通过命令行调用，不随包分发）：

- 自动截图：有效源抓 3 帧生成缩略图
- 放大预览、重抓帧识别：重新抓帧后再跑台标/OCR 模型
- rtp / udp / rtsp / rtmp 等非 HTTP 源的画面抓取

未安装或不在 PATH 时，可用性校验、播放列表解析、导出、手动改名等功能仍可正常使用，
但抓帧会失败并在结果行显示「截图失败: ...」，识别环节无法产出频道名。顶部环境信息会显示 ffmpeg 是否可用及版本。

也可通过环境变量 `IPTV_FFMPEG` 指定 ffmpeg 可执行文件的完整路径，优先级高于 PATH。

### Windows 下载安装 ffmpeg

下载 [BtbN/FFmpeg-Builds](https://github.com/BtbN/FFmpeg-Builds/releases) 中 `*-win64-gpl.zip`，解压后把 `bin` 目录加入 PATH：

```powershell
$env:Path="C:\ffmpeg\bin;"+$env:Path
```

### Linux 安装 ffmpeg

Ubuntu / Debian 系列：

```bash
sudo apt update
sudo apt install ffmpeg
```

CentOS / RHEL 系列：

```bash
sudo dnf install epel-release
sudo dnf install ffmpeg ffmpeg-devel
```

### macOS 安装 ffmpeg

Homebrew 安装：

```bash
brew update
brew upgrade
brew install ffmpeg
```

### 验证

```bash
ffmpeg -version
```

## 构建与运行

环境要求：Node.js 18+、Rust stable（本机为 `x86_64-pc-windows-gnu`）、ffmpeg 在 PATH 中（见上节）、WebView2 运行时。

```powershell
# 安装前端依赖
npm install

# 开发模式
npm run tauri dev

# 发布构建（不生成安装包）
npm run tauri build -- --no-bundle
```

Windows GNU 工具链需保证 MinGW 的 `bin` 在 PATH 中，例如：

```powershell
$env:Path="C:\Users\admin\mingwbin\mingw64\bin;C:\Users\admin\.cargo\bin;"+$env:Path
```

产物：`src-tauri\target\release\iptv-scan-studio.exe`，构建会同时把 `models/` 与 `onnxruntime.dll` 复制到该目录，可整体拷贝分发。

### 模型目录解析顺序
1. exe 同目录 `models/`
2. Tauri `resource_dir()/models`
3. 开发期回退：`CARGO_MANIFEST_DIR/../models`

### ONNX Runtime 查找顺序
1. exe 同目录 `onnxruntime.dll`
2. `resource_dir()/onnxruntime.dll`
3. 开发期回退：`CARGO_MANIFEST_DIR/../runtime/onnxruntime.dll`

## 已知限制

- 词表固定 137 类，未覆盖的频道无法输出准确名称；可重新训练并重跑 `tools/export_models.py` 替换模型。
- 识别约 4.8–5 秒/路（3 帧，含 OCR 触发），大列表建议降低并发或关闭「OCR 辅助」。
- MSI/NSIS 安装包需要联网下载 WiX/NSIS；离线环境请使用 `--no-bundle` 的便携目录。
- 双击列表缩略图依赖 `assetProtocol` 的 `$APPDATA/**` 作用域，若修改截图目录需同步调整 `tauri.conf.json`。
- `src-tauri/src/bin/reco_test.rs` 为模型离线验证用的调试程序，不参与主程序构建。
