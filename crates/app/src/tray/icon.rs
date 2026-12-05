//! 托盘图标：Windows/Linux 为按状态换色的圆角方底图标；
//! macOS 菜单栏为无方底蝴蝶结轮廓，空闲时使用系统模板图标（自动适配浅/深色菜单栏），激活或出错时换色

use super::model::TrayIconKind;

#[cfg(not(target_os = "macos"))]
fn color(kind: TrayIconKind) -> [u8; 3] {
    match kind {
        TrayIconKind::Idle => cg_platform::icon::APP_COLOR,
        TrayIconKind::SysProxy => [0x25, 0x63, 0xeb],
        TrayIconKind::Tun => [0x16, 0xa3, 0x4a],
        TrayIconKind::Error => [0xdc, 0x26, 0x26],
    }
}

#[cfg(target_os = "macos")]
fn macos_color(kind: TrayIconKind) -> [u8; 3] {
    match kind {
        // 模板图标只使用 alpha 通道，填纯黑便于渲染
        TrayIconKind::Idle => [0x00, 0x00, 0x00],
        // 亮一度以兼顾浅色与深色毛玻璃菜单栏的辨识度
        TrayIconKind::SysProxy => [0x3b, 0x82, 0xf6],
        TrayIconKind::Tun => [0x22, 0xc5, 0x5e],
        TrayIconKind::Error => [0xef, 0x44, 0x44],
    }
}

/// macOS 菜单栏是否按模板图标绘制（随系统浅/深色菜单栏自动反色）
#[cfg(any(windows, target_os = "macos"))]
pub fn is_template(kind: TrayIconKind) -> bool {
    cfg!(target_os = "macos") && matches!(kind, TrayIconKind::Idle)
}

/// `size × size` 的 RGBA（非预乘）
pub fn rgba(kind: TrayIconKind, size: u32) -> Vec<u8> {
    #[cfg(target_os = "macos")]
    {
        cg_platform::icon::glyph_rgba(macos_color(kind), size)
    }
    #[cfg(not(target_os = "macos"))]
    {
        cg_platform::icon::rgba(color(kind), size)
    }
}

/// StatusNotifierItem 要的 ARGB32（网络字节序），给几个常见尺寸让宿主挑
#[cfg(target_os = "linux")]
pub fn argb_pixmaps(kind: TrayIconKind) -> Vec<ksni::Icon> {
    [22, 32, 48]
        .into_iter()
        .map(|size| {
            let mut data = rgba(kind, size);
            for pixel in data.as_chunks_mut::<4>().0 {
                pixel.rotate_right(1);
            }
            ksni::Icon { width: size as i32, height: size as i32, data }
        })
        .collect()
}
