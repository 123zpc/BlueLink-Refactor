use crate::ServiceError;
use std::path::Path;

/// 「打开文件」的处置分类（v2.6.2，#9 安全定版）：打开一律是**查看**
/// 语义，绝不允许点一下就把脚本/程序跑起来。老版一律走系统默认
/// 打开，Windows 上 .py 的默认 verb 就是解释器执行——超 10MB 的
/// 脚本点「打开」被直接运行（v2.6.1 验后 #9 实锤）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenClass {
    /// 文本/代码/脚本：内置查看器（只看不跑，任意大小降级打开）。
    Viewer,
    /// 二进制可执行类：只在文件夹中显示，永不系统打开。
    Reveal,
    /// 其余文档/媒体类：系统默认程序打开（查看语义成立的格式）。
    System,
}

/// 按扩展名分类（小写比较）。处置对照表同步写在发布说明里。
pub fn classify_open(name: &str) -> OpenClass {
    // 先取末段文件名（同时兼容 / 与 \），防止上层目录名含点被误拆成扩展名。
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let lower_base = base.to_ascii_lowercase();
    // 无扩展名或点开头但众所周知的文本文件：先精确匹配，避免落进 System 或误判。
    const PLAIN_TEXT_NAMES: &[&str] = &[
        ".bashrc",
        ".zshrc",
        ".profile",
        ".gitignore",
        ".gitattributes",
        ".editorconfig",
        ".env",
        "dockerfile",
        "makefile",
        "license",
        "readme",
        "changelog",
        "authors",
        "todo",
    ];
    if PLAIN_TEXT_NAMES.contains(&lower_base.as_str()) {
        return OpenClass::Viewer;
    }
    // 只有文件名中真实存在点且非首字符时才提取扩展名：
    // 避免无点文件名/目录名（如 "log"、"go"、"sh"、"exe"）被误当成扩展名。
    let ext = match lower_base.rsplit_once('.') {
        Some((stem, e)) if !stem.is_empty() && !e.is_empty() => e,
        _ => "",
    };
    // 文本/代码/脚本（含 bat/cmd/ps1/sh 等脚本）：查看器只读渲染
    const TEXT_EXTS: &[&str] = &[
        "txt",
        "log",
        "md",
        "markdown",
        "rs",
        "py",
        "js",
        "ts",
        "tsx",
        "jsx",
        "java",
        "c",
        "h",
        "cpp",
        "hpp",
        "cc",
        "cs",
        "go",
        "rb",
        "pl",
        "php",
        "lua",
        "swift",
        "kt",
        "scala",
        "sh",
        "bash",
        "zsh",
        "bat",
        "cmd",
        "ps1",
        "psm1",
        "vbs",
        "sql",
        "ms",
        "json",
        "jsonl",
        "toml",
        "yaml",
        "yml",
        "xml",
        "html",
        "htm",
        "css",
        "scss",
        "vue",
        "ini",
        "cfg",
        "conf",
        "csv",
        "tsv",
        "env",
        "gitignore",
        "dockerfile",
        "makefile",
        "gradle",
        "properties",
        "r",
        "m",
        "mm",
        "asm",
        "s",
        "dart",
        "ex",
        "exs",
        "erl",
        "hs",
        "clj",
        "groovy",
    ];
    // 二进制可执行/安装包/快捷方式：只定位显示，永不打开
    const EXEC_EXTS: &[&str] = &[
        "exe", "msi", "com", "scr", "cpl", "dll", "sys", "drv", "ocx", "jar", "apk", "ipa", "dmg",
        "pkg", "deb", "rpm", "appimage", "run", "bin", "lnk", "url", "app", "gadget", "msc", "reg",
        "jse", "wsf", "wsh", "vbe", "pif",
    ];
    if TEXT_EXTS.contains(&ext) {
        OpenClass::Viewer
    } else if EXEC_EXTS.contains(&ext) {
        OpenClass::Reveal
    } else {
        OpenClass::System
    }
}

/// 打开文件的实际结果：调用方据此决定是走内置查看器还是已处理完。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenOutcome {
    /// 应由内置查看器打开（命令层转告前端）。
    Viewer,
    /// 已处理（系统打开或文件夹定位）。
    Done,
}

/// 将本地路径清洗为 Windows `explorer.exe` 可识别的形态：
/// 1. 剥离 `std::fs::canonicalize` 产生的 `\\?\` / `\\?\UNC\` 逐字前缀（explorer 不认 `\\?\`）；
/// 2. 统一将正斜杠 `/` 转为反斜杠 `\`（explorer 遇正斜杠会静默打开「文档」）。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn normalize_windows_local_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw.into_owned()
    };
    stripped.replace('/', "\\")
}

/// 构造 Windows `explorer.exe` 的 `/select,"<path>"` 原始命令行参数：
/// Rust 标准库 `Command::arg` 会在参数含空格时把整段包成 `"/select,C:\a b\f.png"`，
/// 而 `explorer.exe` 只认 `/select,"C:\a b\f.png"`（整段加引号时会忽略 `/select` 并跳到「文档」）。
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub(crate) fn windows_explorer_select_raw_arg(path: &Path) -> Result<String, ServiceError> {
    let cleaned = normalize_windows_local_path(path);
    if cleaned.contains('"') {
        return Err(ServiceError::Other("路径包含非法引号字符，无法定位".into()));
    }
    Ok(format!("/select,\"{cleaned}\""))
}

/// 在系统文件管理器中直接打开文件夹（不经过扩展名分类，避免名为 `log`/`todo`/`*.txt` 的文件夹失效）。
pub fn open_dir(dir: &Path) -> Result<(), ServiceError> {
    if !dir.is_dir() {
        return Err(ServiceError::Other("目录不存在或不是文件夹".into()));
    }
    open_local_with_system(dir)
}

/// 打开文件（#9 定版）：文本/脚本 → 返回 Viewer 交内置查看器；
/// 可执行类（含 macOS `.app` 包目录）→ 只在文件夹中定位；其余 → 系统默认程序。
/// 任何路径下都不会以默认 verb 打开脚本/可执行文件。
pub fn open_file(path: &Path) -> Result<OpenOutcome, ServiceError> {
    if !path.exists() {
        return Err(ServiceError::Other("文件不存在，无法打开".into()));
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    match classify_open(&name) {
        OpenClass::Reveal => {
            reveal_file(path)?;
            Ok(OpenOutcome::Done)
        }
        OpenClass::Viewer if !path.is_dir() => Ok(OpenOutcome::Viewer),
        OpenClass::Viewer => {
            // 显式目录若误经 open_file 进来，直接按文件夹打开，不落空
            open_local_with_system(path)?;
            Ok(OpenOutcome::Done)
        }
        OpenClass::System => {
            open_local_with_system(path)?;
            Ok(OpenOutcome::Done)
        }
    }
}

/// 用系统默认程序打开本地文件或目录（Windows 侧做路径清洗，防止 `/` 或 `\\?\` 让 explorer 失效）。
fn open_local_with_system(path: &Path) -> Result<(), ServiceError> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(normalize_windows_local_path(path));
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(path);
        c
    };
    cmd.spawn()?;
    Ok(())
}

/// 用系统默认浏览器打开网址（设置页「项目」地址点击用）。
/// 只放行 http/https，防前端误传本地路径或协议被当成文件打开。
pub fn open_url(url: &str) -> Result<(), ServiceError> {
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        return Err(ServiceError::Other("只允许打开 http/https 网址".into()));
    }
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(url);
        c
    };
    #[cfg(target_os = "macos")]
    let mut cmd = {
        let mut c = std::process::Command::new("open");
        c.arg(url);
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = {
        let mut c = std::process::Command::new("xdg-open");
        c.arg(url);
        c
    };
    cmd.spawn()?;
    Ok(())
}

/// 在系统文件管理器中定位文件（文件菜单「打开文件位置」）。
pub fn reveal_file(path: &Path) -> Result<(), ServiceError> {
    if !path.exists() {
        return Err(ServiceError::Other("文件不存在，无法打开所在位置".into()));
    }
    // 各平台定位文件的方式不同，统一收成一个结果返回（不用 return，避免平台分支触发 needless_return）
    #[cfg(target_os = "windows")]
    let result = {
        use std::os::windows::process::CommandExt;
        // explorer 对 /select 要求仅路径部分加引号（/select,"C:\a b\f.png"），
        // 必须用 raw_arg 避免 Command::arg 把整段套引号导致打开「文档」。
        let raw = windows_explorer_select_raw_arg(path)?;
        let _ = std::process::Command::new("explorer")
            .raw_arg(raw)
            .spawn()?;
        Ok(())
    };
    #[cfg(target_os = "macos")]
    let result = {
        std::process::Command::new("open")
            .arg("-R")
            .arg(path)
            .spawn()?;
        Ok(())
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let result = {
        let dir = if path.is_dir() {
            path
        } else {
            path.parent().unwrap_or(path)
        };
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
        Ok(())
    };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_open_正确区分无点名与扩展名() {
        assert_eq!(classify_open("log"), OpenClass::System);
        assert_eq!(classify_open("exe"), OpenClass::System);
        assert_eq!(classify_open("C:\\foo.py\\archive"), OpenClass::System);
        assert_eq!(classify_open("C:\\foo.py\\README"), OpenClass::Viewer);
        assert_eq!(classify_open("Dockerfile"), OpenClass::Viewer);
        assert_eq!(classify_open("Makefile"), OpenClass::Viewer);
        assert_eq!(classify_open(".env"), OpenClass::Viewer);
        assert_eq!(classify_open(".gitignore"), OpenClass::Viewer);
        assert_eq!(classify_open("app.log"), OpenClass::Viewer);
        assert_eq!(classify_open("script.py"), OpenClass::Viewer);
        assert_eq!(classify_open("setup.exe"), OpenClass::Reveal);
        assert_eq!(classify_open("BlueLink.app"), OpenClass::Reveal);
        assert_eq!(classify_open("BlueLink.dmg"), OpenClass::Reveal);
        assert_eq!(classify_open("report.pdf"), OpenClass::System);
    }

    #[test]
    fn windows_路径归一化与explorer_select参数正确() {
        assert_eq!(
            normalize_windows_local_path(Path::new(r"\\?\C:\Users\Jane Doe/file.png")),
            r"C:\Users\Jane Doe\file.png"
        );
        assert_eq!(
            normalize_windows_local_path(Path::new(r"\\?\UNC\server\share\dir/a.txt")),
            r"\\server\share\dir\a.txt"
        );
        let raw = windows_explorer_select_raw_arg(Path::new(
            r"\\?\C:\Users\Jane Doe\屏幕截图 2027-01-01,1.png",
        ))
        .unwrap();
        assert_eq!(
            raw,
            r#"/select,"C:\Users\Jane Doe\屏幕截图 2027-01-01,1.png""#
        );
        assert!(windows_explorer_select_raw_arg(Path::new(r#"C:\bad"name.txt"#)).is_err());
    }

    #[test]
    fn open_dir_open_file_reveal_file_不存在时立即报错() {
        let missing = std::env::temp_dir().join("bluelink-definitely-missing-path-v153");
        assert!(open_dir(&missing).is_err());
        assert!(open_file(&missing).is_err());
        assert!(reveal_file(&missing).is_err());
    }
}
