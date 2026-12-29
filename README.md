# HapCD

**当前最新版：v1.0.47**

HapCD 是一个用 Rust 写的桌面工具，把日常下载和终端工作收进同一个程序：多线程下载、视频页面解析、浏览器嗅探、Telegram 下载、本地/SSH 终端、SFTP 文件传输、笔记和加密钥匙串。图形界面与命令行共用同一套引擎和数据目录。

下载与终端两条主线完整闭环——任务能建、能停、能续、能验；嗅探只在明确点击时下载；SSH 从连接、认证到 shell 打开全程有阶段提示和超时；程序单实例运行，不会多开互相抢数据。支持 macOS（Apple Silicon）与 Windows（x64）正式发布包（`.dmg` / Inno Setup `setup.exe`，另有便携 zip），Linux 可从源码构建；数据全部在 `~/.hapcd`，覆盖升级不动数据；状态栏版本号可点击查看 GitHub Release、有新版时变绿提示（不自动下载安装）。

## 功能

### 下载

- **HTTP/HTTPS 多线程分段**：Range 切段并行（默认 16 线程、上限 64），服务器不支持 Range 时自动单线程；`.part` 预分配 + 断点文件，中断后重跑同一任务续传；下完校验大小才改成最终文件名。
- **任务队列**：新建、暂停、继续、取消、重试、删除、回收站、批量选择；操作收在每行「操作⌄」下拉菜单里；同一视频/链接按规范化键去重，重复点击只定位已有任务；完成必须有真实文件（存在且大于 0 字节），不会出现「完成 0 B」。
- **限速**：令牌桶全局限速，支持 `--limit 2M` 这类写法。
- **流媒体**：HLS / DASH 公开无 DRM 的 VOD，AES-128 解密，ffmpeg 合并音视频。直播、DRM、fMP4 HLS 会明确报错，不出坏文件。
- **HuggingFace**：列文件、单文件与批量下载，LFS SHA256 下完自动校验。
- **yt-dlp 页面解析**：YouTube、B 站等站点页面链接走 yt-dlp，清晰度上限默认 1080p（按短边），进度实时进任务条；站点解锁方式（浏览器 Cookie）在设置里选自动/指定浏览器/不使用（Edge 优先），鉴权拦截停下说明原因、不整链重跑；HLS 清单失效时自动回退直链档。
- BT / 磁力不做（已决定跳过）。

### 浏览器扩展（嗅探，不自动下载）

扩展监视网页加载的媒体链接（`.m3u8` / `.mpd` / `.mp4` 等）和 YouTube 视频页面，**只记候选，绝不自动下载**。建任务只有三条明确路径：

1. 复制链接到 HapCD 里新建下载；
2. 在视频页面点「使用 HapCD 下载」按钮，或点扩展 popup 里的下载；
3. 右键链接 →「用 HapCD 下载这个链接」。

候选只经扩展 popup 或页面按钮明确点击才建任务。嗅探服务只绑 `127.0.0.1:8472`，且校验请求来源：普通网页不能借它建任务，只有浏览器扩展和本机程序能上报。安装方法见 [extension/README.md](extension/README.md)。

### Telegram

原生 MTProto 客户端（grammers）：验证码/两步密码登录、群与频道列表、视频列表（排序/搜索/多选）、下载队列。单个视频 8 路并行独立连接、断点续传、原文件名保存、同一视频不重复下载；Telegram 任务串行排队，一次下一个。可填 SOCKS5 代理（例如本机代理的 `socks5://127.0.0.1:<端口>`）。

### 终端、SSH 与 SFTP

- **本地终端**：多会话标签、回滚、查找、撰写窗格、命令历史面板、关键字高亮（规则可拖拽排序）、行号与时间戳边栏、录制（asciinema cast）、右键菜单（悬浮才出胶囊样式）；左轨顺序终端/笔记/钥匙串/下载/活动（⌘1–5/^1–5），右边缘图标列为 SFTP/文件面板/历史/撰写/录制。
- **SSH**：自研层直接建在上游 russh 上。连接各阶段（TCP、握手、认证、打开通道、PTY、shell）逐行显示并带硬超时，失败给出具体原因可重试；无显式凭据时按 OpenSSH 习惯依次试 ssh-agent、`~/.ssh` 默认密钥，最后弹密码窗；主机密钥未知/变更必须确认，变更绝不静默接受。
- **SFTP**：面板内可直接填主机/用户/端口/凭据连接（或点已保存主机一键连，新开 SSH 标签、连上自动打开；本地终端里敲 `ssh` 是外部进程绑不上），双栏文件传输（断点续传、冲突提问、服务器间复制）、右侧文件面板（本地/远程浏览、目录跟随）、远程文件编辑（内置或外部编辑器，保存原子发布、上传前查远程变更）。
- **钥匙串**：主密码 Argon2id 派生 + XChaCha20-Poly1305 加密的凭据库，存用户名/密码、SSH 密钥（可生成 Ed25519/ECDSA/RSA）、自动登录应答；忘记主密码无法恢复。
- **笔记**：`~/.hapcd/notes/` 下一篇一个 Markdown 文件，照 WPS 云文档：默认渲染面（标题大字、表格渲染、任务可勾、代码卡片、图片真渲染、粗斜/高亮/链接富文本），点任意段在渲染面原地编辑（不进源码，工具栏作用于段选区；源码面工具栏置灰只留查找）；源码面行号槽+全文编辑（左键拖选跨段/选全文、⌘A/^A 全选、Markdown 高亮），左下角切换渲染/源码；左侧目录点击跳转，字数按钮弹字数/字符数（计与不计空格）统计，右侧效率指南（功能/操作/Markdown 语法），专注模式非当前段变淡，笔记主题跟随/纸白/护眼/深空；图标工具栏+⊕插入下拉、查找/替换双页签（替换下一个/全部替换）、自动保存恒开。注：渲染面段内可选字编辑，跨段全文拖选在源码面。

## 安装

到 GitHub Release 下载最新版：

- **macOS（Apple Silicon）**：`HapCD-<版本>-macos-aarch64.dmg`，打开后把 `HapCD.app` 拖进「应用程序」。没有 Apple 开发者证书签名/公证，首次打开若提示无法验证开发者，右键点 HapCD.app → 打开，确认一次即可。
- **Windows（x64）**：`HapCD-<版本>-windows-x86_64-setup.exe` 双击安装。每用户安装到 `%LOCALAPPDATA%\Programs\HapCD`，不需要管理员权限，带开始菜单快捷方式和卸载程序，支持静默安装（`/VERYSILENT`）。没有代码签名证书，SmartScreen 提示时点「更多信息 → 仍要运行」。
- **便携版**：两个平台都有 zip（`...-macos-aarch64.zip` / `...-windows-x86_64.zip`），解压即用，内含浏览器扩展文件夹。

视频解析与流媒体合并需要系统装有 `yt-dlp` 与 `ffmpeg`（在 PATH 里即可）。

## 使用

不带参数打开图形界面：

```bash
hapcd            # 等同 hapcd gui
```

命令行常用法：

```bash
# 直接下载（-t 线程数，--limit 限速，-o 输出名）
hapcd https://example.com/file.zip -t 16
hapcd https://example.com/big.iso --limit 2M

# 任务队列
hapcd add https://example.com/a.zip
hapcd list
hapcd start --dest-dir ~/Downloads
hapcd remove <id>   # 只删任务，不删文件
hapcd clear         # 清空队列，不删文件

# 流媒体 / HuggingFace / 视频页面
hapcd stream https://example.com/x.m3u8 -o out.mp4 --quality 720
hapcd hf list Qwen/Qwen2.5-0.5B
hapcd hf get <仓库> <文件>
hapcd yt https://www.youtube.com/watch?v=aqz-KE-bpKQ

# 嗅探服务（浏览器扩展用；GUI 里也能启动）
hapcd serve
```

暂停就是 Ctrl+C 或界面里点暂停：`.part` 与断点都在，下次继续从断点续传。

## 数据目录

所有数据都在 `~/.hapcd/`：

- `settings.json` — 设置
- `tasks.json` / `gui_tasks.json` — 命令行队列 / 界面任务列表
- `tg.session` / `tg_config.json` / `tg_queue.json` — Telegram 会话、配置与队列
- `keychain.vault` — 加密钥匙串（0600 权限）
- `notes/` — 笔记；`command_history.json` — 历史命令；`logs/`、`recordings/` — 终端日志与录制
- `hapcd.lock` — 单实例锁

备份或迁移就是拷走整个 `~/.hapcd`；删除它等于恢复出厂（钥匙串与 Telegram 登录一并消失）。

## 从源码构建

```bash
git clone https://github.com/dardiao/HapCD.git
cd HapCD
cargo test
cargo build --release
./target/release/hapcd --version   # hapcd 1.0.24
```

需要较新的 stable Rust。macOS 构建用系统终端（arm64），链接报错时装 Xcode 命令行工具（`xcode-select --install`）；Windows 用原生 MSVC 工具链，CI 以静态链接 VC++ 运行库方式打包，目标机器无需另装运行库。

## 许可与边界

HapCD 本体（自有代码，含浏览器扩展与图标）为 [MIT 许可](LICENSE)，Copyright (c) 2026 Hap Series Inc.。终端与 SSH/SFTP 的设计参考过 Navop、ShellRS 等同类软件的行为与信息架构，代码为全新自写，未复制或改编其源码。

第三方组件保留各自许可，不在本体的 MIT 授权范围内：Rust 依赖均为宽松许可（MIT / Apache-2.0 / BSD / Zlib / ISC / Unicode 等，双许可的取宽松项），SSH/SFTP 协议层建在上游 russh / russh-sftp 之上；内嵌字体 Symbols Nerd Font Mono 与 Noto Sans SC（子集）为 SIL Open Font License 1.1，许可文本见 `assets/fonts/LICENSE-NerdFonts.txt`，随包分发时保留。视频解析调用系统安装的 yt-dlp / ffmpeg（不随包分发），其许可归各自项目。

下载内容请遵守目标站点的服务条款与当地法律。
