//! 远程文件编辑的纯逻辑（0.11.2）：冲突默认动作、大小上限、
//! 默认本地目录解析、外部编辑器探测、远程变更判定。
//! 行为学 Navop 的 SFTP 两菜单，代码自写。

use std::path::PathBuf;

/// 冲突提问的默认推荐动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictDefault {
    /// 文件夹：合并（保留已有、同名文件再逐个问）；文件：覆盖。
    Proceed,
    Skip,
}

pub fn conflict_default(is_dir: bool, folder_merge: bool, file_overwrite: bool) -> ConflictDefault {
    let proceed = if is_dir { folder_merge } else { file_overwrite };
    if proceed {
        ConflictDefault::Proceed
    } else {
        ConflictDefault::Skip
    }
}

/// 可编辑大小上限（字节）：设置钳在 1–1024 MiB。
pub fn editor_cap_bytes(max_mib: u32) -> u64 {
    u64::from(max_mib.clamp(1, 1024)) * 1024 * 1024
}

pub fn within_editor_cap(size: u64, max_mib: u32) -> bool {
    size <= editor_cap_bytes(max_mib)
}

/// 解析默认本地文件夹：空 = 家目录；`~` 前缀展开；路径不存在或
/// 不是目录时回退家目录并报一句提示（第二返回值）。
pub fn resolve_default_local_dir(setting: &str, home: &std::path::Path) -> (PathBuf, Option<String>) {
    let raw = setting.trim();
    if raw.is_empty() {
        return (home.to_path_buf(), None);
    }
    let expanded = if raw == "~" {
        home.to_path_buf()
    } else if let Some(rest) = raw.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_dir() {
        (expanded, None)
    } else {
        (
            home.to_path_buf(),
            Some(format!(
                "默认本地文件夹 {} 不存在，已回退家目录。",
                expanded.display()
            )),
        )
    }
}

/// 远程文件在打开后是否被改过：大小或 mtime 任一变化即算改过；
/// 打开时没有 mtime 记录时只比大小。
pub fn remote_changed(
    orig_size: u64,
    orig_mtime: Option<u32>,
    now_size: u64,
    now_mtime: Option<u32>,
) -> bool {
    orig_size != now_size
        || matches!((orig_mtime, now_mtime), (Some(a), Some(b)) if a != b)
}

pub fn is_image_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    [
        ".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp", ".svg", ".ico", ".tiff",
    ]
    .iter()
    .any(|ext| lower.ends_with(ext))
}

/// 已知外部编辑器：(显示名, macOS 应用名, PATH 命令名)。
pub const KNOWN_EDITORS: &[(&str, &str, &str)] = &[
    ("VS Code", "Visual Studio Code", "code"),
    ("Cursor", "Cursor", "cursor"),
    ("Sublime Text", "Sublime Text", "subl"),
    ("Zed", "Zed", "zed"),
    ("TextEdit", "TextEdit", ""),
    ("记事本", "", "notepad"),
];

/// 从「哪些已探测到」拼下拉选项：无偏好恒在首位，只列探测到的。
pub fn editor_options(detected: &[bool]) -> Vec<String> {
    let mut out = vec!["无偏好".to_string()];
    for (i, (name, _, _)) in KNOWN_EDITORS.iter().enumerate() {
        if detected.get(i).copied().unwrap_or(false) {
            out.push((*name).to_string());
        }
    }
    out
}

/// 探测本机装了哪些已知编辑器：macOS 查 /Applications 应用包，
/// 其它平台查 PATH 命令是否存在。
pub fn detect_editors() -> Vec<bool> {
    KNOWN_EDITORS
        .iter()
        .map(|(_, app, cmd)| {
            if cfg!(target_os = "macos") && !app.is_empty() {
                std::path::Path::new(&format!("/Applications/{app}.app")).exists()
                    || std::env::var("HOME").is_ok_and(|h| {
                        std::path::Path::new(&format!("{h}/Applications/{app}.app")).exists()
                    })
                    || (!cmd.is_empty() && command_on_path(cmd))
            } else {
                !cmd.is_empty() && command_on_path(cmd)
            }
        })
        .collect()
}

fn command_on_path(cmd: &str) -> bool {
    let Some(paths) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&paths).any(|dir| {
        dir.join(cmd).is_file()
            || dir.join(format!("{cmd}.exe")).is_file()
            || dir.join(format!("{cmd}.cmd")).is_file()
    })
}

/// 用外部编辑器打开本地文件：无偏好/未知 = 系统默认打开；
/// macOS 用 `open -a <应用>`，其它平台跑 PATH 命令。
pub fn open_external(editor: &str, path: &std::path::Path) -> Result<(), String> {
    let known = KNOWN_EDITORS.iter().find(|(name, _, _)| *name == editor);
    let mut command = match known {
        Some((_, app, _)) if cfg!(target_os = "macos") && !app.is_empty() => {
            let mut c = std::process::Command::new("open");
            c.arg("-a").arg(app).arg(path);
            c
        }
        Some((_, _, cmd)) if !cmd.is_empty() => {
            let mut c = std::process::Command::new(cmd);
            c.arg(path);
            c
        }
        _ => {
            #[cfg(target_os = "macos")]
            let mut c = std::process::Command::new("open");
            #[cfg(target_os = "windows")]
            let mut c = std::process::Command::new("cmd");
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let mut c = std::process::Command::new("xdg-open");
            #[cfg(target_os = "windows")]
            c.args(["/C", "start", ""]);
            c.arg(path);
            c
        }
    };
    command
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("打开外部编辑器失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conflict_defaults_follow_toggles() {
        assert_eq!(conflict_default(true, true, false), ConflictDefault::Proceed);
        assert_eq!(conflict_default(true, false, true), ConflictDefault::Skip);
        assert_eq!(conflict_default(false, false, true), ConflictDefault::Proceed);
        assert_eq!(conflict_default(false, true, false), ConflictDefault::Skip);
    }

    #[test]
    fn editor_cap_clamps_and_compares() {
        assert_eq!(editor_cap_bytes(10), 10 * 1024 * 1024);
        assert_eq!(editor_cap_bytes(0), 1024 * 1024);
        assert_eq!(editor_cap_bytes(99999), 1024 * 1024 * 1024);
        assert!(within_editor_cap(10 * 1024 * 1024, 10));
        assert!(!within_editor_cap(10 * 1024 * 1024 + 1, 10));
    }

    #[test]
    fn default_local_dir_resolves_and_falls_back() {
        let home = std::env::temp_dir();
        let (dir, hint) = resolve_default_local_dir("", &home);
        assert_eq!(dir, home);
        assert!(hint.is_none());
        let (dir, hint) = resolve_default_local_dir("~", &home);
        assert_eq!(dir, home);
        assert!(hint.is_none());
        let missing = home.join("hapcd-no-such-dir-0112");
        let (dir, hint) = resolve_default_local_dir(&missing.to_string_lossy(), &home);
        assert_eq!(dir, home);
        assert!(hint.is_some());
        let (dir, _) = resolve_default_local_dir(&home.to_string_lossy(), &home);
        assert_eq!(dir, home);
    }

    #[test]
    fn remote_changed_compares_size_and_mtime() {
        assert!(!remote_changed(10, Some(100), 10, Some(100)));
        assert!(remote_changed(10, Some(100), 11, Some(100)));
        assert!(remote_changed(10, Some(100), 10, Some(101)));
        assert!(!remote_changed(10, None, 10, Some(101)));
        assert!(remote_changed(10, None, 9, None));
    }

    #[test]
    fn editor_options_lists_only_detected() {
        let opts = editor_options(&[true, false, true, false, false, false]);
        assert_eq!(opts, ["无偏好", "VS Code", "Sublime Text"]);
        assert_eq!(editor_options(&[]), ["无偏好"]);
        assert!(is_image_name("a.PNG") && is_image_name("b.jpeg"));
        assert!(!is_image_name("c.txt"));
    }
}
