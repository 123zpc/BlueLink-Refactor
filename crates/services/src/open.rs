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
    let ext = name
        .rsplit('.')
        .next()
        .filter(|e| !e.is_empty() && !e.contains('/'))
        .unwrap_or("")
        .to_ascii_lowercase();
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
    // 无扩展名但众所周知的文本文件（评审补强）：rsplit 对无点名返回
    // 整个文件名，Dockerfile/Makefile 本就在 TEXT_EXTS 里；点文件与
    // 说明文件在此兜底，免得落进 System 被系统打开。
    const PLAIN_TEXT_NAMES: &[&str] = &[
        ".bashrc",
        ".zshrc",
        ".profile",
        ".gitignore",
        ".gitattributes",
        ".editorconfig",
        "license",
        "readme",
        "changelog",
        "authors",
        "todo",
    ];
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    if PLAIN_TEXT_NAMES.contains(&base.to_ascii_lowercase().as_str()) {
        return OpenClass::Viewer;
    }
    if TEXT_EXTS.contains(&ext.as_str()) {
        OpenClass::Viewer
    } else if EXEC_EXTS.contains(&ext.as_str()) {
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

/// 打开文件（#9 定版）：文本/脚本 → 返回 Viewer 交内置查看器；
/// 可执行类 → 只在文件夹中定位；其余 → 系统默认程序。
/// 任何路径下都不会以默认 verb 打开脚本/可执行文件。
pub fn open_file(path: &Path) -> Result<OpenOutcome, ServiceError> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    match classify_open(&name) {
        OpenClass::Viewer => Ok(OpenOutcome::Viewer),
        OpenClass::Reveal => {
            reveal_file(path)?;
            Ok(OpenOutcome::Done)
        }
        OpenClass::System => {
            open_with_system(path)?;
            Ok(OpenOutcome::Done)
        }
    }
}

/// 用系统默认程序打开（仅供 classify_open 判为 System 的文件与网址）。
fn open_with_system(path: &Path) -> Result<(), ServiceError> {
    #[cfg(target_os = "windows")]
    let mut cmd = {
        let mut c = std::process::Command::new("explorer");
        c.arg(path);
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
    open_with_system(std::path::Path::new(url))
}

/// 在系统文件管理器中定位文件（文件菜单「打开文件位置」）。
pub fn reveal_file(path: &Path) -> Result<(), ServiceError> {
    // 各平台定位文件的方式不同，统一收成一个结果返回（不用 return，避免平台分支触发 needless_return）
    #[cfg(target_os = "windows")]
    let result = {
        // explorer 对 /select 的成功返回码也不稳定，只负责拉起进程
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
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
        let dir = path.parent().unwrap_or(path);
        std::process::Command::new("xdg-open").arg(dir).spawn()?;
        Ok(())
    };
    result
}
