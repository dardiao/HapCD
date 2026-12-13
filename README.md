# HapCD — Terminal Downloader

HapCD is a terminal downloader that brings CLI-friendly download workflows into your terminal.

> 曾用名：HapRDL（0.7.4–0.11.6）、rdl（更早）。0.1.0 起改名 HapCD：命令行、仓库、数据目录一起改（`~/.haprdl` → `~/.hapcd`，首次运行自动把老目录里的设置、任务、Telegram 会话搬过来，老目录不动）；图形界面同时由 egui 换成 Iced 0.14。

## 特性

- **多线程分段下载**：HTTP Range 切段并行，默认 16 线程，上限 64；服务器不支持 Range 自动退化成单线程
- **断点续传**：`.part` 预分配 + `.json` 断点，中断重跑同一条命令接着下
- **任务队列**：`hapcd add / list / start / remove / clear`，失败不堵队
- **限速**：令牌桶全局限速，`--limit 2M` 这类写法
- **流媒体**：HLS / DASH，AES-128 解密，ffmpeg 合并音视频
- **HuggingFace**：`hapcd hf list / get / all`，LFS SHA256 下完自动校验
- **yt-dlp 页面解析**：`hapcd yt <页面链接>`，YouTube 等 1800+ 站点，清晰度上限默认 1080p（按短边算）
- **浏览器视频嗅探**：`hapcd serve` 本地服务（127.0.0.1:8472）+ Chrome 扩展，抓 `.m3u8` / `.mpd` / `.mp4`，打开 YouTube 页面自动发过去解析下载
- **Telegram 下载**：MTProto 原生客户端（grammers），登录、群/频道列表、视频列表、下载队列；单个视频 4 路并行，断点续传；Python 桌面版留下的未完成队列第一次打开自动搬进来
- **图形界面**（Iced）：任务列表（正在下载 / 已完成 / 回收站 / 下载记录）、新建任务弹窗、设置弹窗（通用 / 通知 / 浏览器插件 / 高级）、8 主题色、浅/深主题、边栏速度仪表盘、剪贴板监听自动弹新建框
- **在线更新**：GUI 启动 4 秒后自动查一次，之后每 6 小时查一次；`hapcd update` / `hapcd update --check`
- BT / 磁力：已跳过（用户决定 2026-12-02：现在很少人用了，不进默认构建）

## 安装

### 从源码构建（Mac / Windows / Linux）

```bash
git clone https://github.com/dardiao/HapCD.git
cd HapCD
cargo test
cargo build --release
./target/release/hapcd
```

- Rust 要新版（`limiter.rs` 的 `try_update` 在 1.89 上编不过，1.100.1 没问题；`rustup update stable`）。
- Mac：链接器或 `xcrun` 报错时装 Xcode 命令行工具（`xcode-select --install`）；YouTube 和流媒体合并需要 yt-dlp + ffmpeg。
- Windows：原生 Rust + MSVC（不是 WSL2），`set RUSTFLAGS=-C target-feature=+crt-static`；exe 图标由 build.rs 嵌 `assets/icon.ico`。

### macOS 应用包（CI）

推 `v*` tag，GitHub Actions 自动编 macOS Apple Silicon 的 `HapCD.app`（双击打开，不弹终端）和 Windows x64 包，挂到 GitHub Release 上。第一次打开如果系统提示无法验证开发者，右键点 HapCD.app → 打开，点一次就行；也可以把 HapCD.app 拖进“应用程序”文件夹。

## 使用

不带参数直接打开图形界面：

```bash
hapcd            # 等同 hapcd gui
hapcd gui
```

### 命令行直接下载

```bash
hapcd <URL> [-o 输出文件] [-t 线程数] [--limit 限速]

# 例子
hapcd https://example.com/file.zip -o file.zip -t 16
./target/release/hapcd https://example.com/big.iso -t 32
```

参数：

- `URL`：必填，HTTP/HTTPS
- `-o / --output`：不填就用链接最后一段文件名
- `-t / --threads`：默认 16，上限 64；服务器不支持 Range 时自动退化成 1
- `--limit`：如 `--limit 2M`

它是怎么工作的：

1. HEAD 探测 `Content-Length` 和 `Accept-Ranges`，不支持 Range / 小于 8MB / 未知大小就单线程
2. 支持 Range 就切成 N 段并行下，每段 `Range: bytes=start-end`，回 206 才写
3. 预分配 `.part` 文件，按偏移写，不用先下小文件再合并
4. 每段 `done` 写 `.json`，中断后重跑同一条命令自动续传
5. 总量对上才 rename 成最终名，对不上不 rename

### 任务队列

```bash
hapcd add https://example.com/a.zip
hapcd add https://example.com/b.mp4 -t 16
hapcd list
hapcd start --dest-dir ~/Downloads
# a.zip → ~/Downloads/archive/a.zip，b.mp4 → ~/Downloads/video/b.mp4
hapcd remove <id>   # 只删任务，不删文件
hapcd clear         # 清空队列，不删文件
```

暂停就是 Ctrl+C：当前任务的 `.part` / `.json` 还在，下次 `hapcd start` 从断点续传。

### 限速

```bash
hapcd https://example.com/big.iso --limit 2M
hapcd start --limit 1M   # 覆盖队列里所有任务的限速
```

### 流媒体（HLS / DASH）

```bash
# HLS：Mux 公开测试流，--quality 720 选 1280x720
hapcd stream https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8 -o mux720.mp4 --quality 720

# DASH：Big Buck Bunny，--quality 480 选 768x432（1500k）+ 音频
hapcd stream https://dash.akamaized.net/akamai/bbb_30fps/bbb_30fps.mpd -o bbb480.mp4 --quality 480

# 直接给链接也行，不用 stream 子命令
hapcd https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8 -o mux.mp4
```

只做公开无 DRM 的 VOD 流；直播、DRM、fMP4 的 HLS（#EXT-X-MAP）暂不支持，会明确报错，不出坏文件。流媒体没有断点续传，中断重跑会重新下；DASH 必须装 ffmpeg。分片临时目录放输出文件旁边（`.<文件名>.hapcd-tmp-<随机>`），成功后删掉。

### HuggingFace

```bash
# 列文件
hapcd hf list Qwen/Qwen2.5-0.5B

# 下一个文件（自动验 SHA256）
hapcd hf get distilbert/distilbert-base-uncased pytorch_model.bin

# 批量下 safetensors 分片
hapcd hf all Qwen/Qwen2.5-7B --include safetensors -o Qwen2.5-7B

# 私有/受限模型
export HF_TOKEN=hf_xxxx
hapcd hf get <私有仓库> <文件>
```

不预解析 CDN 直链，每次分片请求都走 HF resolve 链接拿新签名；HF 链接默认 16 线程；直接 `hapcd https://huggingface.co/.../resolve/...` 也行，会自动走 HF 模式。

### yt-dlp 页面解析

```bash
hapcd yt https://www.youtube.com/watch?v=aqz-KE-bpKQ
hapcd yt https://test-streams.mux.dev/x36xhzz/x36xhzz.m3u8
```

m3u8 走流媒体引擎，直链走下载引擎，分离音视频轨让 yt-dlp 自己下合并；没装 yt-dlp 会提示安装。默认清晰度上限 1080p（按短边算），`--quality 720` 可再压，`--quality 0` 为不设限拿最高。YouTube 弹“Sign in to confirm you're not a bot”时自动换安卓客户端再试；也可以用 `--cookies-from-browser firefox|chromium|edge|chrome` 或 `--cookies cookies.txt` 传 Cookie（解锁策略存在 `~/.hapcd/settings.json`，默认自动：先无 Cookie 直连，被拦截时依次试 Safari → Chrome → Edge → Firefox → Chromium → Brave → Arc，错误分类后才换下一档，走完还被拦就换安卓客户端）。

### 图形界面 + 嗅探

```bash
# 图形界面
hapcd gui

# 嗅探服务（浏览器扩展用，先跑这个再装扩展）
hapcd serve
# Mac 上也可以双击 run-serve.command 启动：没编译过会自动先编译，
# 服务已经在跑时会提示，不会重复起一个；窗口开着服务就在跑
```

扩展安装见 `extension/README.md`（Chrome → chrome://extensions → 开发者模式 → 加载已解压的扩展程序）。扩展抓 `.m3u8` / `.mpd` / `.mp4` 链接，点下载发给本机服务，文件存 `~/Downloads`；打开 YouTube 视频页（watch/shorts/live）自动把页面地址发过去走 yt-dlp 解析；页面上最大的可见视频右上角有个“HapCD 下载”小按钮，点一下就发给本机。浏览器里任意链接点右键 → “用 HapCD 下载这个链接”，直接发给本机服务开始下载。

### Telegram 下载

图形界面侧栏第三项 Telegram：填 api_id / api_hash / 手机号 / 验证码登录（两步密码只在需要时出现），登录后上面选群/频道（下拉框），下面是视频列表（按大小/日期/消息 id 排序，搜消息 id 或标题，多选），再下面是下载队列（进度/速度/剩余时间/完成时间，暂停/继续/重试/定位/删除）。单个视频 4 路并行下载，暂停/关掉再打开从断点续传；Telegram 一次下一个，排队按顺序来（防限速）。会话存在 `~/.hapcd/tg.session`，配置 `~/.hapcd/tg_config.json`，队列 `~/.hapcd/tg_queue.json`。

## 在线更新

GUI 启动 4 秒后自动查一次，之后每 6 小时查一次（设置 → 高级 → “启动时检查更新”能关）；发现新版本弹提示，点“立即更新”就下载 main.zip、解压、`cargo build --release` 编译、验 `--version`、写替换脚本、退出旧版、替换二进制 + extension + assets + 源码、文件夹改名（HapRDL-0.11.6 → HapCD-0.1.0）、重开 GUI。检查读的是 main 分支的 Cargo.toml 版本号，更新说明是最近 5 条 commit。命令行也能更新：`hapcd update`（`hapcd update --check` 只检查不更新）。注意：这套只在仓库公开时能用（私有仓库匿名读不到，会报 404）；编译要几分钟，界面会显示 cargo 的进度行；安装目录没写权限时会提前报错，不会悄悄失败。

## 数据目录

所有数据都在 `~/.hapcd/`（Windows 上是 `%USERPROFILE%\.hapcd`）：

- `settings.json` — 设置（解锁策略、下载目录、主题等）
- `tasks.json` / `gui_tasks.json` — 命令行队列 / 图形界面任务列表
- `tg.session` / `tg_config.json` / `tg_queue.json` — Telegram 会话、配置、下载队列

从老版本升级：第一次运行自动把 `~/.haprdl`（再老是 `~/.rdl`）里的全部文件搬到 `~/.hapcd`，老目录不动；新目录里已有的文件不覆盖。

## 版本历史（摘）

- **0.5.0**：终端页 ShellS 风格改版：顶部会话标签栏（每个会话一个标签，名字 + 状态，× 关闭，＋ 新建本地终端，标签多了横向滚动）+ 左侧 220px 主机边栏（搜索框、＋ 新建主机、已保存主机点一下就连）+ 新建主机弹窗（名称/主机/端口/用户名/认证方式/密码或密钥文件，名字非空存进 hosts.json）+ SFTP 改成标签栏最右的“文件传输”按钮切换（不再是顶部页签）；画布格子数按新布局重算（1024×768 → 68 列 × 39 行，1600×900 → 142 列 × 47 行）
- **0.4.1**：修两个只在 Mac 上暴露的测试问题（程序本身没错）：本地终端测试改用 `exit 0`（zsh 里不带参数的 exit 按上一条命令状态退出，用户 .zshrc 末尾有失败命令时会带 1 出来）；嗅探状态测试显式把 serve_ok 置 false（后台轮询线程会在 8472 有服务时把它翻成 true，Mac 上正好有 serve 在跑时断言就看机器脸色）
- **0.4.0**：终端页布局收拾干净（会话列表固定 200px，画布格子数按扣掉列表后的实际宽度算，终端文字不再被右边界切掉）+ SSH 开多窗口（每点一次连接就新增一路独立会话，正在连别的也不拦着再连一台）+ 扩展页去掉底部那句过时的“正在启动嗅探服务…”状态（嗅探连上后状态行回“就绪”）
- **0.3.0**：终端多会话（本地/SSH 同一个会话列表，可新建、切换、关闭）+ SFTP 双栏文件传输（本地/远程浏览、上传/下载、进度条、目标已存在时弹框选覆盖/跳过、断点续传）+ 已保存主机独立列表（每行 [连接][删除]，[连接] 填表后直接连）
- **0.2.0**：终端页（Phase 1）：本地终端 + SSH 终端（主机密钥确认、密码/密钥口令提问弹窗、已保存主机），终端渲染用 alacritty_terminal + Iced canvas
- **0.1.0**：新项目，版本重新从 0.1.0 起；改名 HapRDL → HapCD（命令行、仓库、数据目录、在线更新地址、文件夹改名规则一起改，老名字 `HapRDL-*` / `rust-downloader-*` 的文件夹更新时也能认出来改成 `HapCD-*`）；图形界面由 egui 换成 Iced 0.14（主下载页、Telegram 页、扩展页、设置、新建任务、速度仪表、剪贴板监听、8 主题色全部对齐）
- **0.11.6**：Telegram：桌面版 Python 程序留下的未完成队列第一次打开自动搬进来接着下
- **0.11.5**：Telegram：单个视频 4 路并行下载，断点续传按每路的块序号存
- **0.11.0**：Telegram 纯 Rust 重写（grammers MTProto），不再用 Python 桥
- **0.10.0**：Telegram 页（当时用 Python/Telethon 桥，已删除）
- **0.9.x**：界面仿迅雷重做、圆角、回收站、下载记录
- **0.8.0**：主界面照 Gopeed 2.0.0 的样子重做
- **0.7.9**：图标换成落日橙渐变 + 圆润白色 H，右竖直接流成下载箭头
- **0.7.5**：macOS 版做成真正的 `.app`（`HapCD.app`，双击打开，不弹终端）
- **0.7.4**：全改名 rdl → HapRDL（当时叫 HapRDL；数据目录 `~/.rdl` → `~/.haprdl`，首次运行自动迁移）
- **0.7.3**：在线更新
- **0.7.0**：解锁策略（Cookie 策略，默认自动轮换浏览器 + 安卓客户端兜底）
- **0.6.x**：视频页面解析、嗅探右键下载、文件名推导（Content-Disposition、魔数补后缀）、清晰度上限按短边算
- **V3**：图形界面 + 视频嗅探（`hapcd gui` / `hapcd serve` / `hapcd yt`）
- **V2.1**：HuggingFace（LFS SHA256 自动校验）
- **V2**：流媒体 HLS / DASH
- **V1.2**：限速 + 任务队列 + 分类归档

抄谁的优点，看 `ANALYSIS.md`：IDM 的动态分段思想、TDM Fast 的 64 线程探测流程和视频/HF 方向、迅雷的多源/P2P 方向（BT 已跳过）。

## 文件

- `Cargo.toml` — 依赖：tokio、reqwest、clap、iced、grammers、rfd 等
- `src/main.rs` — CLI 入口、命令分流（GUI / 命令行）
- `src/gui.rs` — 图形界面（Iced）
- `src/tasks.rs` — 图形界面用的任务引擎（任务列表、持久化、限速、嗅探轮询）
- `src/engine.rs` — 探测、分段、并发、重试、断点、校验
- `src/telegram.rs` — Telegram 引擎（grammers MTProto）
- `src/update.rs` — 在线更新检查 + 替换
- `src/yt.rs` — yt-dlp 解析、设置、数据目录
- `src/serve.rs` — 本地嗅探服务（127.0.0.1:8472）
- `src/stream.rs` — HLS / DASH 流媒体引擎
- `src/hf.rs` — HuggingFace
- `ANALYSIS.md` — 三款下载器对比 + 架构设计 + 路线
