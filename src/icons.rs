//! 图标系统（HapCD 0.6.0，图标子任务）。
//!
//! # 来源
//! 风格与大部分路径移植自 HapDNS `web/src/components/icons.tsx`
//!（私有仓库 `dardiao/dns-console`）：24 网格、1.6 线宽、圆头圆角、
//! `currentColor` 描边，默认 16px、卡片里 20px。本模块把同一风格搬到
//! iced canvas 上：24 网格坐标 → 像素坐标，线宽按 `size / 24` 等比缩放。
//!
//! # 渲染方式：小 canvas 手绘（不用 `iced::widget::svg`）
//! 决定理由：
//! - `Cargo.toml` 里 iced 0.14 只开了 `tokio` + `canvas` 两个 feature，
//!   `svg` feature 没开；开它要拉 `resvg` + `usvg` + `fontdb` 等一整棵
//!   依赖树（`resvg` 目前不在 `Cargo.lock` 里），只为 14 个 16–20px 的
//!   细线图标不值。
//! - `canvas` feature 已开，本模块的图标绘制已经在用 `canvas::Program`，
//!   同一套 API、零新增依赖、零 `Cargo.toml` 改动。
//! - HapRDL 的 `draw_glyph`（`~/workspace/haprdl/src/gui.rs`，egui 线条
//!   绘制）已经验证过同一套 24 网格线条画法在 16px 下清晰可读，本模块
//!   的几何定义直接沿用它的换算方式（圆弧采样成折线、圆角用折线点近似）。
//! - 颜色不写死：`draw` 里取 `theme.palette().text`，浅色/深色主题自动
//!   跟随主题文字色；需要强调色时用 [`icon_colored`] 显式传颜色。
//!
//! # 路径来源（逐个图标）
//! - 直接移植 HapDNS 原路径：`Close`（CloseIcon）、`Search`（SearchIcon）、
//!   `FileTransfer`（FolderIcon，1.5px 圆角按 `draw_glyph` 的折线点近似）、
//!   `Sun`（SunIcon：中心圆 + 8 条短射线）、`Moon`（MoonIcon：两条圆弧拼
//!   的月牙，SVG 弧转圆心角）、`System`（SystemIcon：描边圆 + 右半边实心圆）。
//! - HapDNS 原路径 + 新画部件：`Download`（ArrowDownIcon 的箭头原样 +
//!   `draw_glyph` 的托盘横线）。
//! - 按同一风格新画：`Telegram`（纸飞机，Lucide `send` 式轮廓）、
//!   `Extension`（拼图：顶部凸块 + 右侧凹口）、`Terminal`（`>_` 提示符）、
//!   `Plus`（两根相交直线，画法对照 `draw_glyph` 的 `"plus"`）、
//!   `SidebarCollapse`（ShellS 顶栏式的两个长方形）、`NewHost`（带 `+` 的
//!   显示器：屏幕 + 底座 + 屏内加号）、`Settings`（齿轮：8 齿梯形齿形轮廓 + 中心轴孔 + 盘心点；
//!   HapDNS 的 icons.tsx 里没有齿轮，0.10.5 重画去太阳感）。
//!
//! # 给 UI 子任务的用法
//! ```ignore
//! use crate::icons::{icon, Icon};
//!
//! // 顶栏按钮里放一个 16px 图标（颜色自动跟主题文字色）：
//! button(icon(Icon::Download, 16.0))
//! // 卡片里放一个 20px 图标：
//! icon(Icon::Telegram, 20.0)
//! ```

//! # HapCD 图标规范「光盘细线系」（0.9.8，用户：「学习我们自己的项目
//! HapDNS，建立一套有自己特色的图标系」）
//! - 骨架学 HapDNS：24 网格、1.6 线宽、圆头圆角、单色随主题文字色；
//!   光学盒 3..21（主体落在 18 格内，射线/箭头可到 2.6..21.4）。
//! - HapCD 特色母题（克制，只在品牌与关键图标出现）：光盘弧（Download
//!   托盘改成盘底弧线）、盘心点（Activity 峰值点）、终端下划线、
//!   下载箭头绿——与 V2 光盘 logo 的深海蓝/蓝青渐变/绿箭头/>_ 呼应。
//! - 颜色：主体单色随主题；强调图元（accent_segments）用品牌青
//!   #0891B2（浅）/#22D3EE（深），Download 箭头用 logo 绿 #22C55E；
//!   显式 icon_colored 时整图同色（选中态等）。禁止第三种颜色、禁止
//!   填充面（盘心点/System 半圆除外）。
//! - 尺寸档：12（标签×）/14–16（按钮）/18–20（rail/卡片）；线宽等比。
//! - 命名：语义名（动作/对象），不用形状名；新图标先查 HapDNS
//!   icons.tsx 有无原路径，有则移植、无则按本规范新画并注明。
//!
use iced::widget::canvas::{self, Cache, Canvas, Geometry, LineCap, LineJoin, Path, Stroke};
use iced::{border, mouse, Color, Element, Length, Point, Rectangle, Renderer, Size, Theme};

/// 24 网格的边长（HapDNS `icons.tsx` 的 `viewBox="0 0 24 24"`）。
pub const GRID_SIZE: f32 = 24.0;

/// HapDNS 风格的描边线宽（24 网格下的 1.6，见 `icons.tsx` 的 `LineIcon`）。
pub const STROKE_WIDTH: f32 = 1.6;

/// 图标枚举。只收真正用到的 14 个，不全搬 HapDNS 那几十个。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    /// 下载：向下箭头 + 托盘。
    Download,
    /// Telegram / 发送：纸飞机。
    Telegram,
    /// 扩展：拼图块。
    Extension,
    /// 终端：`>_` 提示符。
    Terminal,
    /// 加号。
    Plus,
    /// 搜索：放大镜。
    Search,
    /// 关闭：×。
    Close,
    /// 文件传输：文件夹。
    FileTransfer,
    /// 侧栏收起：两个长方形（ShellS 顶栏那个）。
    SidebarCollapse,
    /// 新建主机：带 `+` 的显示器。
    NewHost,
    /// 太阳（浅色主题）：中心圆 + 8 条短射线（移植 HapDNS SunIcon）。
    Sun,
    /// 月亮（深色主题）：两条圆弧拼的月牙（移植 HapDNS MoonIcon）。
    Moon,
    /// 跟随系统：描边圆 + 右半边实心圆（移植 HapDNS SystemIcon）。
    System,
    /// 设置：齿轮，8 齿齿形轮廓 + 中心轴孔 + 盘心点（0.10.5 重画）。
    Settings,
    /// 活动：脉搏折线（0.9.0 新 UI 活动轨用）。
    Activity,
    /// 暂停：两竖线（HapDNS PauseIcon）。
    Pause,
    /// 继续/播放：三角（HapDNS PlayIcon）。
    Play,
    /// 删除：垃圾桶（HapDNS TrashIcon）。
    Trash,
    /// 刷新：双弧箭头（HapDNS RefreshIcon）。
    Refresh,
    /// 完成/已登录：对勾（HapDNS CheckIcon）。
    Check,
    /// 展开：下箭头（HapDNS ChevronDownIcon）。
    ChevronDown,
    /// 折叠：右箭头（ChevronDown 旋转 90°，设置分组折叠态）。
    ChevronRight,
    /// 升序：上箭头（ChevronDown 旋转 180°，排序表头）。
    ChevronUp,
    /// 上传：上箭头入盘弧（ArrowUpIcon + 光盘弧，与 Download 对称）。
    Upload,
    /// 链接（HapDNS LinkIcon）。
    Link,
    /// 警告：三角叹号（HapDNS AlertIcon）。
    Alert,
    /// 密钥（HapDNS KeyIcon）。
    Key,
    /// 重命名：铅笔（HapDNS PencilIcon）。
    Pencil,
    /// 传输：双向箭头（HapDNS TransferIcon）。
    Transfer,
    /// 笔记（0.11.0）：笔记本轮廓 + 装订线 + 两行字，盘心点作
    /// 装订孔（光盘细线系母题）。
    Note,
    /// 大纲（0.11.0）：右侧面板轮廓 + 面板内标题行。
    Outline,
    /// 历史命令（0.16.0）：时钟圆 + 指针 + 盘心点。
    History,
    /// 撰写窗格（1.0.10）：输入框轮廓 + 两行字 + 光标线。
    Compose,
    /// 录制终端（1.0.10）：外圈 + 实心盘心点（录制键）。
    Record,
}

impl Icon {
    /// 全部变体（供测试和 UI 预览页遍历）。
    /// 只在测试里用：正常构建会报 dead_code，只给这个函数单独 allow，
    /// 不把整个模块 allow 回去。
    #[allow(dead_code)]
    pub fn all() -> [Icon; 34] {
        [
            Icon::Download,
            Icon::Telegram,
            Icon::Extension,
            Icon::Terminal,
            Icon::Plus,
            Icon::Search,
            Icon::Close,
            Icon::FileTransfer,
            Icon::SidebarCollapse,
            Icon::NewHost,
            Icon::Sun,
            Icon::Moon,
            Icon::System,
            Icon::Settings,
            Icon::Activity,
            Icon::Pause,
            Icon::Play,
            Icon::Trash,
            Icon::Refresh,
            Icon::Check,
            Icon::ChevronDown,
            Icon::ChevronRight,
            Icon::ChevronUp,
            Icon::Upload,
            Icon::Link,
            Icon::Alert,
            Icon::Key,
            Icon::Pencil,
            Icon::Transfer,
            Icon::Note,
            Icon::Outline,
            Icon::History,
            Icon::Compose,
            Icon::Record,
        ]
    }
}

/// 一条图元，坐标都在 24 网格里（`0.0..=24.0`）。
///
/// 用纯数据表示图标几何（不依赖渲染器），单测可以直接断言：
/// 非空、坐标不越界、圆/弧半径为正。
/// 除 `FilledArc`（实心填充）外都是描边；填充图元同样跟主题文字色。
#[derive(Clone, Debug, PartialEq)]
pub enum Segment {
    /// 直线段。
    Line(Point, Point),
    /// 圆（描边，不填充）。
    Circle { center: Point, radius: f32 },
    /// 折线；`closed` 为真时首尾相连（描边闭合轮廓）。
    /// 例外：exec 标志的白色三角箭头由 `ExecProgram` 实心填充（见下文），
    /// 不走描边。
    Polyline { points: Vec<Point>, closed: bool },
    /// 圆弧（按角度采样成折线画出；角度按屏幕坐标，x 右、y 下，顺时针增大，
    /// 与 HapRDL `draw_glyph` 的 `arc` 闭包一致；`start_deg > end_deg` 表示
    /// 逆时针走，例如拼图右侧凹口的 `270° → 90°` 会经过 180° 向内凹）。
    Arc {
        center: Point,
        radius: f32,
        start_deg: f32,
        end_deg: f32,
    },
    /// 实心扇形（填充，不描边）：圆心 + 圆弧 + 两条半径围成的区域。
    /// 用于 `System` 图标的右半边实心圆（HapDNS SystemIcon 的 fill 部分）：
    /// 圆心 (12,12)、半径 9、从 -90°（顶）顺时针到 90°（底），经过 0°（右），
    /// 画出来就是右半边实心圆；`start_deg`/`end_deg` 的角度约定与 `Arc` 相同。
    FilledArc {
        center: Point,
        radius: f32,
        start_deg: f32,
        end_deg: f32,
    },
    /// 实心点（填充）：盘心点 / 警告叹号点。
    Dot { center: Point, radius: f32 },
    /// 圆角矩形（描边）。
    RoundedRect {
        top_left: Point,
        size: Size,
        radius: f32,
    },
}

/// 给定渲染尺寸（像素）时的描边线宽：24 网格下的 1.6 等比缩放。
/// 16px → 约 1.07，20px → 约 1.33，24px → 1.6。
pub fn stroke_width(size: f32) -> f32 {
    STROKE_WIDTH * size / GRID_SIZE
}

/// 某个图标的全部图元（24 网格坐标）。见模块头注释的逐个来源。
pub fn segments(icon: Icon) -> Vec<Segment> {
    // 24 网格坐标简写：p(x, y)。
    let p = Point::new;
    match icon {
        Icon::Activity => vec![
            // 新画：脉搏折线（活动/统一队列）。
            Segment::Polyline {
                points: vec![
                    p(2.5, 12.0),
                    p(7.0, 12.0),
                    p(9.5, 5.5),
                    p(13.5, 18.5),
                    p(16.0, 12.0),
                    p(21.5, 12.0),
                ],
                closed: false,
            },
        ],
        Icon::Download => vec![
            // 1.0.46 重设计（细线统一系）：短箭杆 + 小箭头落入开口托盘，
            // 光学边界 4.5–19.5 与终端窗框同宽，rail/顶栏小尺寸也清晰。
            Segment::Line(p(12.0, 3.8), p(12.0, 14.8)),
            Segment::Polyline {
                points: vec![p(7.2, 10.6), p(12.0, 15.4), p(16.8, 10.6)],
                closed: false,
            },
            Segment::Polyline {
                points: vec![p(4.5, 16.2), p(4.5, 19.4), p(19.5, 19.4), p(19.5, 16.2)],
                closed: false,
            },
        ],
        Icon::Telegram => vec![
            // 新画：纸飞机轮廓（Lucide `send` 式：m22 2-7 20-4-9-9-4Z）。
            Segment::Polyline {
                points: vec![p(22.0, 2.0), p(15.0, 22.0), p(11.0, 13.0), p(2.0, 9.0)],
                closed: true,
            },
            // 机身折线。
            Segment::Line(p(22.0, 2.0), p(11.0, 13.0)),
        ],
        Icon::Extension => vec![
            // 新画：拼图块。顶部凸块（向上的半圆弧）+ 右侧凹口（向内的半圆弧），
            // 其余两边平直；圆角由圆头圆角的描边接头磨圆。
            Segment::Polyline {
                points: vec![p(7.0, 5.0), p(10.0, 5.0)],
                closed: false,
            },
            Segment::Arc {
                center: p(12.0, 5.0),
                radius: 2.0,
                start_deg: 180.0,
                end_deg: 360.0,
            },
            Segment::Polyline {
                points: vec![p(14.0, 5.0), p(17.0, 5.0), p(17.0, 10.0)],
                closed: false,
            },
            Segment::Arc {
                center: p(17.0, 12.0),
                radius: 2.0,
                start_deg: 270.0,
                end_deg: 90.0,
            },
            Segment::Polyline {
                points: vec![p(17.0, 14.0), p(17.0, 19.0), p(7.0, 19.0), p(7.0, 5.0)],
                closed: false,
            },
        ],
        Icon::Terminal => vec![
            // 1.0.46 重设计（细线统一系）：圆角窗框 + 内置 > 提示符，
            // 下划线走强调色（accent_segments）；与下载托盘同光学宽。
            Segment::RoundedRect {
                top_left: p(3.5, 5.0),
                size: Size::new(17.0, 14.0),
                radius: 2.5,
            },
            Segment::Polyline {
                points: vec![p(7.0, 9.3), p(10.6, 12.0), p(7.0, 14.7)],
                closed: false,
            },
        ],
        Icon::Plus => vec![
            // 新画：两根相交直线（画法对照 HapRDL draw_glyph 的 "plus"：M12 5v14 / M5 12h14）。
            Segment::Line(p(12.0, 5.0), p(12.0, 19.0)),
            Segment::Line(p(5.0, 12.0), p(19.0, 12.0)),
        ],
        Icon::Search => vec![
            // HapDNS SearchIcon 原路径：圆 cx10.8 cy10.8 r6.3 + m15.5 15.5 4.5 4.5。
            Segment::Circle {
                center: p(10.8, 10.8),
                radius: 6.3,
            },
            Segment::Line(p(15.5, 15.5), p(20.0, 20.0)),
        ],
        Icon::Close => vec![
            // HapDNS CloseIcon 原路径：M6 6l12 12 / M18 6 6 18。
            Segment::Line(p(6.0, 6.0), p(18.0, 18.0)),
            Segment::Line(p(18.0, 6.0), p(6.0, 18.0)),
        ],
        Icon::FileTransfer => vec![
            // HapDNS FolderIcon 原路径（带翻边的文件夹轮廓）：
            // 1.5px 圆角按 HapRDL draw_glyph 的 "folder" 用折线点近似。
            Segment::Polyline {
                points: vec![
                    p(3.8, 7.5),
                    p(3.8, 16.5),
                    p(5.3, 18.0),
                    p(18.7, 18.0),
                    p(20.2, 16.5),
                    p(20.2, 9.5),
                    p(18.7, 8.0),
                    p(10.5, 8.0),
                    p(8.7, 6.0),
                    p(5.3, 6.0),
                ],
                closed: true,
            },
        ],
        Icon::SidebarCollapse => vec![
            // 新画：ShellS 顶栏式的两个长方形（窄侧栏 + 宽主区）。
            Segment::RoundedRect {
                top_left: p(4.0, 5.0),
                size: Size::new(5.5, 14.0),
                radius: 1.5,
            },
            Segment::RoundedRect {
                top_left: p(11.0, 5.0),
                size: Size::new(9.0, 14.0),
                radius: 1.5,
            },
        ],
        Icon::NewHost => vec![
            // 新画：带 `+` 的显示器。屏幕圆角矩形 + 底座支架 + 屏内加号。
            Segment::RoundedRect {
                top_left: p(4.0, 5.0),
                size: Size::new(16.0, 11.0),
                radius: 1.5,
            },
            Segment::Line(p(12.0, 16.0), p(12.0, 19.0)),
            Segment::Line(p(8.5, 19.0), p(15.5, 19.0)),
            Segment::Line(p(12.0, 8.0), p(12.0, 13.5)),
            Segment::Line(p(9.2, 10.75), p(14.8, 10.75)),
        ],
        Icon::Sun => vec![
            // HapDNS SunIcon 原路径：中心圆 cx12 cy12 r4。
            Segment::Circle {
                center: p(12.0, 12.0),
                radius: 4.0,
            },
            // M12 2.6v2 / M12 19.4v2 / M2.6 12h2 / M19.4 12h2（竖/横 4 条）。
            Segment::Line(p(12.0, 2.6), p(12.0, 4.6)),
            Segment::Line(p(12.0, 19.4), p(12.0, 21.4)),
            Segment::Line(p(2.6, 12.0), p(4.6, 12.0)),
            Segment::Line(p(19.4, 12.0), p(21.4, 12.0)),
            // m5.3 5.3 1.4 1.4 / M17.3 17.3l1.4 1.4 / M18.7 5.3l-1.4 1.4 /
            // M6.7 17.3l-1.4 1.4（斜 4 条）。
            Segment::Line(p(5.3, 5.3), p(6.7, 6.7)),
            Segment::Line(p(17.3, 17.3), p(18.7, 18.7)),
            Segment::Line(p(18.7, 5.3), p(17.3, 6.7)),
            Segment::Line(p(6.7, 17.3), p(5.3, 18.7)),
        ],
        Icon::Moon => vec![
            // HapDNS MoonIcon 原路径是两条 SVG 弧拼的月牙：
            // M20.5 14.2 A8.6 8.6 0 0 1 9.8 3.5（外弧，顺时针，小弧）
            // a8.6 8.6 0 1 0 10.7 10.7（内弧，相对终点即 (20.5,14.2)，逆时针，大弧）。
            // SVG 弧（端点 + 半径 + 大小弧 + 方向）转圆心角后的圆心/角度
            //（端点用圆心角反算回去与原路径坐标对得上，见单测）：
            // 外弧圆心 (18.04, 5.96)，73.4° → 196.6°；
            // 内弧圆心 (12.26, 11.74)，253.4° → 16.6°（逆时针）。
            Segment::Arc {
                center: p(18.04, 5.96),
                radius: 8.6,
                start_deg: 73.4,
                end_deg: 196.6,
            },
            Segment::Arc {
                center: p(12.26, 11.74),
                radius: 8.6,
                start_deg: 253.4,
                end_deg: 16.6,
            },
        ],
        Icon::System => vec![
            // HapDNS SystemIcon 原路径：描边圆 cx12 cy12 r9。
            Segment::Circle {
                center: p(12.0, 12.0),
                radius: 9.0,
            },
            // M12 3a9 9 0 0 1 0 18Z：右半边实心圆（HapDNS 原文
            // fill=currentColor stroke=none）。从顶 (12,3) 顺时针经
            // 右 (21,12) 到底 (12,21)，再沿直径闭合。
            Segment::FilledArc {
                center: p(12.0, 12.0),
                radius: 9.0,
                start_deg: -90.0,
                end_deg: 90.0,
            },
        ],
        Icon::Settings => vec![
            // 0.10.5 重画真齿轮（用户标注旧图「像太阳」：中心圆 + 圆环 +
            // 径向短齿在 18px 下与 Sun 的射线分不清）。改齿形轮廓：8 齿
            // 梯形齿（齿顶 r8.9、齿根 r6.9，闭合折线一笔画）+ 中心轴孔
            // 圆 r3 + 盘心点（光盘细线系母题），与 Sun 彻底分开。
            Segment::Polyline {
                points: vec![
                    p(18.70, 10.33), p(20.81, 10.76), p(20.81, 13.24), p(18.70, 13.67),
                    p(17.91, 15.55), p(19.11, 17.36), p(17.36, 19.11), p(15.55, 17.91),
                    p(13.67, 18.70), p(13.24, 20.81), p(10.76, 20.81), p(10.33, 18.70),
                    p(8.45, 17.91), p(6.64, 19.11), p(4.89, 17.36), p(6.09, 15.55),
                    p(5.30, 13.67), p(3.19, 13.24), p(3.19, 10.76), p(5.30, 10.33),
                    p(6.09, 8.45), p(4.89, 6.64), p(6.64, 4.89), p(8.45, 6.09),
                    p(10.33, 5.30), p(10.76, 3.19), p(13.24, 3.19), p(13.67, 5.30),
                    p(15.55, 6.09), p(17.36, 4.89), p(19.11, 6.64), p(17.91, 8.45),
                ],
                closed: true,
            },
            Segment::Circle { center: p(12.0, 12.0), radius: 3.0 },
            Segment::Dot { center: p(12.0, 12.0), radius: 0.9 },
        ],
        Icon::Pause => vec![Segment::Line(p(9.5,5.0),p(9.5,19.0)),Segment::Line(p(14.5,5.0),p(14.5,19.0))],
        Icon::Play => vec![Segment::Polyline{points:vec![p(7.5,5.5),p(18.0,12.0),p(7.5,18.5)],closed:true}],
        Icon::Trash => vec![
            Segment::Line(p(4.5,7.0),p(19.5,7.0)),
            Segment::Polyline{points:vec![p(9.5,7.0),p(9.5,4.8),p(14.5,4.8),p(14.5,7.0)],closed:false},
            Segment::Polyline{points:vec![p(6.5,7.0),p(7.4,19.2),p(8.4,20.0),p(15.6,20.0),p(16.6,19.2),p(17.5,7.0)],closed:false},
            Segment::Line(p(10.5,11.0),p(10.5,16.5)),Segment::Line(p(13.5,11.0),p(13.5,16.5))],
        Icon::Refresh => vec![
            Segment::Arc{center:p(12.0,12.0),radius:8.5,start_deg:45.0,end_deg:180.0},
            Segment::Arc{center:p(12.0,12.0),radius:8.5,start_deg:225.0,end_deg:360.0},
            Segment::Polyline{points:vec![p(18.6,2.8),p(18.6,6.4),p(15.0,6.4)],closed:false},
            Segment::Polyline{points:vec![p(5.4,21.2),p(5.4,17.6),p(9.0,17.6)],closed:false}],
        Icon::Check => vec![Segment::Polyline{points:vec![p(5.0,12.5),p(9.5,17.0),p(19.0,7.5)],closed:false}],
        Icon::ChevronDown => vec![Segment::Polyline{points:vec![p(6.5,9.5),p(12.0,15.0),p(17.5,9.5)],closed:false}],
        Icon::ChevronRight => vec![Segment::Polyline{points:vec![p(9.5,6.5),p(15.0,12.0),p(9.5,17.5)],closed:false}],
        Icon::ChevronUp => vec![Segment::Polyline{points:vec![p(6.5,14.5),p(12.0,9.0),p(17.5,14.5)],closed:false}],
        Icon::Upload => vec![
            Segment::Line(p(12.0,15.0),p(12.0,4.0)),
            Segment::Polyline{points:vec![p(6.5,9.5),p(12.0,4.0),p(17.5,9.5)],closed:false},
            Segment::Arc{center:p(12.0,12.5),radius:8.5,start_deg:35.0,end_deg:145.0}],
        Icon::Link => vec![
            Segment::Arc{center:p(15.0,9.0),radius:4.2,start_deg:135.0,end_deg:405.0},
            Segment::Arc{center:p(9.0,15.0),radius:4.2,start_deg:-45.0,end_deg:225.0},
            Segment::Line(p(10.5,13.5),p(13.5,10.5))],
        Icon::Alert => vec![
            Segment::Polyline{points:vec![p(12.0,4.5),p(21.0,19.5),p(3.0,19.5)],closed:true},
            Segment::Line(p(12.0,10.0),p(12.0,14.2)),
            Segment::Dot{center:p(12.0,17.2),radius:0.9}],
        Icon::Key => vec![
            Segment::Circle{center:p(7.8,15.8),radius:4.3},
            Segment::Line(p(10.9,12.7),p(20.0,3.6)),
            Segment::Line(p(16.9,4.1),p(20.1,7.3)),
            Segment::Line(p(14.9,6.1),p(18.1,9.3))],
        Icon::Pencil => vec![
            Segment::Polyline{points:vec![p(16.5,3.9),p(19.5,6.9),p(8.5,18.0),p(4.5,19.0),p(5.5,15.0)],closed:true},
            Segment::Line(p(14.5,6.0),p(18.0,9.5))],
        Icon::Transfer => vec![
            Segment::Polyline{points:vec![p(3.5,8.8),p(17.7,8.8),p(14.1,5.2)],closed:false},
            Segment::Polyline{points:vec![p(20.5,15.2),p(6.3,15.2),p(9.9,18.8)],closed:false}],
        Icon::Note => vec![
            // 新画：笔记本（圆角矩形 + 左装订线 + 两行字）。
            Segment::RoundedRect {
                top_left: p(5.5, 3.5),
                size: Size::new(13.0, 17.0),
                radius: 2.0,
            },
            Segment::Line(p(9.0, 3.5), p(9.0, 20.5)),
            Segment::Line(p(12.0, 8.5), p(16.0, 8.5)),
            Segment::Line(p(12.0, 12.5), p(16.0, 12.5)),
        ],
        Icon::Outline => vec![
            // 新画：外框 + 右侧面板分隔线 + 面板内三行标题线。
            Segment::RoundedRect {
                top_left: p(3.5, 4.5),
                size: Size::new(17.0, 15.0),
                radius: 2.0,
            },
            Segment::Line(p(14.5, 4.5), p(14.5, 19.5)),
            Segment::Line(p(16.5, 8.5), p(18.5, 8.5)),
            Segment::Line(p(16.5, 12.0), p(18.5, 12.0)),
            Segment::Line(p(16.5, 15.5), p(18.5, 15.5)),
        ],
        Icon::History => vec![
            Segment::Circle { center: p(12.0, 12.0), radius: 8.5 },
            Segment::Line(p(12.0, 12.0), p(12.0, 7.5)),
            Segment::Line(p(12.0, 12.0), p(15.5, 14.0)),
            Segment::Dot { center: p(12.0, 12.0), radius: 1.0 },
        ],
        Icon::Compose => vec![
            // 新画：撰写输入框 + 两行待发文本 + 末尾光标竖线。
            Segment::RoundedRect {
                top_left: p(3.5, 5.0),
                size: Size::new(17.0, 14.0),
                radius: 2.0,
            },
            Segment::Line(p(7.0, 9.5), p(15.0, 9.5)),
            Segment::Line(p(7.0, 13.0), p(11.5, 13.0)),
            Segment::Line(p(14.0, 11.5), p(14.0, 15.5)),
        ],
        Icon::Record => vec![
            // 新画：录制键外圈 + 实心盘心点。
            Segment::Circle { center: p(12.0, 12.0), radius: 8.5 },
            Segment::Dot { center: p(12.0, 12.0), radius: 3.4 },
        ],
    }
}

/// 强调图元（品牌色描边/填充，见模块头规范）：只在关键图标出现。
pub fn accent_segments(icon: Icon) -> Vec<Segment> {
    let p = Point::new;
    match icon {
        // 盘心点：脉搏峰值。
        Icon::Activity => vec![Segment::Dot { center: p(9.5, 5.5), radius: 1.2 }],
        // 终端下划线（logo 左下 >_ 的下划线）。
        Icon::Terminal => vec![Segment::Line(p(12.6, 15.0), p(16.6, 15.0))],
        // 下载托盘盘心点（光盘细线系）。
        Icon::Download => vec![Segment::Dot { center: p(12.0, 19.4), radius: 1.0 }],
        // 笔记装订孔盘心点。
        Icon::Note => vec![Segment::Dot { center: p(7.25, 12.0), radius: 1.1 }],
        _ => Vec::new(),
    }
}

/// 强调色：品牌青（深浅主题各一档，与默认主题色青蓝一致）。
pub fn accent_color(theme: &Theme) -> Color {
    match theme {
        Theme::Dark => Color::from_rgb8(0x22, 0xD3, 0xEE),
        _ => Color::from_rgb8(0x08, 0x91, 0xB2),
    }
}

/// 渲染一个图标，`size` 为边长（像素，HapDNS 默认 16、卡片里 20）。
/// 颜色自动取当前主题的文字色（`theme.palette().text`），不写死黑/白。
///
/// UI 子任务直接照抄：`button(icon(Icon::Download, 16.0))`。
pub fn icon<Message>(icon: Icon, size: f32) -> Element<'static, Message>
where
    Message: 'static,
{
    icon_colored(icon, size, None)
}

/// 与 [`icon`] 相同，但用显式颜色描边（例如用主题强调色标出活动状态）。
/// 传 `None` 时与 [`icon`] 完全一致：跟主题文字色。
pub fn icon_colored<Message>(
    icon: Icon,
    size: f32,
    color: Option<Color>,
) -> Element<'static, Message>
where
    Message: 'static,
{
    let program = IconProgram {
        icon,
        color,
        accent_all: false,
        cache: Cache::default(),
    };
    Canvas::new(program)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .into()
}

/// 整图品牌青（rail 选中态）：颜色随主题深浅取 accent_color。
pub fn icon_accent<Message>(icon: Icon, size: f32) -> Element<'static, Message>
where Message: 'static {
    let program = IconProgram { icon, color: None, accent_all: true, cache: Cache::default() };
    Canvas::new(program).width(Length::Fixed(size)).height(Length::Fixed(size)).into()
}

/// canvas 上的图标绘制程序：把 24 网格图元换算成像素路径描边。
struct IconProgram {
    icon: Icon,
    /// `None` = 跟主题文字色；`Some` = 显式颜色。
    color: Option<Color>,
    accent_all: bool,
    cache: Cache,
}

impl IconProgram {
    /// 本次绘制用的描边色：显式颜色优先，否则取主题文字色。
    /// 浅色/深色主题都由此跟随，不写死黑/白。
    fn resolve_color(&self, theme: &Theme) -> Color {
        self.color.unwrap_or_else(|| theme.palette().text)
    }

    /// 24 网格点 → canvas 像素点：按 bounds 最小边等比缩放并居中。
    /// 只用 bounds 的尺寸，不加 bounds.x/bounds.y：iced 的 canvas
    /// widget 在调 `draw` 之前已经按 bounds 位置平移过渲染器
    ///（`with_translation`），draw 里拿到的路径必须是局部坐标
    ///（原点 0,0）；把绝对位置再加进去，描边会被二次偏移、落在
    /// 画布裁剪区外面，图标就全看不见了（0.6.0 UI 接线时 Xvfb
    /// 截图抓到的 bug：按钮占位正常、图标全空）。
    fn map_point(point: Point, bounds: Rectangle) -> Point {
        let scale = bounds.width.min(bounds.height) / GRID_SIZE;
        let offset_x = (bounds.width - GRID_SIZE * scale) / 2.0;
        let offset_y = (bounds.height - GRID_SIZE * scale) / 2.0;
        Point::new(offset_x + point.x * scale, offset_y + point.y * scale)
    }

    /// 圆弧采样成折线点（HapRDL `draw_glyph` 的 `arc` 闭包同款做法）。
    fn arc_points(
        center: Point,
        radius: f32,
        start_deg: f32,
        end_deg: f32,
        bounds: Rectangle,
    ) -> Vec<Point> {
        let steps = 24;
        (0..=steps)
            .map(|i| {
                let t = i as f32 / steps as f32;
                let a = (start_deg + (end_deg - start_deg) * t).to_radians();
                Self::map_point(
                    Point::new(center.x + radius * a.cos(), center.y + radius * a.sin()),
                    bounds,
                )
            })
            .collect()
    }

    /// 一条图元 → 一条 iced `Path`（像素坐标）。
    fn to_path(segment: &Segment, bounds: Rectangle) -> Path {
        let map = |pt: Point| Self::map_point(pt, bounds);
        let scale = bounds.width.min(bounds.height) / GRID_SIZE;
        match segment {
            Segment::Line(from, to) => Path::line(map(*from), map(*to)),
            Segment::Circle { center, radius } => {
                Path::circle(map(*center), radius * scale)
            }
            Segment::Polyline { points, closed } => Path::new(|builder| {
                if let Some((first, rest)) = points.split_first() {
                    builder.move_to(map(*first));
                    for pt in rest {
                        builder.line_to(map(*pt));
                    }
                    if *closed {
                        builder.close();
                    }
                }
            }),
            Segment::Arc {
                center,
                radius,
                start_deg,
                end_deg,
            } => {
                let pts = Self::arc_points(*center, *radius, *start_deg, *end_deg, bounds);
                Path::new(|builder| {
                    if let Some((first, rest)) = pts.split_first() {
                        builder.move_to(*first);
                        for pt in rest {
                            builder.line_to(*pt);
                        }
                    }
                })
            }
            Segment::FilledArc {
                center,
                radius,
                start_deg,
                end_deg,
            } => {
                // 实心扇形：圆心 → 弧起点 → 沿弧到终点 → 闭合回圆心。
                // 半圆时就是半边实心圆（System 图标的右半边）。
                let pts = Self::arc_points(*center, *radius, *start_deg, *end_deg, bounds);
                Path::new(|builder| {
                    builder.move_to(map(*center));
                    if let Some((first, rest)) = pts.split_first() {
                        builder.line_to(*first);
                        for pt in rest {
                            builder.line_to(*pt);
                        }
                    }
                    builder.close();
                })
            }
            Segment::Dot { center, radius } => Path::circle(map(*center), radius * scale),
            Segment::RoundedRect {
                top_left,
                size,
                radius,
            } => Path::rounded_rectangle(
                map(*top_left),
                Size::new(size.width * scale, size.height * scale),
                border::Radius::from(*radius * scale),
            ),
        }
    }
}

impl<Message> canvas::Program<Message> for IconProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let color = if self.accent_all { accent_color(theme) } else { self.resolve_color(theme) };
        let width = stroke_width(bounds.width.min(bounds.height));
        let stroke = Stroke {
            width,
            style: canvas::stroke::Style::Solid(color),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        let segments = segments(self.icon);
        let accents = accent_segments(self.icon);
        let accent = if self.color.is_some() || self.accent_all { color } else { accent_color(theme) };
        let accent_stroke = Stroke { style: canvas::stroke::Style::Solid(accent), ..stroke };
        let geometry = self.cache.draw(renderer, bounds.size(), |frame| {
            for segment in &segments {
                let path = Self::to_path(segment, bounds);
                if matches!(segment, Segment::FilledArc { .. } | Segment::Dot { .. }) {
                    frame.fill(&path, color);
                } else {
                    frame.stroke(&path, stroke);
                }
            }
            for segment in &accents {
                let path = Self::to_path(segment, bounds);
                if matches!(segment, Segment::Dot { .. }) {
                    frame.fill(&path, accent);
                } else {
                    frame.stroke(&path, accent_stroke);
                }
            }
        });
        vec![geometry]
    }
}

// ===========================================================================
// 光盘标志（0.15.1 V3 定稿，用户 2026-12-25 确认；原 V2 为 0.8.17
// 「大光盘+箭头入盘心」）：深海军蓝圆角底 + 浅色细描边，蓝→青渐变
// 粗圆环顶部断开露出底色，绿色下载箭头从缺口穿入，白色终端 `>_`
// 移进圆环内、与箭头同在中轴线上，中心小孔环去掉（小尺寸噪点），
// 箭头与终端加粗保 16–32px 可辨。
//
// 源图 `assets/icon.png`（1600px，V3 稿，1024 设计稿等比放大）：
// 坐标按 1024 设计稿换算到 24 网格（×24/1024）：底方块 32~992、
// 圆角半径 210、描边内缩 48 线宽 10；圆环圆心 (512,500)、外半径
// 338、内半径 212；顶部缺口 x 428~596（圆心 ±84）；箭头杆
// x 456~568、顶 y 196、头最宽 x 384~640、头顶 y 416、下尖
// (512,552)；终端 `>` (426,588)→(498,642)→(426,696) 线宽 40，
// `_` x 536~616、y 中心 682 线宽 36。
// 颜色写死、不跟主题走：底 (10,22,52) 深海军蓝、描边
// (190,220,245)、环左 (37,140,235) 蓝 → 环右 (34,211,238) 青、
// 箭头杆 (34,197,94) 绿、箭头头 (22,163,74) 深一档绿。
// ===========================================================================

/// 0.10.5：以下 disc_logo 一组自 0.10.4 去顶栏品牌组后暂无使用点，
/// 几何与单测保留备复用，dead_code 逐项 allow 保零 warning。
/// 光盘标志底色（源图实测 (12,25,58)，深海军蓝）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_BG: Color = Color::from_rgb8(0x0A, 0x16, 0x34);
/// 光盘标志底方块圆角（边长的 315/1600：源图 alpha 实测半径约 315px，
/// 与 .icns 遮罩一致；40px 下约 7.9px）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_BG_RADIUS_FRAC: f32 = 210.0 / 1024.0;
/// 光盘圆环渐变左端色（源图实测 (46,146,255)，蓝）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_RING_BLUE: Color = Color::from_rgb8(0x25, 0x8C, 0xEB);
/// 光盘圆环渐变右端色（源图实测 (38,190,251)，青）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_RING_CYAN: Color = Color::from_rgb8(0x22, 0xD3, 0xEE);
/// 下载箭头绿（源图实测 (34,197,94)）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_GREEN: Color = Color::from_rgb8(0x22, 0xC5, 0x5E);
/// 箭头头绿（设计稿 (22,163,74)，比杆深一档）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_GREEN_HEAD: Color = Color::from_rgb8(0x16, 0xA3, 0x4A);
/// 底方块浅色细描边（设计稿 (190,220,245)）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_RIM: Color = Color::from_rgb8(0xBE, 0xDC, 0xF5);
/// 圆环顶部缺口半宽（24 网格单位；设计稿圆心 ±84px，箭头杆
/// 半宽 56px，缺口两侧各留 28px 底色）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_NOTCH_HALF: f32 = 84.0 * 24.0 / 1024.0;
/// 终端 `>_` 白色（纯白 #FFFFFF）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_TERM_WHITE: Color = Color::WHITE;
/// 终端 `>` 线宽（24 网格单位；源图约 55px / 1600px ≈ 0.83 格，
/// 40px 下约 1.4px，好认）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
const DISC_TERM_WIDTH: f32 = 40.0 * 24.0 / 1024.0;

/// 光盘圆环（24 网格坐标，源图 1600px 实测换算）。
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub struct DiscRing {
    /// 圆心（源图 (800,752)）。
    pub center: Point,
    /// 外半径（源图 515px）。
    pub outer_radius: f32,
    /// 内半径（源图约 317px）。
    pub inner_radius: f32,
}

/// 光盘圆环（24 网格坐标，源图 1600px 实测换算）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub fn disc_logo_ring() -> DiscRing {
    DiscRing {
        center: Point::new(12.0, 500.0 * 24.0 / 1024.0),
        outer_radius: 338.0 * 24.0 / 1024.0,
        inner_radius: 212.0 * 24.0 / 1024.0,
    }
}

/// 下载箭头（24 网格坐标，源图 1600px 实测换算）。
///
/// 闭合七边形，杆 + 头一体：杆 x 11.0~13.0（源图 733~866px）、
/// 顶 y 3.5（源图 234px，贴圆环上沿）；头最宽 x 9.56~14.44
/// （源图 637~962px），头顶 y 9.6；下尖 (12.0, 12.17)
/// （源图 (800,811)），落进盘心孔里。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub fn disc_logo_arrow() -> Segment {
    let p = Point::new;
    let g = |v: f32| v * 24.0 / 1024.0;
    Segment::Polyline {
        points: vec![
            p(g(456.0), g(196.0)),
            p(g(568.0), g(196.0)),
            p(g(568.0), g(416.0)),
            p(g(640.0), g(416.0)),
            p(g(512.0), g(552.0)),
            p(g(384.0), g(416.0)),
            p(g(456.0), g(416.0)),
        ],
        closed: true,
    }
}

/// 终端 `>_`（24 网格坐标，源图 1600px 实测换算，左下角）。
#[derive(Clone, Copy, Debug, PartialEq)]
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub struct DiscTerminal {
    /// `>` 上臂端。
    pub chevron_start: Point,
    /// `>` 顶点（最右点）。
    pub chevron_vertex: Point,
    /// `>` 下臂端。
    pub chevron_end: Point,
    /// `_` 左端。
    pub underscore_start: Point,
    /// `_` 右端。
    pub underscore_end: Point,
}

/// 终端 `>_`（24 网格坐标，源图 1600px 实测换算，左下角）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub fn disc_logo_terminal() -> DiscTerminal {
    let p = Point::new;
    let g = |v: f32| v * 24.0 / 1024.0;
    DiscTerminal {
        chevron_start: p(g(426.0), g(588.0)),
        chevron_vertex: p(g(498.0), g(642.0)),
        chevron_end: p(g(426.0), g(696.0)),
        underscore_start: p(g(536.0), g(682.0)),
        underscore_end: p(g(616.0), g(682.0)),
    }
}

/// 渲染一个光盘标志，`size` 为边长（像素，dock 顶部约 40）。
/// 先画深海军蓝圆角方块底，再画蓝→青渐变圆环 + 盘心孔 + 绿箭头 +
/// 左下白色终端 `>_`，无文字；颜色是写死的源图实测值，不跟主题走。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
pub fn disc_logo<Message>(size: f32) -> Element<'static, Message>
where
    Message: 'static,
{
    let program = DiscProgram {
        cache: Cache::default(),
    };
    Canvas::new(program)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .into()
}

/// canvas 上的光盘标志绘制程序（24 网格 → 像素换算复用
/// `IconProgram::map_point` / `IconProgram::to_path` / `arc_points`）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
struct DiscProgram {
    cache: Cache,
}

/// 两个颜色按 t（0..=1）线性插值（圆环渐变分段上色用）。
#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
fn lerp_color(a: Color, b: Color, t: f32) -> Color {
    let t = t.clamp(0.0, 1.0);
    Color::from_rgb(
        a.r + (b.r - a.r) * t,
        a.g + (b.g - a.g) * t,
        a.b + (b.b - a.b) * t,
    )
}

#[allow(dead_code)] // 0.10.5：disc_logo 自 0.10.4 去品牌组后无使用点，保留几何与测试备复用
impl<Message> canvas::Program<Message> for DiscProgram {
    type State = ();

    fn draw(
        &self,
        _state: &Self::State,
        renderer: &Renderer,
        _theme: &Theme,
        bounds: Rectangle,
        _cursor: mouse::Cursor,
    ) -> Vec<Geometry> {
        let size = bounds.width.min(bounds.height);
        let scale = size / GRID_SIZE;
        let geometry = self.cache.draw(renderer, bounds.size(), |frame| {
            // 底：深海军蓝圆角方块，铺满整个 canvas；圆角与源图
            // alpha 实测一致（边长的 315/1600）。局部坐标，原点 0,0。
            let bg = Path::rounded_rectangle(
                Point::new(0.0, 0.0),
                bounds.size(),
                border::Radius::from(DISC_BG_RADIUS_FRAC * size),
            );
            frame.fill(&bg, DISC_BG);
            // 浅色细描边：内缩 48/1024 边长、线宽 10/1024（设计稿）。
            let rim_inset = 48.0 / 1024.0 * size;
            let rim = Path::rounded_rectangle(
                Point::new(rim_inset, rim_inset),
                Size::new(size - 2.0 * rim_inset, size - 2.0 * rim_inset),
                border::Radius::from(196.0 / 1024.0 * size),
            );
            frame.stroke(
                &rim,
                Stroke {
                    width: (10.0 / 1024.0 * size).max(0.5),
                    style: canvas::stroke::Style::Solid(DISC_RIM),
                    ..Stroke::default()
                },
            );
            let map = |pt: Point| IconProgram::map_point(pt, bounds);
            // 光盘圆环：48 段弧拼成，颜色按段中点的水平位置在
            // 蓝→青之间插值（左蓝右青，和源图渐变方向一致）；
            // 线宽 = 外半径 − 内半径，圆头接缝不露白。
            let ring = disc_logo_ring();
            let mid_radius = (ring.outer_radius + ring.inner_radius) / 2.0;
            let ring_width = (ring.outer_radius - ring.inner_radius) * scale;
            let segments = 48;
            for i in 0..segments {
                let start_deg = i as f32 * 360.0 / segments as f32;
                let end_deg = (i + 1) as f32 * 360.0 / segments as f32;
                let pts = IconProgram::arc_points(
                    ring.center,
                    mid_radius,
                    start_deg,
                    end_deg,
                    bounds,
                );
                let mid_deg = (start_deg + end_deg) / 2.0;
                let mid_x = ring.center.x + mid_radius * mid_deg.to_radians().cos();
                let t = (mid_x - (ring.center.x - ring.outer_radius))
                    / (2.0 * ring.outer_radius);
                let path = Path::new(|builder| {
                    if let Some((first, rest)) = pts.split_first() {
                        builder.move_to(*first);
                        for pt in rest {
                            builder.line_to(*pt);
                        }
                    }
                });
                frame.stroke(
                    &path,
                    Stroke {
                        width: ring_width,
                        style: canvas::stroke::Style::Solid(lerp_color(
                            DISC_RING_BLUE,
                            DISC_RING_CYAN,
                            t,
                        )),
                        line_cap: LineCap::Round,
                        line_join: LineJoin::Round,
                        ..Stroke::default()
                    },
                );
            }
            // 圆环顶部缺口：底色矩形盖掉环顶一段，箭头两侧露出
            // 最外层底色（设计稿缺口 x 圆心 ±84、y 环顶上沿到
            // 内圈下 26px）。
            let notch = Path::rectangle(
                map(Point::new(
                    ring.center.x - DISC_NOTCH_HALF,
                    ring.center.y - ring.outer_radius - 6.0 * 24.0 / 1024.0,
                )),
                Size::new(
                    2.0 * DISC_NOTCH_HALF * scale,
                    (ring.outer_radius - ring.inner_radius + 32.0 * 24.0 / 1024.0) * scale,
                ),
            );
            frame.fill(&notch, DISC_BG);
            // 绿下载箭头：杆亮绿、头深一档，从缺口穿入落向盘心。
            let arrow = IconProgram::to_path(&disc_logo_arrow(), bounds);
            frame.fill(&arrow, DISC_GREEN);
            let g = |v: f32| v * 24.0 / 1024.0;
            let head = Path::new(|builder| {
                builder.move_to(map(Point::new(g(384.0), g(416.0))));
                builder.line_to(map(Point::new(g(640.0), g(416.0))));
                builder.line_to(map(Point::new(g(512.0), g(552.0))));
                builder.close();
            });
            frame.fill(&head, DISC_GREEN_HEAD);
            // 白色终端 `>_`：圆环内中轴线下，`>` 两段折线 + `_` 短横，
            // 圆头描边，和源图同风格。
            let term = disc_logo_terminal();
            let chevron_path = Path::new(|builder| {
                builder.move_to(map(term.chevron_start));
                builder.line_to(map(term.chevron_vertex));
                builder.line_to(map(term.chevron_end));
            });
            frame.stroke(
                &chevron_path,
                Stroke {
                    width: DISC_TERM_WIDTH * scale,
                    style: canvas::stroke::Style::Solid(DISC_TERM_WHITE),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                },
            );
            let underscore_path = Path::new(|builder| {
                builder.move_to(map(term.underscore_start));
                builder.line_to(map(term.underscore_end));
            });
            frame.stroke(
                &underscore_path,
                Stroke {
                    width: DISC_TERM_WIDTH * scale,
                    style: canvas::stroke::Style::Solid(DISC_TERM_WHITE),
                    line_cap: LineCap::Round,
                    line_join: LineJoin::Round,
                    ..Stroke::default()
                },
            );
        });
        vec![geometry]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 24 网格内：0..=24，留一点浮点余量。
    fn in_grid(pt: Point) -> bool {
        (-0.001..=24.001).contains(&pt.x) && (-0.001..=24.001).contains(&pt.y)
    }

    #[test]
    fn every_icon_has_segments() {
        for icon in Icon::all() {
            let segs = segments(icon);
            assert!(!segs.is_empty(), "{icon:?} 没有任何图元");
        }
    }

    #[test]
    fn all_segment_geometry_stays_in_grid() {
        for icon in Icon::all() {
            for seg in segments(icon) {
                match &seg {
                    Segment::Line(a, b) => {
                        assert!(in_grid(*a), "{icon:?} 线段起点越界：{a:?}");
                        assert!(in_grid(*b), "{icon:?} 线段终点越界：{b:?}");
                    }
                    Segment::Circle { center, radius } => {
                        assert!(*radius > 0.0, "{icon:?} 圆半径必须为正");
                        assert!(
                            center.x - radius >= -0.001
                                && center.x + radius <= 24.001
                                && center.y - radius >= -0.001
                                && center.y + radius <= 24.001,
                            "{icon:?} 圆越界：{seg:?}"
                        );
                    }
                    Segment::Polyline { points, .. } => {
                        assert!(points.len() >= 2, "{icon:?} 折线至少 2 个点");
                        for pt in points {
                            assert!(in_grid(*pt), "{icon:?} 折线点越界：{pt:?}");
                        }
                    }
                    Segment::Arc {
                        center,
                        radius,
                        start_deg,
                        end_deg,
                    } => {
                        assert!(*radius > 0.0, "{icon:?} 弧半径必须为正");
                        // 只查弧上实际画出的点，不查整圆：月牙的弧圆心在
                        // 网格边上、半径大，整圆会出界，但弧本身全在网格内。
                        let bounds =
                            Rectangle::new(Point::new(0.0, 0.0), Size::new(24.0, 24.0));
                        for pt in IconProgram::arc_points(
                            *center, *radius, *start_deg, *end_deg, bounds,
                        ) {
                            assert!(in_grid(pt), "{icon:?} 弧点越界：{pt:?}");
                        }
                    }
                    Segment::FilledArc {
                        center,
                        radius,
                        start_deg,
                        end_deg,
                    } => {
                        assert!(*radius > 0.0, "{icon:?} 填充扇形半径必须为正");
                        assert!(in_grid(*center), "{icon:?} 填充扇形圆心越界");
                        let bounds =
                            Rectangle::new(Point::new(0.0, 0.0), Size::new(24.0, 24.0));
                        for pt in IconProgram::arc_points(
                            *center, *radius, *start_deg, *end_deg, bounds,
                        ) {
                            assert!(in_grid(pt), "{icon:?} 填充扇形弧点越界：{pt:?}");
                        }
                    }
                    Segment::Dot { center, radius } => {
                        assert!(*radius > 0.0, "{icon:?} 点半径必须为正");
                        assert!(in_grid(*center), "{icon:?} 点越界");
                    }
                    Segment::RoundedRect {
                        top_left,
                        size,
                        radius,
                    } => {
                        assert!(*radius > 0.0, "{icon:?} 圆角半径必须为正");
                        assert!(in_grid(*top_left), "{icon:?} 矩形左上角越界");
                        assert!(
                            in_grid(Point::new(
                                top_left.x + size.width,
                                top_left.y + size.height
                            )),
                            "{icon:?} 矩形右下角越界"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stroke_width_scales_with_size() {
        // 24px 时就是 HapDNS 的 1.6；16px / 20px 等比缩小。
        assert!((stroke_width(24.0) - 1.6).abs() < f32::EPSILON);
        assert!((stroke_width(16.0) - 1.6 * 16.0 / 24.0).abs() < 1e-6);
        assert!((stroke_width(20.0) - 1.6 * 20.0 / 24.0).abs() < 1e-6);
        assert!(stroke_width(16.0) < stroke_width(20.0));
        assert!(stroke_width(20.0) < stroke_width(24.0));
    }

    #[test]
    fn grid_mapping_centers_and_scales() {
        // 24x24 bounds：网格坐标原样映射。
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(24.0, 24.0));
        let center = IconProgram::map_point(Point::new(12.0, 12.0), bounds);
        assert!((center.x - 12.0).abs() < 1e-6 && (center.y - 12.0).abs() < 1e-6);
        // 48x48 bounds：坐标翻倍。
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(48.0, 48.0));
        let pt = IconProgram::map_point(Point::new(6.0, 18.0), bounds);
        assert!((pt.x - 12.0).abs() < 1e-6 && (pt.y - 36.0).abs() < 1e-6);
        // 非方形 bounds：按最小边缩放并居中（宽 48 高 24 时 x 方向留 12px 边距）。
        let bounds = Rectangle::new(Point::new(0.0, 0.0), Size::new(48.0, 24.0));
        let pt = IconProgram::map_point(Point::new(0.0, 12.0), bounds);
        assert!((pt.x - 12.0).abs() < 1e-6 && (pt.y - 12.0).abs() < 1e-6);
    }

    #[test]
    fn grid_mapping_ignores_bounds_position() {
        // draw 拿到的 bounds 是窗口绝对坐标，但路径必须是局部坐标：
        // 同一个点在原点 (0,0) 和 (100,200) 的 bounds 下映射结果必须
        // 一样，否则图标会被二次偏移出画布、全部看不见（0.6.0 回归测试，
        // Xvfb 截图抓到的 bug）。
        let at_origin = IconProgram::map_point(
            Point::new(6.0, 18.0),
            Rectangle::new(Point::new(0.0, 0.0), Size::new(24.0, 24.0)),
        );
        let offset = IconProgram::map_point(
            Point::new(6.0, 18.0),
            Rectangle::new(Point::new(100.0, 200.0), Size::new(24.0, 24.0)),
        );
        assert!((at_origin.x - 6.0).abs() < 1e-6 && (at_origin.y - 18.0).abs() < 1e-6);
        assert!((offset.x - 6.0).abs() < 1e-6 && (offset.y - 18.0).abs() < 1e-6);
    }

    #[test]
    fn theme_color_is_not_hardcoded() {
        // 默认（None）跟随主题文字色：浅色和深色主题给出不同的颜色，
        // 且都等于对应主题调色板里的 text，而不是写死的黑/白常量。
        let program = IconProgram {
            icon: Icon::Download,
            color: None,
            accent_all: false,
            cache: Cache::default(),
        };
        let light = program.resolve_color(&Theme::Light);
        let dark = program.resolve_color(&Theme::Dark);
        assert_eq!(light, Theme::Light.palette().text);
        assert_eq!(dark, Theme::Dark.palette().text);
        assert_ne!(light, dark);
        // 显式颜色优先于主题。
        let red = Color::from_rgb(1.0, 0.0, 0.0);
        let program = IconProgram {
            icon: Icon::Download,
            color: Some(red),
            accent_all: false,
            cache: Cache::default(),
        };
        assert_eq!(program.resolve_color(&Theme::Light), red);
        assert_eq!(program.resolve_color(&Theme::Dark), red);
    }

    #[test]
    fn icon_element_constructs_for_every_icon_and_size() {
        // 只构造 Element（不渲染）：16px 默认和 20px 卡片尺寸都不 panic。
        for kind in Icon::all() {
            let _ = super::icon::<()>(kind, 16.0);
            let _ = super::icon::<()>(kind, 20.0);
        }
    }

    #[test]
    fn ported_paths_match_hapdns_source() {
        // 直接移植的 HapDNS 原路径：改动这里会被测到（防手滑改错坐标）。
        // CloseIcon：M6 6l12 12 / M18 6 6 18。
        assert_eq!(
            segments(Icon::Close),
            vec![
                Segment::Line(Point::new(6.0, 6.0), Point::new(18.0, 18.0)),
                Segment::Line(Point::new(18.0, 6.0), Point::new(6.0, 18.0)),
            ]
        );
        // SearchIcon：圆 cx10.8 cy10.8 r6.3 + m15.5 15.5 4.5 4.5。
        assert_eq!(
            segments(Icon::Search),
            vec![
                Segment::Circle {
                    center: Point::new(10.8, 10.8),
                    radius: 6.3,
                },
                Segment::Line(Point::new(15.5, 15.5), Point::new(20.0, 20.0)),
            ]
        );
        // 1.0.46 Download/Terminal 细线重设计：托盘/窗框同光学宽。
        let download = segments(Icon::Download);
        assert_eq!(download.len(), 3);
        assert_eq!(download[0], Segment::Line(Point::new(12.0, 3.8), Point::new(12.0, 14.8)));
        assert!(matches!(segments(Icon::Terminal)[0], Segment::RoundedRect { .. }));
        // SunIcon：中心圆 cx12 cy12 r4 + 4 条竖/横射线 + 4 条斜射线。
        assert_eq!(
            segments(Icon::Sun),
            vec![
                Segment::Circle {
                    center: Point::new(12.0, 12.0),
                    radius: 4.0,
                },
                Segment::Line(Point::new(12.0, 2.6), Point::new(12.0, 4.6)),
                Segment::Line(Point::new(12.0, 19.4), Point::new(12.0, 21.4)),
                Segment::Line(Point::new(2.6, 12.0), Point::new(4.6, 12.0)),
                Segment::Line(Point::new(19.4, 12.0), Point::new(21.4, 12.0)),
                Segment::Line(Point::new(5.3, 5.3), Point::new(6.7, 6.7)),
                Segment::Line(Point::new(17.3, 17.3), Point::new(18.7, 18.7)),
                Segment::Line(Point::new(18.7, 5.3), Point::new(17.3, 6.7)),
                Segment::Line(Point::new(6.7, 17.3), Point::new(5.3, 18.7)),
            ]
        );
        // MoonIcon：两条圆弧（SVG 弧转圆心角后的圆心/角度，见 segments 注释）。
        assert_eq!(
            segments(Icon::Moon),
            vec![
                Segment::Arc {
                    center: Point::new(18.04, 5.96),
                    radius: 8.6,
                    start_deg: 73.4,
                    end_deg: 196.6,
                },
                Segment::Arc {
                    center: Point::new(12.26, 11.74),
                    radius: 8.6,
                    start_deg: 253.4,
                    end_deg: 16.6,
                },
            ]
        );
        // SystemIcon：描边圆 cx12 cy12 r9 + 右半边实心圆。
        assert_eq!(
            segments(Icon::System),
            vec![
                Segment::Circle {
                    center: Point::new(12.0, 12.0),
                    radius: 9.0,
                },
                Segment::FilledArc {
                    center: Point::new(12.0, 12.0),
                    radius: 9.0,
                    start_deg: -90.0,
                    end_deg: 90.0,
                },
            ]
        );
    }

    #[test]
    fn moon_arc_endpoints_match_hapdns_path() {
        // 月牙两条弧的端点，用圆心角反算回去，必须落在 HapDNS 原路径的
        // 两个端点 (20.5, 14.2) 和 (9.8, 3.5) 上（误差 0.05 以内）：
        // 光断言存的圆心角不够，万一换算错了、弧画到别处去也测不出来。
        let point_on_arc = |center: Point, radius: f32, deg: f32| {
            let a = deg.to_radians();
            Point::new(center.x + radius * a.cos(), center.y + radius * a.sin())
        };
        let near = |a: Point, b: Point| (a.x - b.x).abs() < 0.05 && (a.y - b.y).abs() < 0.05;
        let top = Point::new(20.5, 14.2);
        let bottom = Point::new(9.8, 3.5);
        for seg in segments(Icon::Moon) {
            if let Segment::Arc {
                center,
                radius,
                start_deg,
                end_deg,
            } = seg
            {
                let start = point_on_arc(center, radius, start_deg);
                let end = point_on_arc(center, radius, end_deg);
                assert!(
                    (near(start, top) && near(end, bottom))
                        || (near(start, bottom) && near(end, top)),
                    "月牙弧端点对不上原路径：{start:?} → {end:?}"
                );
            } else {
                panic!("Moon 只能有两条 Arc 图元");
            }
        }
    }

    #[test]
    fn settings_gear_has_toothed_outline_unlike_sun() {
        // 0.10.5：齿轮是齿形轮廓（32 点闭合折线）+ 轴孔圆 r3 + 盘心点，
        // 不再是圆环 + 径向短齿（18px 下像太阳，用户标注）。太阳只有
        // 中心圆 r4 + 射线、无闭合轮廓，两者分得开。
        let segs = segments(Icon::Settings);
        let outline_pts = segs.iter().find_map(|s| match s {
            Segment::Polyline { points, closed: true } => Some(points.len()),
            _ => None,
        });
        assert_eq!(outline_pts, Some(32));
        let gear_circles: Vec<f32> = segs
            .iter()
            .filter_map(|s| match s {
                Segment::Circle { radius, .. } => Some(*radius),
                _ => None,
            })
            .collect();
        assert_eq!(gear_circles, vec![3.0]);
        assert!(segs.iter().any(|s| matches!(s, Segment::Dot { .. })));
        let sun_circles: Vec<f32> = segments(Icon::Sun)
            .iter()
            .filter_map(|s| match s {
                Segment::Circle { radius, .. } => Some(*radius),
                _ => None,
            })
            .collect();
        assert_eq!(sun_circles, vec![4.0]);
    }

    #[test]
    fn system_filled_half_disc_is_concentric_with_stroke_circle() {
        // System：填充半圆与描边圆同心同半径（右半边实心）。
        let segs = segments(Icon::System);
        let circle = segs
            .iter()
            .find_map(|s| match s {
                Segment::Circle { center, radius } => Some((*center, *radius)),
                _ => None,
            })
            .expect("System 应有描边圆");
        let filled = segs
            .iter()
            .find_map(|s| match s {
                Segment::FilledArc {
                    center, radius, ..
                } => Some((*center, *radius)),
                _ => None,
            })
            .expect("System 应有填充半圆");
        assert_eq!(circle, filled);
    }

    // ---- 光盘标志（0.15.1 V3：环顶缺口 + 箭头穿入 + 终端入环）----

    #[test]
    fn disc_logo_ring_geometry_matches_source() {
        // 圆环：圆心 (512,500)、外半径 338、内半径 212（1024 设计稿
        // ×24/1024 换算）；整环在 24 网格内，环带厚 126px 换算约
        // 2.95 格。缺口半宽 84px 换算，比箭头杆半宽 56px 宽，
        // 两侧各留 28px 底色。
        let ring = disc_logo_ring();
        let g = |v: f32| v * 24.0 / 1024.0;
        assert!((ring.center.x - 12.0).abs() < 1e-5);
        assert!((ring.center.y - g(500.0)).abs() < 1e-5);
        assert!((ring.outer_radius - g(338.0)).abs() < 1e-5);
        assert!((ring.inner_radius - g(212.0)).abs() < 1e-5);
        assert!(ring.center.x - ring.outer_radius >= 0.0, "圆环左沿越界");
        assert!(ring.center.x + ring.outer_radius <= 24.0, "圆环右沿越界");
        assert!(ring.center.y - ring.outer_radius >= 0.0, "圆环上沿越界");
        assert!(ring.center.y + ring.outer_radius <= 24.0, "圆环下沿越界");
        assert!((DISC_NOTCH_HALF - g(84.0)).abs() < 1e-5);
        assert!(DISC_NOTCH_HALF > g(56.0), "缺口应比箭头杆宽");
    }

    #[test]
    fn disc_logo_arrow_through_notch_into_disc() {
        // 绿箭头：闭合七边形；杆从缺口穿入（杆宽 112px 换算、杆心
        // 与圆环同轴、杆顶在环顶上方），下尖落进圆环内圈里面，
        // 头比杆宽。
        let points = match disc_logo_arrow() {
            Segment::Polyline { points, closed } => {
                assert!(closed, "光盘箭头必须是闭合的");
                assert_eq!(points.len(), 7, "箭头是杆+头七边形");
                for pt in &points {
                    assert!(in_grid(*pt), "光盘箭头顶点越界：{pt:?}");
                }
                points
            }
            _ => panic!("光盘箭头只应是闭合折线"),
        };
        let ring = disc_logo_ring();
        let g = |v: f32| v * 24.0 / 1024.0;
        let tip = points
            .iter()
            .max_by(|a, b| a.y.partial_cmp(&b.y).unwrap())
            .copied()
            .unwrap();
        assert!((tip.x - 12.0).abs() < 1e-5);
        assert!((tip.y - g(552.0)).abs() < 1e-5);
        let dx = tip.x - ring.center.x;
        let dy = tip.y - ring.center.y;
        assert!(
            (dx * dx + dy * dy).sqrt() < ring.inner_radius,
            "箭头下尖应落进圆环内圈：{tip:?}"
        );
        let top_y = g(196.0);
        let top: Vec<f32> = points
            .iter()
            .filter(|p| (p.y - top_y).abs() < 1e-5)
            .map(|p| p.x)
            .collect();
        assert_eq!(top.len(), 2, "杆顶应有两个点");
        let shaft_min = top.iter().fold(f32::MAX, |a, &b| a.min(b));
        let shaft_max = top.iter().fold(f32::MIN, |a, &b| a.max(b));
        assert!(((shaft_min + shaft_max) / 2.0 - ring.center.x).abs() < 1e-5, "箭头杆应与圆环同轴");
        assert!(
            (shaft_max - shaft_min) / 2.0 < DISC_NOTCH_HALF,
            "杆半宽应小于缺口半宽，两侧露底色"
        );
        assert!(top_y < ring.center.y - ring.outer_radius + g(60.0), "杆顶应穿过缺口");
        let head_base: Vec<f32> = points
            .iter()
            .filter(|p| (p.y - g(416.0)).abs() < 1e-5)
            .map(|p| p.x)
            .collect();
        assert_eq!(head_base.len(), 4, "头底边应有四个点");
        let head_w = head_base.iter().fold(f32::MIN, |a, &b| a.max(b))
            - head_base.iter().fold(f32::MAX, |a, &b| a.min(b));
        assert!((head_w - g(256.0)).abs() < 1e-5, "头宽 256px 换算，实测 {head_w}");
        assert!(head_w > shaft_max - shaft_min, "箭头头应比杆宽");
    }

    #[test]
    fn disc_logo_colors_are_fixed_not_theme() {
        // 颜色写死不跟主题走（V3 设计稿）：底 (10,22,52)、描边
        // (190,220,245)、环左 (37,140,235) → 环右 (34,211,238)、
        // 箭头杆 (34,197,94)、头 (22,163,74)。
        assert_eq!(DISC_BG, Color::from_rgb8(0x0A, 0x16, 0x34));
        assert_eq!(DISC_RIM, Color::from_rgb8(0xBE, 0xDC, 0xF5));
        assert_eq!(DISC_RING_BLUE, Color::from_rgb8(0x25, 0x8C, 0xEB));
        assert_eq!(DISC_RING_CYAN, Color::from_rgb8(0x22, 0xD3, 0xEE));
        assert_eq!(DISC_GREEN, Color::from_rgb8(0x22, 0xC5, 0x5E));
        assert_eq!(DISC_GREEN_HEAD, Color::from_rgb8(0x16, 0xA3, 0x4A));
        assert_ne!(DISC_RING_BLUE, DISC_RING_CYAN, "渐变两端必须不同色");
        assert!(DISC_BG.b > DISC_BG.r && DISC_BG.b > DISC_BG.g, "底色应是蓝调");
        let brightness = |c: Color| c.r + c.g + c.b;
        assert!(
            brightness(DISC_BG) < brightness(DISC_RING_BLUE).min(brightness(DISC_GREEN)),
            "底色应比圆环、箭头都暗"
        );
        assert!(DISC_GREEN.g > DISC_GREEN.r && DISC_GREEN.g > DISC_GREEN.b, "箭头应是绿的");
        assert!(brightness(DISC_GREEN_HEAD) < brightness(DISC_GREEN), "箭头头应比杆深");
        assert_eq!(lerp_color(DISC_RING_BLUE, DISC_RING_CYAN, 0.0), DISC_RING_BLUE);
        assert_eq!(lerp_color(DISC_RING_BLUE, DISC_RING_CYAN, 1.0), DISC_RING_CYAN);
        let mid = lerp_color(DISC_RING_BLUE, DISC_RING_CYAN, 0.5);
        assert!(mid.g > DISC_RING_BLUE.g && mid.g < DISC_RING_CYAN.g, "渐变中点绿通道应在两端之间");
    }

    #[test]
    fn disc_logo_background_radius_matches_source_mask() {
        // 底方块圆角与设计稿一致：1024px 下半径 210px。
        assert!((DISC_BG_RADIUS_FRAC - 210.0 / 1024.0).abs() < 1e-6);
        let r40 = DISC_BG_RADIUS_FRAC * 40.0;
        assert!(r40 > 0.0 && r40 < 20.0, "圆角应在 (0, 20) 内：{r40}");
    }

    #[test]
    fn disc_logo_terminal_inside_ring_on_axis() {
        // 终端 `>_`：移进圆环内圈、与箭头同在中轴线下；各点中心
        // 在内半径里面，`_` 在 `>` 顶点右侧、与下臂同基线附近。
        let term = disc_logo_terminal();
        let ring = disc_logo_ring();
        let pts = [
            term.chevron_start,
            term.chevron_vertex,
            term.chevron_end,
            term.underscore_start,
            term.underscore_end,
        ];
        for pt in pts {
            assert!(in_grid(pt), "终端点越界：{pt:?}");
            let dx = pt.x - ring.center.x;
            let dy = pt.y - ring.center.y;
            // 设计稿里 `>` 下臂端与 `_` 右端贴着内圈边缘（线宽一半
            // 压进环带），点中心允许略超内半径 0.2 格。
            assert!(
                (dx * dx + dy * dy).sqrt() < ring.inner_radius + 0.2,
                "终端点应在圆环内圈里面（贴边可略超）：{pt:?}"
            );
            assert!(pt.y > ring.center.y, "终端应在圆心下方（箭头之下）");
        }
        assert!(term.chevron_vertex.x > term.chevron_start.x, "`>` 顶点应是最右点");
        assert!(term.chevron_vertex.x > term.chevron_end.x, "`>` 顶点应是最右点");
        assert!(
            (term.chevron_start.x - term.chevron_end.x).abs() < 1e-5,
            "`>` 上下臂端应对称"
        );
        // `>` 与 `_` 整体横跨中轴线（组中心贴近 x=12）。
        let group_center = (term.chevron_start.x + term.underscore_end.x) / 2.0;
        assert!((group_center - 12.0).abs() < 0.6, "终端组应贴中轴线，实测 {group_center}");
        assert!(term.underscore_start.x > term.chevron_vertex.x, "`_` 应在 `>` 顶点右侧");
        assert!(
            (term.underscore_start.y - term.underscore_end.y).abs() < 1e-5,
            "`_` 应是水平的"
        );
        assert!(
            (term.underscore_start.y - term.chevron_end.y).abs() < 0.5,
            "`_` 应与 `>` 下臂同基线附近"
        );
        assert_eq!(DISC_TERM_WHITE, Color::WHITE);
        // 线宽 40px 下约 1.56px，加粗保小尺寸可辨。
        let w40 = DISC_TERM_WIDTH * 40.0 / GRID_SIZE;
        assert!(w40 > 1.2 && w40 < 2.2, "40px 下终端线宽应在 (1.2, 2.2)px，实测 {w40}");
    }

    #[test]
    fn disc_logo_element_constructs_at_sizes() {
        let _ = super::disc_logo::<()>(16.0);
        let _ = super::disc_logo::<()>(40.0);
    }

    #[test]
    #[ignore]
    fn dump_icon_geometry_for_overview() {
        let mut out = String::new();
        for icon in Icon::all() {
            out.push_str(&format!("ICON {:?}\n", icon));
            for (seg, accent) in segments(icon).iter().map(|s| (s, 0)).chain(accent_segments(icon).iter().map(|s| (s, 1))) {
                match seg {
                    Segment::Line(a, b) => out.push_str(&format!("L {accent} {} {} {} {}\n", a.x, a.y, b.x, b.y)),
                    Segment::Circle { center, radius } => out.push_str(&format!("C {accent} {} {} {radius}\n", center.x, center.y)),
                    Segment::Dot { center, radius } => out.push_str(&format!("D {accent} {} {} {radius}\n", center.x, center.y)),
                    Segment::Polyline { points, closed } => {
                        out.push_str(&format!("P {accent} {}\n", if *closed { 1 } else { 0 }));
                        for pt in points { out.push_str(&format!("{} {}\n", pt.x, pt.y)); }
                        out.push_str("E\n");
                    }
                    Segment::Arc { center, radius, start_deg, end_deg } => out.push_str(&format!("A {accent} {} {} {radius} {start_deg} {end_deg}\n", center.x, center.y)),
                    Segment::FilledArc { center, radius, start_deg, end_deg } => out.push_str(&format!("F {accent} {} {} {radius} {start_deg} {end_deg}\n", center.x, center.y)),
                    Segment::RoundedRect { top_left, size, radius } => out.push_str(&format!("R {accent} {} {} {} {} {radius}\n", top_left.x, top_left.y, size.width, size.height)),
                }
            }
        }
        std::fs::write("/tmp/hapcd-icons.txt", out).unwrap();
    }
}
