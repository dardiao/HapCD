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

- **0.9.0**：全新 UI「深海工作台」（旧样式全去）。外壳改为活动轨（下载 ⌘1 / 终端 ⌘2 / 文件 ⌘3 / 活动 ⌘4，带进行中徽标）+ 每工具侧栏 + 工作区 + 右侧检查器（⌘I）+ 底部活动面板（⌘J）+ 状态栏（总速度火花线、下载/失败/SSH 会话计数、失败原因直显）。下载页改任务表：进度条 + 分段条 + 状态/速度合并行 + 每任务速度火花线，点一行进检查器看分段、速度曲线、来源与操作；侧栏按状态（全部/进行中/排队暂停/已完成/失败/回收站）与来源（HTTP/Telegram/视频提取）筛选计数，批量选择保留。统一活动：HTTP、Telegram、SFTP 传输同列一页/一面板，不再各看各的。Telegram 登录带融入工作区顶部（两行短字段，每字段下就地提示，登录后收成账号条），下方左频道/群列表、右视频表与队列；新增 t.me 链接直加队列（命令面板 `tg <链接>`）。⌘K 命令面板：`dl <链接>` 建下载、`ssh <主机名>` 连主机、`sftp <主机名>` 直达文件传输、`tg <链接>` 入 TG 队列，外加导航与全部暂停/继续等动作；⌘N 新建下载。主题换深海军蓝令牌（画布 #0B0F1A、青蓝强调、绿色只作下载/成功），浅色为冷白派生，强调色设置保留。引擎层（下载/Telegram/终端/SFTP）不动：任务、会话、队列与设置文件格式与 0.8.x 兼容，升级不用迁移。终端主机对象化与分屏、OSC-133 命令块在 0.9.x 后续批次。
- **0.8.17**：图标重做。学习 HapFQ 图标的粗几何语言（深海军蓝圆角底 + 蓝→青渐变粗字形），新图标为大光盘居中（圆环+盘心孔）、绿色下载箭头自上而下落入盘心、左下白色终端 `>_`；小尺寸（16–32px）下盘环与箭头仍可辨。全套资产同步更新：assets/icon.png（1600）、icon-256.png（窗口图标）；左 rail 的 logo 同步按新设计重画（canvas 手绘，和图标资产同几何）、icon.ico（16–256 多尺寸，Windows exe 内嵌）、HapCD.icns（macOS .app）、浏览器扩展 icon.png（128）。注意 Windows 图标缓存：换新版后任务栏/桌面旧图标可能残留，重启资源管理器或重新固定即可刷新。
- **0.8.16**：终端会回答光标/设备查询了，Windows 上关终端走正常路径。0.8.15 审查时定位了整场 conhost 折腾的根源：portable-pty 创建伪控制台时带了 INHERIT_CURSOR 标志，conhost 启动时会发一个光标位置查询（DSR，`ESC[6n`）并等终端回复，它攥着一把启动锁等回复，关闭路径又要这把锁；HapCD 之前把 alacritty 生成的回复（PtyWrite 事件）全丢弃了，回复永远发不出去，锁永远不放，ClosePseudoConsole 就永远等不到 conhost 退出——0.8.11 到 0.8.14 调顺序、放宽上限都治不好，根源在这儿。改法：终端状态层收集 PtyWrite 回复（光标位置、设备属性、模式报告等），GUI 每轮排空输出后立刻把回复原样发回会话输入通道，和键盘输入同一条路，本地终端和 SSH 都适用（远程程序发的查询也照样回答）；回复是给 PTY 的输入，不会渲染成可见文字。0.8.15 的强制终止 conhost 兜底保留：正常情况下关伪控制台毫秒级完成、兜底不触发，万一回复丢了仍保证收尾。新增测试：DSR/DA 查询产生正确回复并转发到会话输入。
- **0.8.15**：Windows 终端收尾保证 conhost 退出，不再留空转孤儿。0.8.14 改了关闭顺序还是不行：Windows 上 cargo test 113/115，阶段记录显示"伪控制台没关成"——ClosePseudoConsole 等了 20 秒 conhost 就是不退，关 3 个会话花了 90 秒；任务管理器里攒了约 30 个空转的 conhost 把 CPU 吃满（前几轮失败留下的孤儿）。顺序和上限都试遍了，问题在 ClosePseudoConsole 本身等不到 conhost 退出。改法：收尾保留"先关"的快路径（正常时毫秒级完成），但关伪控制台 3 秒内没完成就直接终止这个会话的 conhost 进程——conhost 一死，输出管道写端关闭，读线程立刻收到管道结束、回收子进程收尾，被堵住的 ClosePseudoConsole 也随之返回。每个会话的 conhost 在启动时就认准并攥住进程句柄（启动前后对比本进程的 conhost 子进程名单，句柄钉住进程对象，PID 被复用也误杀不了；别人的 conhost 如 Windows Terminal 的父进程不是我们，碰不到），收尾返回前确认 conhost 已退出才算完。阶段记录新增三项（conhost 是否认准、是否强制终止、是否确认退出），再失败能直接看出卡在哪一步。
- **0.8.14**：修 Windows 上终端关不干净的毛病（0.8.13 放宽等待上限没解决，这次改的是关闭顺序）。0.8.13 在 Windows 上跑 cargo test，四个终端测试都超过 60 秒、close_all 还是失败——说明不是关得慢，是真卡住了：读输出的线程一直等不到管道结束。根源在收尾顺序：0.8.12 起收尾先等写线程结束、把输入管道关掉，再关伪控制台（ClosePseudoConsole）；输入管道先关，conhost 就进了一个关不掉的状态，ClosePseudoConsole 等不到它退出，输出管道不关，读线程就一直卡在读上。0.8.9 那个能关的版本顺序正相反：杀子进程后立刻关伪控制台，当时读线程还在读输出、输入管道还开着，conhost 能正常排空退出。改法：收尾恢复"先关"顺序——杀子进程→立刻触发关伪控制台（读线程同时继续读、输入管道保持打开，收尾流程攥着一个输入发送端克隆保证这点）→等读线程结束（conhost 退了、管道关了、子进程回收、Exited 已发）→再关输入、等写/控制线程结束；所有等待仍带上限兜底防真卡死，关标签、退程序仍当场把 conhost 关干净才返回。另加了收尾阶段记录：同步性测试失败时能分清是"伪控制台没关成"还是"关成了但读线程没收尾"，不再只有一个笼统的"通道还开着"。
- **0.8.13**：终端收尾在 Windows 上等到真正收完才返回。0.8.12 的等待上限设得太紧：Windows 上关伪控制台要等 conhost 进程退出，机器忙的时候这一步能花好几秒，读输出的线程要等 conhost 退了、管道关了才结束，结果收尾先到上限返回了，读线程还在收尾，同步性测试 `close_all...` 就报了失败（114/115，卡死的两个测试已恢复）。改法：把收尾各步的等待上限放宽（控制/写线程 5 秒、等关伪控制台完成 20 秒、读线程 20 秒），顺序仍是杀子进程→关输入→关伪控制台（读线程同时继续读输出）→等读线程结束；上限只是兜底防真卡死，正常情况下关标签、退程序仍然当场把 conhost 关干净、子进程回收完才返回，不挂住也不留孤儿。
- **0.8.12**：修 Windows 上关终端会挂住的毛病（0.8.11 引入）。0.8.11 把收尾改同步后，cargo test 里关会话的测试直接卡死超过 60 秒：关伪控制台（ClosePseudoConsole）要等 conhost 退出，conhost 要等它的输出管道被读完，而当时负责读的线程已经停了，双方互等；再加上控制线程的 join 没设上限，就成了无限等待。改法：收尾的每一步等待都加了上限（控制线程 2 秒、写线程 2 秒、关伪控制台 5 秒、读线程 5 秒），并且顺序改成先杀子进程、等控制和写线程结束把输入管道关掉、再由会话启动时就预备好的收尾线程关伪控制台——关的时候读线程还在旁边继续读输出，conhost 能正常排空退出，关伪控制台几毫秒就完成，上限只是兜底；读线程不再自己关伪控制台，控制线程收到 Close 也只杀子进程就退出，关伪控制台统一由收尾流程带上限地做。正常路径下关标签、退程序仍然当场把 conhost 关干净、子进程回收完才返回，0.8.11 修的 conhost 孤儿问题不回潮。新增回归测试：连关三个活会话，断言总耗时在上限内返回。
- **0.8.11**：修 Windows 上终端会话关掉后 conhost 进程漏着空转的毛病，并给窗口补上 logo 图标。conhost 那个：跑完 cargo test 或用完 HapCD 后，任务管理器里攒了一堆"控制台窗口主机"（conhost.exe）每个吃 5% 左右 CPU 空转，cmd 窗口和 HapCD 都关了还在。根源是本地终端的收尾是异步的——关会话靠工作线程自己察觉通道关闭、退出、放掉伪控制台主句柄，进程一旦退出（测试跑完、程序退出）线程被直接杀掉，收尾做到一半就没了，伪控制台没关，conhost 就被孤儿化、拿着一个没主人的伪控制台死等空转。改法：收尾改成同步且只跑一次——会话句柄被 drop 时（关标签、关程序、测试结束都走这条）先断开输入/控制通道，再在当前线程里依次杀子进程、关伪控制台（Windows 上即 ClosePseudoConsole，conhost 随之退出）、等读/写/控制三个线程全部结束才返回；子进程自己退出或读出错时读线程也同步关伪控制台并回收子进程；自动更新重启走 process::exit 前先把所有会话同步关完。关伪控制台走 take-once，几条退出路径谁先到谁关、只关一次，不会重复关也不会漏关。图标那个：window_settings 一直没设窗口图标，Windows 标题栏左上角显示默认图标、任务栏按钮也拿不到 logo（还停在旧落日橙 H）；现在窗口设置带上 assets/icon-256.png 解码的图标（Iced 开 image feature，解码失败回退无图标不挡启动），build.rs 再加 rerun-if-changed=assets/icon.ico，图标文件一变 exe 内嵌图标就跟着重嵌。macOS 不受影响（Dock 图标仍走 .app 的 icns）。新增回归测试：不发 Close 直接 drop 会话管理器，断言 drop 返回时子进程已被回收、Exited 已发出（收尾同步完成的证据），以及窗口设置确实带图标。
- **0.8.10**：修终端页关标签后底部状态文字停在旧话上的老毛病（和 0.8.9 修的 Windows 会话生命周期是两回事，这次是纯界面文字，各平台都有）：点 × 关掉唯一一个终端标签后，状态行还写着“本地终端运行中”，可已经没有终端在运行了。根源是关会话的路径只删会话、不碰状态行，而 × 关的时候会话连同事件接收端被立刻移出列表，工作线程的 Exited 永远不会被 drain 到这个会话，状态行就停在关之前的文字上。改法：关会话时先记下关掉的是不是 SSH，删完按剩下的当前会话重写状态行——还有会话就反映它（运行中写“本地终端运行中”/“SSH 已连接”、还在连接写“正在连接…”、已退出写“本地终端已退出（退出码 c）”/“SSH 会话已结束”、报错写它自己的错误信息），一个不剩就写“已关闭终端”（关的是 SSH 则写“已断开 SSH 连接。”）。状态行从此在任何关法之后都说真话。措辞判断抽成纯函数并单测，另有真 PTY 的端到端测试覆盖关唯一会话、关两个之一、关唯一 SSH 三种情况。
- **0.8.9**：修 Windows 上关闭本地终端标签后会话不报退出的 bug（Windows 首编测试发现：关标签杀了 cmd.exe，但读输出的线程永远卡住，会话不发 Exited，读线程和 conhost 都漏着不退出）：根源是读、写两个线程各攥着一份 PTY 主句柄的 Arc 不放，关会话时主句柄放不掉，Windows 的伪控制台（ConPTY）关不掉，输出管道就没有 EOF，读线程醒不过来。改法：读、写线程拿到自己的 reader/writer 后立刻放掉主句柄的 Arc，只留控制线程攥着；关会话时控制线程杀掉子进程并退出，最后一份 Arc 放掉，主句柄随之关闭伪控制台，读线程拿到 EOF 正常报 Exited、线程干净退出。macOS/Linux 行为不变（那边 EOF 本来就来自子进程退出关掉从端）。另外 Windows 构建从此不用装 NASM：仓库加了 `.cargo/config.toml`，给构建脚本设 `AWS_LC_SYS_PREBUILT_NASM=1`，aws-lc-sys 在 Windows x86_64 且 PATH 里没有 NASM 时改用它 crate 自带的预编译 NASM 对象（装了 NASM 仍优先用真 NASM）；macOS/Linux 完全不受影响。起因是 Windows 首编时 aws-lc-sys 因找不到 NASM 直接 panic，装 NASM 又要跟 PATH 较劲，索性让仓库自己带上这个设置。
- **0.8.8**：Windows 与扩展图标跟上定版 logo（转到 Windows 开发时发现：`assets/icon.ico`、`assets/icon.png`、`assets/icon-256.png` 和扩展 `extension/icon.png` 还停在 0.8.2 之前的落日橙 H 图，macOS 的 `assets/HapCD.icns` 换了几版它们一直没跟）：四个文件全部从 0.8.6 定版源图重做——黑底圆角方块、青 `>`、绿箭头、右下白横线，圆角透明；`icon.ico` 含 16/32/48/64/128/256 六个 PNG 尺寸，exe 任务栏、资源管理器和发布包里的图标从此和 Mac 一致。功能与界面代码不动。
- **0.8.7**：dock 底色去除，继承主窗口底色（用户指出 dock 那块浅灰方框和主窗口割裂）：左侧边栏外层容器不再用 rounded_box（它会画 background.weak 的底色块），改成透明容器，dock 区域直接透出窗口底色；logo 自身的黑底、青 `>`、绿箭头、白横线和当前页按钮的蓝底都不变。
- **0.8.6**：dock 顶部 logo 右下角加一根短白横线（用户选定 v3h 4 号，终端光标 `_`，更像终端符号）：canvas 手绘按源图实测位置画（x 970~1141、y 中心 1280，1600px 换算），纯白；源图线粗 15px 在 40px 下只有 0.375px、看不清，画成 1.0px 才可见；y 中心还往下挪了 0.5px（19.2→19.5 格），让 1px 白线正好落在一个像素行正中心，否则会跨两行渲成灰色；位置和长度不变；应用图标 `assets/HapCD.icns` 从同一张源图重做（7 个尺寸，圆角透明）；青 `>`、绿箭头、黑底都不变。
- **0.8.5**：设置入口从 dock 搬到下载页（用户指出设置是专门针对下载的）：dock 里只剩 logo + 4 个导航 + 主题切换，齿轮按钮放到下载页第一行“新建任务”右边，点开同一个设置弹窗（4 个标签页不动），悬浮提示仍是白底黑字统一样式；下载速度读数没丢——它只在有任务下载中时才显示（0 个任务时本来就不显示），这次在 Xvfb 里用真实下载验过。
- **0.8.4**：dock 顶部 logo 补回黑色底（0.8.3 换 logo 时漏画了底，用户指出“底色黑色去哪了”）：canvas 手绘先填接近黑的圆角方块底（源图实测 #1A191E，圆角与 .icns 遮罩一致，边长的 302/1600，40px 下约 7.6px），再画细亮青 `>` 描边和粗实心绿下箭头，`>` 和箭头的几何、颜色不变；应用图标 `assets/HapCD.icns` 本来就有黑底圆角方块、透明四角，核过 7 个尺寸都不用重做。
- **0.8.3**：换 logo（用户选定 v3g chevron-cyan 版）：应用图标 `assets/HapCD.icns` 从新源图重做（7 个尺寸，圆角透明）；dock 顶部 canvas 手绘也跟着换——细亮青 `>` 描边、里面居中嵌粗实心绿下箭头，无底无文字。
- **0.8.2**：换 logo（用户选定 v3c-opt1 白箭头版）：应用图标 `assets/HapCD.icns` 从新源图重做（7 个尺寸，圆角透明）；dock 顶部 canvas 手绘也跟着换——绿色 `>` 流进 S 形曲线、末端白色三角箭头，无底无文字。
- **0.8.1**：全程序悬浮提示统一成 Warp 的样式（只改提示样子，功能不动）：所有鼠标悬停弹出的说明都用同一个样式——白底黑字，浅色深色主题都一样；Telegram 列表里截断标题的悬浮全文提示也从原来的 bordered_box 换成这个白底黑字样式；之前没有悬浮说明的交互按钮/图标都补上了简短说明。
- **0.8.0**：标题栏标签页 + 四页视觉统一（0.7.3 已发，0.8.0 取代它）：窗口级 36px 标题栏横跨整个窗口（spike 验证过的机制：decorations 保持 true 原生窗口，macOS 再加 PlatformSpecific 三行透明标题栏设置，真红绿灯 + 原生圆角都在；Linux/Windows 不受影响）；终端页的会话标签栏从终端页顶部搬进标题栏（收起边栏按钮 + 会话标签横向滚动 + ＋新建 + 右端断开/文件传输，逻辑不动，标签文字 button + × 独立 button 的结构不变，× 不会被拖动区吃掉），其他页标题栏显示页面名（下载 / Telegram / 扩展）；macOS 行首留 88px 避开红绿灯，空白区按下拖窗口、双击最大化/还原；画布高度公式从“窗口高 − 104”变成“窗口高 − 96”（终端页内不再扣标签栏与内容的 8px 间距），1024×768 画布 704×672、1600×900 是 1280×804，行数不变仍是 39 / 47 行（展开 90×39、1600×900 是 164×47，收起 118×39 / 192×47）；四页视觉统一到一套小样式（外层 padding 16、主列间距 10、行内间距 8、卡片内边距 12、页面标题 20、卡片标题 14），只改样子，下载/Telegram/SSH/SFTP/队列/设置逻辑全没动。
- **0.7.3**：Telegram 视频列表改成网格表 + 标题单行（0.7.2 未推 tag，0.7.3 取代它）：标题/说明列每行只显示一行，超出列宽的截断加 "…"，鼠标悬停弹出全文（tooltip 在行上方，移开即消失）；标题里的换行先折成空格，免得把行撑成多行；标题字号统一成 12px，和表头/日期/大小/消息 id 一致。列表每行每列加 1px 框线（底色网格法：外层和行容器底色是线色，单元格底色是表底色，1px 间距透出线；iced::Border 只有统一宽度画不出单边框，所以不用 border）；线色取卡片底色再压暗/提亮 0.10，浅色主题下比底色深一点、深色主题下比底色浅一点，刚好能看出来。没选群 / 正在拉列表时不画空表，只显示一句状态。Telegram 下载仍是一个一个顺序下，登录、队列、断点续传逻辑没动。
- **0.7.2**：dock 布局再修两点（0.7.1 未推 tag，0.7.2 取代它）：exec 标志置顶（不在居中列里了，固定在 dock 最顶部，上边距约 10px，像 0.6.0 的 H 标志在顶部那样；画法不变，黑底绿三角绿箭头）；下面 6 个图标（4 个导航 + 主题 + 设置）一列竖列、垂直居中在 logo 下方的剩余空间里，并且水平居中——根因是 0.7.1 里按钮左对齐：Button 把内容放左上角，图标贴着 dock 左边、右边空约 20px；修法是每个图标先包进满宽 + 水平居中的 container 再放进按钮，整列占满 dock 内容区宽度，图标字形中心落在 dock 中线上。主题三态、设置齿轮、导航高亮和悬停提示都不变。
- **0.7.1**：回原生标题栏（撤销 0.7.0 的无边框改版：`run_gui()` 去掉 `.decorations(false)`，删掉 36px 自定义标题栏及红绿灯/窗口按钮/拖动区代码，macOS 真红绿灯 + 圆角回来）；标签栏另起一行（终端页顶部恢复 0.6.0 的标签栏行：收起边栏按钮 → 会话 tab 横向滚动 + ＋新建，右端“断开”+“文件传输”；画布高度公式回到“窗口高 − 104”，1024×768 画布 704×664、1600×900 是 1280×796，行数不变仍是 39 / 47 行）；dock 图标居中竖列（exec 标志 + 4 个导航图标 + 主题按钮 + 设置按钮一列竖列、垂直居中，不再是“上面一坨、下面两个、中间一大片空”）；exec 图标替换蚂蚁（用户纠正：不要 "exec" 文字，黑底绿三角绿箭头——接近黑的圆角方块底 + 绿色 `>` 在左上 + 绿色粗下箭头在右下，无文字；dock 顶部 canvas 手绘，`src/icons.rs` 的 `exec_logo_segments()`，`>` 六边形 + 箭头七边形，坐标按源图实测换算；应用图标 `assets/HapCD.icns` 也从同一张源图重做，7 个尺寸；蚂蚁代码全删，`ant_segments`/`AntProgram`/`ant_phase`/`FilledEllipse` 都不在了）。
- **0.7.0**：标题栏改版（终端页会话标签栏搬进窗口标题栏，照 Navop Shell）：窗口改无边框（`.decorations(false)`），最顶上一行 36px 自定义标题栏横跨整个窗口宽度，下面才是原来的 dock + 内容区；终端页时标题栏从左到右是红绿灯（macOS，12px 圆，红 #FF5F57 / 黄 #FEBC2E / 绿 #28C840，悬停圆里显 × / − / +）+ 收起边栏按钮 + 会话 tab 横向滚动（名字 + 状态 + ×，选中高亮，点切换，id "term-tab-bar" 保留，新会话滚到最右）+ ＋ 新建，右端是“断开”（仅活动 SSH 会话）+ “文件传输”，Windows 上右端再放 — ▢ × 三个方形窗口按钮；非终端页时红绿灯后面放页面名（下载 / Telegram / 扩展）；标题栏空白处点住拖窗口、双击切换最大化/还原。画布高度公式从“窗口高 − 104”变成“窗口高 − 96”（tab_bar 和 content 之间的 8px 间距没了），1024×768 画布高 664→672、1600×900 是 796→804；注意行数没变——只多了 8px，不够跨过一个 16.9px 的行高，仍是 39 / 47 行（展开 90×39、1600×900 是 164×47，收起 118×39 / 192×47）。另注意 iced 0.14 没有 `window::Id::PRIMARY`，窗口操作走 `window::latest().and_then(op)` 取主窗口 id 再发。金钢蚂蚁 logo：dock 顶部 H + 版本号换成会动的钢蚂蚁（canvas 手绘，`src/icons.rs` 的 `ant_segments(phase)`，三节身体 + 六条腿 + 触角 + 橙眼睛，三足步态，phase 每 300ms Tick 推进 0.4，约 4.7 秒一个周期），应用图标 `assets/HapCD.icns` 也换成蚂蚁（视频最佳帧，7 个尺寸）。
- **0.6.3**：修测试抖动（Mac 上 `cargo test` 挂 1 个）：`host_sidebar_shortcut_message_toggles_only_on_terminal_page` 断言第一下 Cmd+B 收起边栏，但没拿 HOME 锁、没用临时 HOME，`App::new()` 直接读了用户真实 `~/.hapcd/settings.json`——里面存着之前收起过的 `collapsed=true`，第一下反而变成展开，断言挂掉。这是 0.6.1 同一类 bug 漏掉的一个（那次修了 term_area_size 和 host_sidebar_toggle，漏了快捷键这个）；修法一样：拿 `lock_test_home()` + 全新临时 HOME。用 `collapsed=true` 的设置文件复现过用户环境，修完通过；另审计了其余 4 个没拿锁但调 `App::new()` 的测试（term_new_local、collapsed 画布、两个 SFTP），它们都不依赖设置默认值（有的显式把 collapsed 设好、有的注释写明不碰 HOME），不用动。
- **0.6.2**：dock 底部改版 + 速度读数搬家（HapDNS 图标系统扩到 14 个）：去掉 dock 底部的速度仪表（`Gauge` 结构体及 Tick 更新代码一并删掉），总速度改在下载页底部状态行用文字显示（下载进行中时 `↓ 1.2 MB/s · 下载中 3 个`，没下载时只显示原来的状态文本）；主题切换改成图标 + 三态循环（浅色=太阳，深色=月亮，跟随系统=半边实心圆，点一下 light → dark → follow → light，tooltip 按当前状态换文案）；设置按钮改成齿轮图标。新增图标：Sun（太阳，移植 SunIcon）、Moon（月亮，移植 MoonIcon，两条圆弧拼的月牙）、System（跟随系统，移植 SystemIcon，描边圆 + 右半边实心圆，新增 `FilledArc` 填充图元）、Settings（齿轮，新画，中心小圆 + 轮体圆环 + 外圈 8 个径向短齿；只画中心圆 + 短齿会和太阳撞脸，轮体圆环是齿轮一眼认出的关键）
- **0.6.1**：修测试抖动（Mac 上 `cargo test` 挂 4 个）：根因是 telegram.rs 有个改 HOME 的测试没拿共享锁，Mac 多核并行一跑就踩到 gui.rs 那些改 HOME 的测试——hosts.json 写到一个临时目录、读到另一个目录报 NotFound；第一个挂掉的测试还毒化了锁，连累另外三个报 PoisonError。修法：锁挪到 `src/yt.rs` 共享（`lock_test_home()`，中毒时恢复），telegram 的测试也拿同一把锁；另外两个依赖设置默认值（默认展开态）的画布测试也拿锁 + 用全新临时 HOME
- **0.6.0**：图标轨 + 主机边栏收起（HapDNS 风格手绘图标，`src/icons.rs`，小 canvas 手绘，零新增依赖）：主侧栏 230px 文字栏改成固定 60px 图标轨（永不收起、不变化；H 标记 + 下载/Telegram/扩展/终端图标按钮，悬停出名字，当前页高亮；底部小速度仪表 + 主题切换 + 设置）+ 终端页主机边栏可收放（220px，标签栏最左的收起按钮 + Cmd+B/Ctrl+B 切换，收起状态存进 settings.json 的 `term_host_sidebar_collapsed`，下次打开还保持；收起按钮在顶栏不在边栏里，收起后还能叫回来）+ 终端页关键按钮也用图标（标签栏 ＋、文件传输、主机行 ×、搜索框放大镜、新建主机图标 + 短文字）；画布格子数按新布局重算：展开态 1024×768 → 90 列 × 39 行、1600×900 → 164 列 × 47 行，收起态 1024×768 → 118 列 × 39 行、1600×900 → 192 列 × 47 行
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
