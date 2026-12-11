// Copyright 2022-2022 Tauri Programme within The Commons Conservancy
// SPDX-License-Identifier: Apache-2.0
// SPDX-License-Identifier: MIT

// taken from https://github.com/rust-windowing/winit/blob/92fdf5ba85f920262a61cee4590f4a11ad5738d1/src/platform_impl/windows/icon.rs

use std::{fmt, io, mem, path::Path, sync::Arc};

use windows_sys::{
    core::PCWSTR,
    Win32::UI::WindowsAndMessaging::{
        CreateIcon, DestroyIcon, LoadImageW, HICON, IMAGE_ICON, LR_DEFAULTSIZE, LR_LOADFROMFILE,
    },
};

use crate::icon::*;

use super::util;

impl Pixel {
    fn convert_to_bgra(&mut self) {
        mem::swap(&mut self.r, &mut self.b);
    }
}

/// BlueLink 补丁（QA 299）：按 CreateIcon 的格式构造 AND 掩码。
///
/// 上游 0.25.1 在这里喂的是「逐像素一字节」的反转 alpha 缓冲，
/// 但 CreateIcon 的 AND 掩码是 1bpp 打包位图（每像素 1 位、每行
/// 按 WORD 即 2 字节对齐、位为 1 表示该像素透明）。逐字节缓冲被
/// 按位图错位解读：全透明帧下每字节 0x01 变成 7 个不透明黑像素
/// 加 1 个透明位，托盘闪烁的空白帧因此渲染成黑竖条（QA 297
/// 真机实证）。这里改回正确打包：仅 alpha 为 0 的像素置 1，
/// 半透明像素置 0、交给 XOR 的 32bpp alpha 通道混合。
fn build_and_mask(alphas: impl Iterator<Item = u8>, width: u32, height: u32) -> Vec<u8> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let width = width as usize;
    // 每行字节数向上取整到 WORD（2 字节）边界。
    let row_bytes = width.div_ceil(16) * 2;
    let mut mask = vec![0u8; row_bytes * height as usize];
    for (i, alpha) in alphas.enumerate() {
        if alpha == 0 {
            let (x, y) = (i % width, i / width);
            mask[y * row_bytes + x / 8] |= 0x80 >> (x % 8);
        }
    }
    mask
}

impl RgbaIcon {
    fn into_windows_icon(self) -> Result<WinIcon, BadIcon> {
        let rgba = self.rgba;
        let pixel_count = rgba.len() / PIXEL_SIZE;
        let pixels =
            unsafe { std::slice::from_raw_parts_mut(rgba.as_ptr() as *mut Pixel, pixel_count) };
        let and_mask = build_and_mask(pixels.iter().map(|p| p.a), self.width, self.height);
        for pixel in pixels {
            pixel.convert_to_bgra();
        }
        let handle = unsafe {
            CreateIcon(
                std::ptr::null_mut(),
                self.width as i32,
                self.height as i32,
                1,
                (PIXEL_SIZE * 8) as u8,
                and_mask.as_ptr(),
                rgba.as_ptr(),
            )
        };
        if !handle.is_null() {
            Ok(WinIcon::from_handle(handle))
        } else {
            Err(BadIcon::OsError(io::Error::last_os_error()))
        }
    }
}

#[derive(Debug)]
struct RaiiIcon {
    handle: HICON,
}

#[derive(Clone)]
pub(crate) struct WinIcon {
    inner: Arc<RaiiIcon>,
}

unsafe impl Send for WinIcon {}

impl WinIcon {
    pub fn as_raw_handle(&self) -> HICON {
        self.inner.handle
    }

    pub fn from_rgba(rgba: Vec<u8>, width: u32, height: u32) -> Result<Self, BadIcon> {
        let rgba_icon = RgbaIcon::from_rgba(rgba, width, height)?;
        rgba_icon.into_windows_icon()
    }

    pub(crate) fn from_handle(handle: HICON) -> Self {
        Self {
            #[allow(clippy::arc_with_non_send_sync)]
            inner: Arc::new(RaiiIcon { handle }),
        }
    }

    pub(crate) fn from_path<P: AsRef<Path>>(
        path: P,
        size: Option<(u32, u32)>,
    ) -> Result<Self, BadIcon> {
        // width / height of 0 along with LR_DEFAULTSIZE tells windows to load the default icon size
        let (width, height) = size.unwrap_or((0, 0));

        let wide_path = util::encode_wide(path.as_ref());

        let handle = unsafe {
            LoadImageW(
                std::ptr::null_mut(),
                wide_path.as_ptr(),
                IMAGE_ICON,
                width as i32,
                height as i32,
                LR_DEFAULTSIZE | LR_LOADFROMFILE,
            )
        };
        if !handle.is_null() {
            Ok(WinIcon::from_handle(handle as HICON))
        } else {
            Err(BadIcon::OsError(io::Error::last_os_error()))
        }
    }

    fn from_resource_inner_name(name: PCWSTR, size: Option<(u32, u32)>) -> Result<Self, BadIcon> {
        // width / height of 0 along with LR_DEFAULTSIZE tells windows to load the default icon size
        let (width, height) = size.unwrap_or((0, 0));
        let handle = unsafe {
            LoadImageW(
                util::get_instance_handle(),
                name,
                IMAGE_ICON,
                width as i32,
                height as i32,
                LR_DEFAULTSIZE,
            )
        };
        if !handle.is_null() {
            Ok(WinIcon::from_handle(handle as HICON))
        } else {
            Err(BadIcon::OsError(io::Error::last_os_error()))
        }
    }

    pub(crate) fn from_resource(
        resource_id: u16,
        size: Option<(u32, u32)>,
    ) -> Result<Self, BadIcon> {
        Self::from_resource_inner_name(resource_id as PCWSTR, size)
    }

    pub(crate) fn from_resource_name(
        resource_name: &str,
        size: Option<(u32, u32)>,
    ) -> Result<Self, BadIcon> {
        let wide_name = util::encode_wide(resource_name);
        Self::from_resource_inner_name(wide_name.as_ptr(), size)
    }
}

impl Drop for RaiiIcon {
    fn drop(&mut self) {
        unsafe { DestroyIcon(self.handle) };
    }
}

impl fmt::Debug for WinIcon {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        (*self.inner).fmt(formatter)
    }
}

#[cfg(test)]
mod tests {
    use super::build_and_mask;

    // QA 299：全透明帧的 AND 掩码必须全 1（每像素透明），
    // 32x32 每行 4 字节（WORD 对齐）、共 128 字节。
    #[test]
    fn blank_frame_mask_is_all_ones() {
        let mask = build_and_mask(std::iter::repeat_n(0u8, 32 * 32), 32, 32);
        assert_eq!(mask.len(), 128);
        assert!(mask.iter().all(|&b| b == 0xFF));
    }

    // 全不透明帧掩码全 0；半透明（alpha>0）同样置 0、走 XOR alpha。
    #[test]
    fn opaque_and_partial_mask_is_all_zero() {
        let mask = build_and_mask(std::iter::repeat_n(255u8, 32 * 32), 32, 32);
        assert!(mask.iter().all(|&b| b == 0));
        let mask = build_and_mask(std::iter::repeat_n(128u8, 32 * 32), 32, 32);
        assert!(mask.iter().all(|&b| b == 0));
    }

    // 位序与行对齐：宽 20 时每行 4 字节（20 位占 3 字节、补 1 字节
    // 到 WORD 边界）；行首像素透明置最高位、行尾像素透明置对应位，
    // 填充位保持 0。
    #[test]
    fn bit_order_and_word_alignment() {
        let mut alphas = vec![255u8; 20 * 2];
        alphas[0] = 0; // 第一行 x=0
        alphas[19] = 0; // 第一行 x=19
        alphas[20] = 0; // 第二行 x=0
        let mask = build_and_mask(alphas.into_iter(), 20, 2);
        assert_eq!(mask, vec![0x80, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0x00]);
    }
}
