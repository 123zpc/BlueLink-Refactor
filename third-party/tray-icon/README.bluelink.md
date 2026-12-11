# BlueLink vendored 补丁说明

本目录是 crates.io 上 `tray-icon 0.25.1`（MIT OR Apache-2.0）的原样副本，
仅按下述范围打了补丁；工作区根 `Cargo.toml` 用 `[patch.crates-io]`
指向这里。升级该库时先对照本说明把补丁迁移过去，不要直接删目录。

## 为什么打补丁（QA 297 定因、QA 299 修复）

Windows 后端 `src/platform_impl/windows/icon.rs` 的 `into_windows_icon`
给 `CreateIcon` 喂 AND 掩码时用的是「逐像素一字节」的反转 alpha 缓冲，
而 `CreateIcon` 的 AND 掩码是 **1bpp 打包位图**（每像素 1 位、每行按
WORD 即 2 字节对齐、位为 1 表示该像素透明）。逐字节缓冲被按位图错位
解读：全透明帧下每字节 `0x01` 变成 7 个不透明黑像素加 1 个透明位。

真机后果（2026-12-10 用户实报+截图）：托盘闪烁提醒的空白帧渲染成
黑竖条。QA 297 曾绕道用 `set_visible` 隐藏图标做空白相，但空白期
托盘槽位不保留、邻位图标每 550ms 补位/退位、顺序一直跳，用户根本
点不了（2026-12-11 真机实报），该方案已被 QA 299 否决——正确修法
是修掩码本体，让全透明帧经 `set_icon` 真正空白且槽位保留。

## 补丁范围（仅一处，API 与事件语义不变）

`src/platform_impl/windows/icon.rs`：

1. 新增 `build_and_mask`：按 1bpp 打包构造 AND 掩码——仅 alpha 为 0
   的像素置 1（透明），alpha 大于 0（含半透明）置 0、交给 XOR 的
   32bpp alpha 通道混合；每行字节数向上取整到 WORD 边界。
2. `into_windows_icon` 改用 `build_and_mask`，其余流程（RGBA→BGRA、
   `CreateIcon` 参数）不动。
3. 附三个单元测试钉死格式：全透明帧掩码全 `0xFF`（32×32 共 128
   字节）、不透明/半透明帧全 0、位序与 WORD 行对齐。

## 备注

- 本补丁只影响 Windows 的 RGBA 图标构造路径；Linux/macOS 后端与
  上游原样一致。
- 上游若修复此掩码构造（或改走 `CreateIconIndirect`），升级时可
  删除本目录并撤掉根 `Cargo.toml` 的 patch 条目。
