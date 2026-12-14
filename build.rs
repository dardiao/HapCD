//! Windows 上把 assets/icon.ico 嵌进 exe：文件管理器、任务栏、桌面快捷方式
//! 就显示程序图标了（不然 exe 只有个默认图标）。
//! 只在 Windows 目标上生效；其它平台什么都不做。
//! 需要 Windows SDK 的 rc.exe（资源编译器）；找不到就只警告，不让编译失败。
fn main() {
    // icon.ico 一变就重跑嵌图标（0.8.11）：不写这行的话 Cargo 只按默认
    // 规则判断重跑，换了图标 exe 里可能还嵌着旧的。
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winres::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    if let Err(e) = res.compile() {
        println!(
            "cargo:warning=嵌图标失败：{}，exe 将没有图标（需要 Windows SDK 的 rc.exe）",
            e
        );
    }
}
