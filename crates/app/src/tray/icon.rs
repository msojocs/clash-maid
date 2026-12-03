//! 托盘和窗口图标：按状态换色的应用图标（`cg_platform::icon`）

use super::model::TrayIconKind;

fn color(kind: TrayIconKind) -> [u8; 3] {
    match kind {
        TrayIconKind::Idle => [0x6b, 0x72, 0x80],
        TrayIconKind::SysProxy => cg_platform::icon::APP_COLOR,
        TrayIconKind::Tun => [0x16, 0xa3, 0x4a],
        TrayIconKind::Error => [0xdc, 0x26, 0x26],
    }
}

/// `size × size` 的 RGBA（非预乘）
pub fn rgba(kind: TrayIconKind, size: u32) -> Vec<u8> {
    cg_platform::icon::rgba(color(kind), size)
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
