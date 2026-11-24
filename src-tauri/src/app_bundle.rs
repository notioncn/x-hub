//! .app 应用包枚举（非 Windows 平台：macOS，Linux 的 AppImage/flatpak 形态同目录约定时亦可复用）。
//!
//! ## 为什么存在这个模块
//!
//! 同一套「在标准应用目录下找出哪些路径是 .app 包」的遍历，原先在两处各写了一遍：
//!
//! - `browsers.rs` 的非 Windows 分支（找已安装浏览器）
//! - `scanner_mac.rs`（速达「扫描已安装应用」）
//!
//! 两份骨架都是「建 roots → read_dir → 判 `is_dir && extension=="app"` → 收集」，
//! 只有 roots 与后续处理不同。**重复的代价不是多二十行，而是判定口径会分叉**：
//! 一处内联写 `path.extension() == Some("app")`（大小写敏感）、另一处写
//! `eq_ignore_ascii_case("app")`（不敏感）——同一个 .app 目录在两个功能里
//! 一个看得见一个看不见，而这种差异不报错、只让人困惑。合到这里，判定只有一份。
//!
//! ## 刻意不共享的部分（别在这里"统一"掉）
//!
//! 1. **显示名口径**：`browsers.rs` 取 `CFBundleDisplayName`/`CFBundleName`
//!    （浏览器下拉里用户期望看到 "Google Chrome" 这种产品名）；速达取包目录名去 .app
//!    （与 `parse_dropped_path` 的 mac 分支同口径——用户拖进来和扫出来的必须是同一个名字）。
//!    两者大多数情况相同，少数应用不同（如 `Visual Studio Code.app` 的显示名是 "Code"）。
//!    **这是两个不同产品语境下的有意选择，不是遗漏**；要统一得连拖入解析一起改，
//!    那是三处联动，不在本模块职责内。
//! 2. **用途判定**：浏览器要看 `CFBundleURLTypes` 里有没有 http scheme，
//!    需要解析 Info.plist；速达只要「是个应用包」。plutil 读取与并行调度留在各自调用方
//!    （速达根本不读 plist，把并行搬进共享层对它纯属负担）。
//! 3. **去重**：多 roots 可能撞名（同名 .app 出现在 /Applications 与 ~/Applications）。
//!    本模块**不去重**，交给调用方的共享收尾段（`finalize_apps` / browsers 自己的 seen），
//!    避免两处都有去重逻辑、口径漂移。
//!
//! ## 平台门控
//!
//! 用 `not(target_os = "windows")` 而不是 `target_os = "macos"`，与 `browsers.rs`
//! 既有的门控一致（上游有 `feat/linux-support` 分支，那边也走 .app 目录枚举）。

use std::path::{Path, PathBuf};

/// 是否 .app 应用包：**目录** + `.app` 扩展名（大小写不敏感）。
///
/// 两个条件缺一不可：只判扩展名会把「叫 Foo.app 的普通文件」当应用包
/// （用户从压缩包里解出来的残缺文件、下载残留都可能长这样），
/// 点不开还留在列表里；只判目录会把普通目录当应用包。
///
/// 大小写不敏感是**收紧**而非放松：macOS 默认文件系统大小写不敏感，
/// `Foo.APP` 与 `Foo.app` 指向同一目录，严格小写比较会漏掉它。
pub fn is_app_bundle(p: &Path) -> bool {
    p.is_dir()
        && p.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("app"))
            .unwrap_or(false)
}

/// 标准应用目录：`/Applications` + `/System/Applications`（可选）+ `~/Applications`。
///
/// `include_system` 是**有意的分歧点**而不是开关懒人化：
/// - 浏览器检测要含 `/System/Applications` —— Safari 就在那里，漏了就找不到系统浏览器。
/// - 速达「扫描已安装应用」不含 —— 那里是系统设置/磁盘工具/终端等约三十个用户不会
///   放进一键启动的东西，混进来只会淹没列表。速达要 Safari 的话，
///   用户可以走拖入或手动添加（`parse_dropped_path` 的 mac 分支已支持 .app）。
///
/// `~/Applications` 两边走都带：Homebrew Cask 与手动安装常落这里。
pub fn app_roots(include_system: bool) -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = vec![PathBuf::from("/Applications")];
    if include_system {
        roots.push(PathBuf::from("/System/Applications"));
    }
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join("Applications"));
    }
    roots
}

/// 枚举给定 roots 下的 .app 包路径。
///
/// 目录不存在或无权限（`~/Applications` 常常不存在）静默跳过——那不是错误，
/// 与 `browsers.rs` 既有行为一致。返回顺序是文件系统顺序，
/// **排序与限量由调用方的共享收尾段做**，本模块不越权。
pub fn enumerate_app_bundles(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if is_app_bundle(&path) {
                out.push(path);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个最小 .app 包：Foo.app/Contents/Info.plist。
    fn make_app(root: &Path, name: &str) -> PathBuf {
        let app = root.join(format!("{name}.app"));
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        std::fs::write(
            app.join("Contents/Info.plist"),
            "<?xml version=\"1.0\"?><plist></plist>",
        )
        .unwrap();
        app
    }

    /// 判定条件缺一不可：目录 + .app 扩展名。
    #[test]
    fn is_app_bundle_requires_dir_and_app_extension() {
        let dir = tempfile::tempdir().unwrap();
        assert!(is_app_bundle(&make_app(dir.path(), "Safari")), ".app 目录是应用包");

        // 叫 .app 的普通文件（下载残留 / 解坏的压缩包）不是应用包
        let fake = dir.path().join("notanapp.app");
        std::fs::write(&fake, "x").unwrap();
        assert!(!is_app_bundle(&fake), "普通文件即使叫 .app 也不算");

        // 普通目录不算
        let plain = dir.path().join("Folder");
        std::fs::create_dir(&plain).unwrap();
        assert!(!is_app_bundle(&plain), "没有 .app 后缀的目录不算");

        // 无后缀 / 空路径不 panic
        assert!(!is_app_bundle(Path::new("/nonexistent/whatever")));
    }

    /// 大小写不敏感：macOS 默认文件系统大小写不敏感，`.APP` 与 `.app` 同一目录。
    #[test]
    fn is_app_bundle_accepts_uppercase_extension() {
        let dir = tempfile::tempdir().unwrap();
        let upper = dir.path().join("Tool.APP");
        std::fs::create_dir_all(&upper).unwrap();
        assert!(is_app_bundle(&upper), "大写扩展名也该认出（严格小写会漏）");
    }

    #[test]
    fn app_roots_toggles_system_root_only() {
        let with_sys = app_roots(true);
        let without = app_roots(false);
        assert!(with_sys.contains(&PathBuf::from("/Applications")));
        assert!(with_sys.contains(&PathBuf::from("/System/Applications")),
            "浏览器检测必须能看到 Safari 所在的系统目录");
        assert!(!without.contains(&PathBuf::from("/System/Applications")),
            "速达不该把系统工具混进一键启动列表");
        assert!(without.contains(&PathBuf::from("/Applications")));
        // ~/Applications 两边走都带（Homebrew Cask / 手动安装落点）
        if let Some(home) = dirs::home_dir() {
            let user_apps = home.join("Applications");
            assert!(with_sys.contains(&user_apps));
            assert!(without.contains(&user_apps));
        }
    }

    /// 枚举只挑 .app 包，忽略普通目录与文件；不存在的 root 静默跳过。
    #[test]
    fn enumerate_picks_only_bundles() {
        let dir = tempfile::tempdir().unwrap();
        make_app(dir.path(), "Alpha");
        make_app(dir.path(), "Beta");
        std::fs::create_dir(dir.path().join("JustFolder")).unwrap();
        std::fs::write(dir.path().join("readme.txt"), "x").unwrap();

        // 不存在的 root 混在里面也不该报错或影响结果
        let missing = dir.path().join("NoSuchRoot");
        let mut found = enumerate_app_bundles(&[dir.path().to_path_buf(), missing]);
        found.sort();
        let names: Vec<String> = found
            .iter()
            .map(|p| p.file_stem().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["Alpha", "Beta"], "只挑 .app 包；缺失 root 静默跳过");
    }

    /// 枚举**不去重**：多 roots 撞名时交给调用方的共享收尾段处理，
    /// 否则两处各有一套去重、口径迟早漂。
    #[test]
    fn enumerate_does_not_dedupe_across_roots() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        make_app(a.path(), "Same");
        make_app(b.path(), "Same");
        let found = enumerate_app_bundles(&[a.path().to_path_buf(), b.path().to_path_buf()]);
        assert_eq!(found.len(), 2, "两个 root 各出一条，去重留给调用方");
    }
}
