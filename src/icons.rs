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
//!   显示器：屏幕 + 底座 + 屏内加号）、`Settings`（齿轮：中心小圆 + 外圈
//!   圆环 + 8 个径向短齿；HapDNS 的 icons.tsx 里没有齿轮）。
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
    /// 设置：齿轮，中心小圆 + 外圈 8 个径向短齿（新画）。
    Settings,
}

impl Icon {
    /// 全部变体（供测试和 UI 预览页遍历）。
    /// 只在测试里用：正常构建会报 dead_code，只给这个函数单独 allow，
    /// 不把整个模块 allow 回去。
    #[allow(dead_code)]
    pub fn all() -> [Icon; 14] {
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
    /// 例外：exec 标志的两个闭合多边形由 `ExecProgram` 实心填充（见下文），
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
        Icon::Download => vec![
            // HapDNS ArrowDownIcon 原路径：M12 5v14 / m5.5 12.5 6.5 6.5 6.5-6.5。
            Segment::Line(p(12.0, 5.0), p(12.0, 19.0)),
            Segment::Polyline {
                points: vec![p(5.5, 12.5), p(12.0, 19.0), p(18.5, 12.5)],
                closed: false,
            },
            // 新画：托盘横线（画法对照 HapRDL draw_glyph 的 "download"）。
            Segment::Line(p(4.0, 20.5), p(20.0, 20.5)),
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
            // 新画：`>_` 提示符。`>` 用折线，`_` 用横线。
            Segment::Polyline {
                points: vec![p(7.0, 7.0), p(12.0, 12.0), p(7.0, 17.0)],
                closed: false,
            },
            Segment::Line(p(13.5, 17.0), p(19.0, 17.0)),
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
            // 新画：齿轮。中心小圆 r3（轴孔）+ 外圈圆环 r5.5（轮体）+
            // 8 个径向短齿（齿从 r5.5 到 r8.5，均布在 r7 的圆上，0° 起每 45° 一根）。
            // 只画中心圆 + 短齿会和 Sun 长得一样（0.6.2 Xvfb 截图抓到）：
            // 齿轮必须有轮体圆环，齿从环上伸出来才一眼认得出是齿轮；
            // Sun 是中心实心圆盘 + 短射线、没有圆环，两者不混淆。
            Segment::Circle {
                center: p(12.0, 12.0),
                radius: 3.0,
            },
            Segment::Circle {
                center: p(12.0, 12.0),
                radius: 5.5,
            },
            Segment::Line(p(17.5, 12.0), p(20.5, 12.0)),
            Segment::Line(p(15.89, 15.89), p(18.01, 18.01)),
            Segment::Line(p(12.0, 17.5), p(12.0, 20.5)),
            Segment::Line(p(8.11, 15.89), p(5.99, 18.01)),
            Segment::Line(p(6.5, 12.0), p(3.5, 12.0)),
            Segment::Line(p(8.11, 8.11), p(5.99, 5.99)),
            Segment::Line(p(12.0, 6.5), p(12.0, 3.5)),
            Segment::Line(p(15.89, 8.11), p(18.01, 5.99)),
        ],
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
        cache: Cache::default(),
    };
    Canvas::new(program)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .into()
}

/// canvas 上的图标绘制程序：把 24 网格图元换算成像素路径描边。
struct IconProgram {
    icon: Icon,
    /// `None` = 跟主题文字色；`Some` = 显式颜色。
    color: Option<Color>,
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
        let color = self.resolve_color(theme);
        let width = stroke_width(bounds.width.min(bounds.height));
        let stroke = Stroke {
            width,
            style: canvas::stroke::Style::Solid(color),
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        let segments = segments(self.icon);
        let geometry = self.cache.draw(renderer, bounds.size(), |frame| {
            for segment in &segments {
                let path = Self::to_path(segment, bounds);
                // 实心图元（System 的右半边圆）用填充，不描边；其余描边。
                if matches!(segment, Segment::FilledArc { .. }) {
                    frame.fill(&path, color);
                } else {
                    frame.stroke(&path, stroke);
                }
            }
        });
        vec![geometry]
    }
}

// ===========================================================================
// exec 标志（0.7.1，用户指定，替换 0.7.0 的金钢蚂蚁）。
//
// 源图 `workspace/hapcd-logo-options/
// media-generation-exec-arrow-icon-0-*.webp`（用户 2026-12-13 纠正后
// 的正确版：不要 "exec" 文字）：接近黑的圆角方块底 + 绿色 `>` 三角
// （左上）+ 绿色下箭头（右下），没有任何文字。
// 这里是 dock 顶部用的 canvas 手绘版（约 40px）：底是圆角矩形填充，
// `>` 和下箭头是两个闭合填充多边形（`Segment::Polyline { closed: true }`，
// 坐标按源图实测换算到 24 网格：`>` 六边形、箭头七边形，见
// [`exec_logo_segments`]）。
//
// 颜色是写死的固定色，不跟主题文字色走：底取源图实测 (9,9,9)，
// 绿取源图实测 (0,254,82)。浅色/深色主题下都一样。
// ===========================================================================

/// exec 标志底色（源图实测 (9,9,9)，接近黑）。
const EXEC_BG: Color = Color::from_rgb8(0x09, 0x09, 0x09);
/// exec 标志绿（源图实测 (0,254,82)，终端绿）。
const EXEC_GREEN: Color = Color::from_rgb8(0x00, 0xFE, 0x52);
/// exec 标志圆角（源图实测约 273px / 1600px ≈ 4.1 格，24 网格单位）。
const EXEC_RADIUS: f32 = 4.1;

/// exec 标志的两个填充多边形（24 网格坐标，源图 1600px 实测换算）。
///
/// `>`（左上，六边形）：外上端 → 外顶点 → 外下端 → 内下端 → 内顶点
/// （`>` 的凹口）→ 内上端；下箭头（右下，七边形）：竖杆上左 → 竖杆
/// 上右 → 竖杆右下（箭头顶边）→ 右尖 → 下顶点 → 左尖 → 竖杆左下。
/// 顶点顺序都是沿轮廓一圈，不自交；`ExecProgram` 把它们实心填充成绿色。
pub fn exec_logo_segments() -> Vec<Segment> {
    let p = Point::new;
    vec![
        // `>`：上臂外边 (5.78,2.99)→顶点 (12.41,8.66)，下臂外边→
        // (5.87,14.27)，下端切边→(4.31,12.81)，内边→凹口 (10.58,8.66)，
        // 内边→(4.31,4.50)，上端切边闭合。
        Segment::Polyline {
            points: vec![
                p(5.78, 2.99),
                p(12.41, 8.66),
                p(5.87, 14.27),
                p(4.31, 12.81),
                p(10.58, 8.66),
                p(4.31, 4.50),
            ],
            closed: true,
        },
        // 下箭头：竖杆 (15.75..17.57, 10.73..16.28) + 箭头三角
        // （左尖 (11.87,16.28)、右尖 (21.46,16.28)、下顶点 (16.65,21.08)）。
        Segment::Polyline {
            points: vec![
                p(15.75, 10.73),
                p(17.57, 10.73),
                p(17.57, 16.28),
                p(21.46, 16.28),
                p(16.65, 21.08),
                p(11.87, 16.28),
                p(15.75, 16.28),
            ],
            closed: true,
        },
    ]
}

/// 渲染一个 exec 标志，`size` 为边长（像素，dock 顶部约 40）。
/// 颜色是写死的接近黑 + 终端绿，不跟主题走。
pub fn exec_logo<Message>(size: f32) -> Element<'static, Message>
where
    Message: 'static,
{
    let program = ExecProgram {
        cache: Cache::default(),
    };
    Canvas::new(program)
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .into()
}

/// canvas 上的 exec 标志绘制程序：圆角方块底实心填充 + 两个闭合
/// 多边形实心填充成绿色（复用 `IconProgram::to_path` 的 24 网格 →
/// 像素换算）。
struct ExecProgram {
    cache: Cache,
}

impl<Message> canvas::Program<Message> for ExecProgram {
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
        let geometry = self.cache.draw(renderer, bounds.size(), |frame| {
            // 底：圆角方块（源图圆角约 4.1 格，24 网格单位）。
            let bg = Path::rounded_rectangle(
                Point::new(0.0, 0.0),
                Size::new(size, size),
                border::Radius::from(EXEC_RADIUS * size / GRID_SIZE),
            );
            frame.fill(&bg, EXEC_BG);
            // `>` + 下箭头：闭合多边形实心填充成绿色。
            for segment in &exec_logo_segments() {
                let path = IconProgram::to_path(segment, bounds);
                frame.fill(&path, EXEC_GREEN);
            }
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
        // Download 必须以 ArrowDownIcon 的两条原路径开头。
        let download = segments(Icon::Download);
        assert_eq!(
            download[0],
            Segment::Line(Point::new(12.0, 5.0), Point::new(12.0, 19.0))
        );
        assert_eq!(
            download[1],
            Segment::Polyline {
                points: vec![
                    Point::new(5.5, 12.5),
                    Point::new(12.0, 19.0),
                    Point::new(18.5, 12.5),
                ],
                closed: false,
            }
        );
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
    fn settings_gear_has_body_ring_unlike_sun() {
        // 齿轮必须有轮体圆环，否则只剩中心圆 + 短齿、和太阳长得一样
        //（0.6.2 Xvfb 截图抓到：dock 底部两个太阳）。太阳只有一个
        // 中心圆（r4）+ 射线，齿轮是中心小圆（r3）+ 轮体圆环（r5.5）+ 齿。
        let gear_circles: Vec<f32> = segments(Icon::Settings)
            .iter()
            .filter_map(|s| match s {
                Segment::Circle { radius, .. } => Some(*radius),
                _ => None,
            })
            .collect();
        assert_eq!(gear_circles, vec![3.0, 5.5]);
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

    // ---- exec 标志（0.7.1，替换 0.7.0 的金钢蚂蚁）----

    #[test]
    fn exec_logo_segments_are_two_closed_polygons() {
        // 两个闭合填充多边形：`>` 六边形 + 下箭头七边形，
        // 顶点都在 24 网格内。
        let segs = exec_logo_segments();
        assert_eq!(segs.len(), 2);
        let mut counts = Vec::new();
        for seg in &segs {
            match seg {
                Segment::Polyline { points, closed } => {
                    assert!(*closed, "exec 标志的多边形必须是闭合的");
                    for pt in points {
                        assert!(in_grid(*pt), "exec 顶点越界：{pt:?}");
                    }
                    counts.push(points.len());
                }
                _ => panic!("exec 标志只应有闭合折线：{seg:?}"),
            }
        }
        assert_eq!(counts, vec![6, 7], "`>` 6 点、下箭头 7 点");
    }

    #[test]
    fn exec_logo_chevron_is_upper_left_arrow_is_lower_right() {
        // 照源图布局：`>` 包围盒中心在左上，箭头包围盒中心在右下。
        let segs = exec_logo_segments();
        let bbox_center = |seg: &Segment| match seg {
            Segment::Polyline { points, .. } => {
                let (mut min_x, mut max_x) = (f32::MAX, f32::MIN);
                let (mut min_y, mut max_y) = (f32::MAX, f32::MIN);
                for pt in points {
                    min_x = min_x.min(pt.x);
                    max_x = max_x.max(pt.x);
                    min_y = min_y.min(pt.y);
                    max_y = max_y.max(pt.y);
                }
                ((min_x + max_x) / 2.0, (min_y + max_y) / 2.0)
            }
            _ => unreachable!(),
        };
        let (cx0, cy0) = bbox_center(&segs[0]);
        let (cx1, cy1) = bbox_center(&segs[1]);
        assert!(cx0 < cx1, "`>` 应在箭头左边：{cx0} / {cx1}");
        assert!(cy0 < cy1, "`>` 应在箭头上边：{cy0} / {cy1}");
        // `>` 的顶点（最右点）和箭头的下顶点（最下点）对得上源图实测。
        let chevron_apex = match &segs[0] {
            Segment::Polyline { points, .. } => points
                .iter()
                .max_by(|a, b| a.x.partial_cmp(&b.x).unwrap())
                .copied()
                .unwrap(),
            _ => unreachable!(),
        };
        assert!((chevron_apex.x - 12.41).abs() < 1e-5);
        assert!((chevron_apex.y - 8.66).abs() < 1e-5);
        let arrow_tip = match &segs[1] {
            Segment::Polyline { points, .. } => points
                .iter()
                .max_by(|a, b| a.y.partial_cmp(&b.y).unwrap())
                .copied()
                .unwrap(),
            _ => unreachable!(),
        };
        assert!((arrow_tip.x - 16.65).abs() < 1e-5);
        assert!((arrow_tip.y - 21.08).abs() < 1e-5);
    }

    #[test]
    fn exec_logo_colors_are_fixed_not_theme() {
        // 颜色是写死的源图实测值，不跟主题文字色走：
        // 底 (9,9,9) 接近黑，绿 (0,254,82) 终端绿。
        assert_eq!(EXEC_BG, Color::from_rgb8(0x09, 0x09, 0x09));
        assert_eq!(EXEC_GREEN, Color::from_rgb8(0x00, 0xFE, 0x52));
        assert_ne!(EXEC_BG, Theme::Light.palette().text);
        assert_ne!(EXEC_GREEN, Theme::Light.palette().text);
    }

    #[test]
    fn exec_logo_element_constructs_at_sizes() {
        // 16px 小图标 / 40px dock 构造都不 panic。
        let _ = super::exec_logo::<()>(16.0);
        let _ = super::exec_logo::<()>(40.0);
    }
}
