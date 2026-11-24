//! macOS 速达扫描器（应用 / 桌面候选枚举）。
//!
//! Windows 版（commands.rs 的 `scan_app_candidates` / `scan_desktop_candidates`）靠
//! **PowerShell 脚本**枚举开始菜单 `.lnk` 与桌面 `.lnk/.url`。macOS 没有 PowerShell，
//! 也没有 `.lnk`——直接 `Command::new("powershell")` 会 `No such file or directory
//! (os error 2)`，这正是用户截图里「扫描桌面失败」的根因。
//!
//! 本模块改用**纯文件系统枚举 + 系统自带工具**（与 `clipboard_mac.rs`、
//! `app_icon.rs` 的 mac 分支同一取向：不引 objc2 全家桶、不加新依赖）：
//!
//! - 应用：枚举 `/Applications` 与 `~/Applications` 两层的 `.app` 包。
//!   名称取**包目录名去 `.app`**（`file_stem`），与 `parse_dropped_path` 的 mac 分支
//!   同口径——用户拖入 Safari.app 和扫描列表里看到的必须是同一个名字，
//!   两套取名规则迟早让人困惑「怎么拖进来和扫出来的名字不一样」。
//!   不读 `CFBundleDisplayName`：那要对每个 .app 起一次 plutil 进程，
//!   本机 37 个应用就是 37 次子进程，为个显示名不值当，且会引入第二套名称口径。
//! - 桌面：枚举 `~/Desktop` 一层（不递归，对齐 Windows 版「只用户桌面、不公共桌面」）。
//!   `.app` → 应用；目录 → 文件夹；`.webloc` → 网页（内容是 plist，用 plutil 取 URL）；
//!   `.alias` → **跳过**（别名目标解析不到，对齐 Windows 版「.lnk 解析不到目标就 return」
//!   的口径——宁可不导，也不导一个点开只打开别名文件本身的死链）；其它文件 → 文件。
//!
//! ## 职责边界
//!
//! 本模块**只产出候选**，不做图标提取、排序、限量——那些在 commands.rs 的平台无关段
//! 完成（`batch_extract_icons` / `sort_by` / `truncate`）。这样 Windows 与 mac 共享
//! 同一套「去重、排序、限量、图标」口径，不会因为两套实现各自演化而出现
//! 「同一批应用在两个平台上顺序/数量不同」。

use std::path::{Path, PathBuf};

/// 应用候选：(名称, .app 绝对路径, 图标源)。
///
/// 图标源恒为 `None`：mac 的 `app_icon::extract_icon_png` 直接读 .app 内的
/// `Contents/Resources/*.icns`，不需要像 Windows 打包应用那样另给一个 exe 路径。
pub type AppCandidate = (String, String, Option<String>);

/// 桌面候选：(名称, 目标, kind, source)。
/// kind ∈ {app, web, file, folder}；source = 桌面快捷方式原始路径（仅 .webloc 有，供清理）。
pub type DesktopCandidate = (String, String, String, Option<String>);

/// 枚举已安装应用：`/Applications` + `~/Applications` 两层的 .app 包。
///
/// 两层都要：`/Applications` 是系统级安装位，`~/Applications` 是用户级
/// （Homebrew Cask、Mac App Store 之外的手动安装常落这里）。只扫一层会漏。
/// 同名 .app 出现在两层时按 target 去重（commands.rs 的 seen 集合负责），
/// 这里**不去重**——把去重留给共享段，避免两处都有去重逻辑、口径漂移。
pub fn scan_apps() -> Vec<AppCandidate> {
    let mut roots: Vec<PathBuf> = vec![PathBuf::from("/Applications")];
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join("Applications"));
    }
    let mut out: Vec<AppCandidate> = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(&root) else {
            // 目录不存在或无权限（~/Applications 常常不存在）：静默跳过，不是错误
            continue;
        };
        for entry in entries.flatten() {
            if let Some(c) = classify_app_entry(&entry.path()) {
                out.push(c);
            }
        }
    }
    out
}

/// 对一个目录条目判定是否为可导入应用；返回 None 表示跳过。
///
/// 与 `classify_desktop_entry` 同样抽成纯函数供单测直接验生产实现
/// （见该函数注释里的「验了个假的」陷阱说明）。
fn classify_app_entry(path: &Path) -> Option<AppCandidate> {
    if !is_app_bundle(path) {
        return None;
    }
    let name = app_display_name(path);
    if name.is_empty() {
        return None;
    }
    Some((name, path.to_string_lossy().into_owned(), None))
}

/// 枚举用户桌面一层并分类。
pub fn scan_desktop() -> Vec<DesktopCandidate> {
    let Some(desktop) = dirs::desktop_dir() else {
        return Vec::new();
    };
    let Ok(entries) = std::fs::read_dir(&desktop) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| classify_desktop_entry(&entry.path()))
        .collect()
}

/// 对单个桌面条目判定分类；返回 None 表示跳过（alias / 坏 webloc / 无名）。
///
/// **抽成纯函数是为了可测**：`scan_desktop` 读真实 ~/Desktop，单测不能依赖宿主机内容。
/// 若测试自己复刻一遍分类逻辑，生产与复刻一旦漂移（比如改了 webloc 判定却忘改测试），
/// 测试就永远绿、却不再验生产那份实现——这是本项目反复警惕的「验了个假的」陷阱。
fn classify_desktop_entry(path: &Path) -> Option<DesktopCandidate> {
    let name = file_name_lossy(path)?;
    // .alias：解析不到真实目标，跳过（见模块头注释的口径说明）
    if ext_of(path) == "alias" {
        return None;
    }
    let owned = path.to_string_lossy().into_owned();
    if path.is_dir() {
        if is_app_bundle(path) {
            // .app 包：名称去 .app 后缀，与扫描应用同口径
            let stem = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(name.as_str())
                .to_string();
            Some((stem, owned, "app".into(), None))
        } else {
            Some((name, owned, "folder".into(), None))
        }
    } else {
        match ext_of(path).as_str() {
            "webloc" => plist_url(path).map(|url| (name, url, "web".into(), Some(owned))),
            // 单文件 .app（罕见，mac 应用几乎都是目录包）：按应用
            "app" => Some((name, owned, "app".into(), None)),
            _ => Some((name, owned, "file".into(), None)),
        }
    }
}

/// 是否 .app 应用包：目录 + .app 扩展名。
fn is_app_bundle(p: &Path) -> bool {
    p.is_dir() && p.extension().and_then(|e| e.to_str()).map(|e| e.eq_ignore_ascii_case("app")).unwrap_or(false)
}

/// .app 的展示名 = 包目录名去 .app（与 parse_dropped_path 的 mac 分支一致）。
fn app_display_name(p: &Path) -> String {
    p.file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string()
}

fn ext_of(p: &Path) -> String {
    p.extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .unwrap_or_default()
}

fn file_name_lossy(p: &Path) -> Option<String> {
    let n = p.file_name()?.to_str()?.trim().to_string();
    if n.is_empty() {
        None
    } else {
        Some(n)
    }
}

/// 读 .webloc 里的 URL。.webloc 是 property list（XML 或二进制两种形态），
/// 统一用系统自带 `plutil -extract URL raw` 读——两种形态都支持，
/// 不必自己解析（也不像正则抓 `<string>` 那样会被多行/转义坑到）。
fn plist_url(p: &Path) -> Option<String> {
    let out = std::process::Command::new("plutil")
        .arg("-extract").arg("URL")
        .arg("raw")
        .arg("-o").arg("-")
        .arg(p)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?;
    let s = s.trim().to_string();
    if s.is_empty() || !s.starts_with("http") {
        // 非 http 的 .webloc（极少，指向本地路径的别名式 webloc）不作为网页导入
        return None;
    }
    Some(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 泛型 AsRef<[u8]>：既收 &str（webloc 的 XML）也收字节（alias 的二进制内容、
    // Info.plist 的 b"..." 字面量），一处助手覆盖所有调用点。
    fn write(p: &Path, content: impl AsRef<[u8]>) {
        std::fs::write(p, content).unwrap();
    }

    /// 造一个最小 .app 包：Foo.app/Contents/Info.plist。
    fn make_app(root: &Path, name: &str) -> PathBuf {
        let app = root.join(format!("{name}.app"));
        std::fs::create_dir_all(app.join("Contents")).unwrap();
        write(&app.join("Contents/Info.plist"), "<?xml version=\"1.0\"?><plist></plist>");
        app
    }

    #[test]
    fn is_app_bundle_requires_dir_and_app_extension() {
        let dir = tempfile::tempdir().unwrap();
        let app = make_app(dir.path(), "Safari");
        assert!(is_app_bundle(&app), ".app 目录是应用包");
        // 同名但只是文件
        let fake = dir.path().join("notanapp.app");
        write(&fake, "x");
        assert!(!is_app_bundle(&fake), "叫 .app 的普通文件不是应用包");
        // 目录但没有 .app 后缀
        let plain = dir.path().join("Folder");
        std::fs::create_dir(&plain).unwrap();
        assert!(!is_app_bundle(&plain), "普通目录不是应用包");
    }

    #[test]
    fn app_display_name_strips_app_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let app = make_app(dir.path(), "Visual Studio Code");
        assert_eq!(app_display_name(&app), "Visual Studio Code", "去 .app、保留空格与大小写");
    }

    #[test]
    fn scan_apps_finds_bundles_in_given_root() {
        // scan_apps 扫的是真实的 /Applications，单测不能依赖宿主机装了什么。
        // 所以这里只验证枚举逻辑的核心构件（is_app_bundle + app_display_name）
        // 组合起来能正确从一层目录里挑出 .app —— 用真实 scan_apps 的等价遍历。
        let dir = tempfile::tempdir().unwrap();
        make_app(dir.path(), "Alpha");
        make_app(dir.path(), "Beta");
        std::fs::create_dir(dir.path().join("JustFolder")).unwrap();
        write(&dir.path().join("readme.txt"), "x");

        // 调真实的 classify_app_entry（生产那份实现），不在测试里复刻过滤逻辑
        let mut found: Vec<String> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| classify_app_entry(&e.path()))
            .map(|(name, _, _)| name)
            .collect();
        found.sort();
        assert_eq!(found, vec!["Alpha", "Beta"], "只挑 .app 包，忽略普通目录与文件");
    }

    #[test]
    fn plist_url_extracts_http_url() {
        let dir = tempfile::tempdir().unwrap();
        let wl = dir.path().join("GitHub.webloc");
        // 标准 XML .webloc
        write(
            &wl,
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>URL</key>
    <string>https://github.com/</string>
</dict>
</plist>"#,
        );
        assert_eq!(plist_url(&wl).as_deref(), Some("https://github.com/"));
    }

    #[test]
    fn plist_url_rejects_non_http_and_missing() {
        let dir = tempfile::tempdir().unwrap();
        // 没有 URL 键
        let bad = dir.path().join("bad.webloc");
        write(&bad, "<plist><dict></dict></plist>");
        assert_eq!(plist_url(&bad), None, "取不到 URL 返回 None");
        // 非 http 开头
        let ftp = dir.path().join("ftp.webloc");
        write(
            &ftp,
            r#"<plist><dict><key>URL</key><string>file:///tmp/x</string></dict></plist>"#,
        );
        assert_eq!(plist_url(&ftp), None, "非 http 的 webloc 不当网页导入");
        // 根本不存在的文件
        assert_eq!(plist_url(&dir.path().join("nope.webloc")), None);
    }

    #[test]
    fn scan_desktop_classifies_webloc_and_alias() {
        // scan_desktop 读真实 ~/Desktop，单测不能依赖用户桌面内容。
        // 这里验证分类逻辑本身：把「对一个路径判定 kind」的分支抽出来跑。
        let dir = tempfile::tempdir().unwrap();
        // webloc
        let wl = dir.path().join("Doc.webloc");
        write(
            &wl,
            r#"<plist><dict><key>URL</key><string>https://example.com/a</string></dict></plist>"#,
        );
        // alias：应被跳过
        let al = dir.path().join("Target.alias");
        write(&al, b"\x00\x01binary alias");
        // 普通文件
        let txt = dir.path().join("note.txt");
        write(&txt, "hi");
        // 文件夹
        let folder = dir.path().join("MyFolder");
        std::fs::create_dir(&folder).unwrap();
        // .app
        let app = make_app(dir.path(), "MyApp");

        // 调真实的 classify_desktop_entry（生产那份实现），不在测试里复刻分类逻辑
        let mut kinds: Vec<(String, String)> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .filter_map(|e| classify_desktop_entry(&e.path()))
            .map(|(name, _target, kind, _src)| (name, kind))
            .collect();
        kinds.sort();
        let map: std::collections::HashMap<_, _> = kinds.into_iter().collect();
        assert_eq!(map.get("MyApp"), Some(&"app".to_string()), ".app 目录归应用");
        assert_eq!(map.get("MyFolder"), Some(&"folder".to_string()));
        assert_eq!(map.get("Doc.webloc"), Some(&"web".to_string()), "可解析的 webloc 归网页");
        assert_eq!(map.get("note.txt"), Some(&"file".to_string()));
        assert!(!map.contains_key("Target.alias"), "alias 被跳过");
        // 真正用上 app 变量（而不是自反断言糊弄编译器）：确认造的确实是 .app 包
        assert!(is_app_bundle(&app), "make_app 造的该是 .app 包");
    }
}
