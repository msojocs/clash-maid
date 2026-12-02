//! 托盘和窗口图标：按状态画一个圆形徽标，不依赖图片资源

use super::model::TrayIconKind;

fn color(kind: TrayIconKind) -> [u8; 3] {
    match kind {
        TrayIconKind::Idle => [0x6b, 0x72, 0x80],
        TrayIconKind::SysProxy => [0x25, 0x63, 0xeb],
        TrayIconKind::Tun => [0x16, 0xa3, 0x4a],
        TrayIconKind::Error => [0xdc, 0x26, 0x26],
    }
}

/// `size × size` 的 RGBA（非预乘）：彩色圆底，中间一个白色圆环和圆点
pub fn rgba(kind: TrayIconKind, size: u32) -> Vec<u8> {
    let [r, g, b] = color(kind);
    let half = size as f32 / 2.0;
    let outer = half - 0.5;
    let mut data = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let dx = x as f32 + 0.5 - half;
            let dy = y as f32 + 0.5 - half;
            let d = (dx * dx + dy * dy).sqrt();
            // 边缘一个像素宽的抗锯齿
            let cover = |radius: f32| (radius - d + 0.5).clamp(0.0, 1.0);
            let disc = cover(outer);
            let ring = cover(outer * 0.62) - cover(outer * 0.44);
            let dot = cover(outer * 0.2);
            let white = (ring + dot).min(1.0);
            let mix = |c: u8| (c as f32 + (255.0 - c as f32) * white).round() as u8;
            data.extend_from_slice(&[mix(r), mix(g), mix(b), (disc * 255.0).round() as u8]);
        }
    }
    data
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_a_disc() {
        let size = 32;
        let data = rgba(TrayIconKind::Error, size);
        assert_eq!(data.len(), (size * size * 4) as usize);
        let pixel = |x: u32, y: u32| &data[((y * size + x) * 4) as usize..][..4];
        // 角落透明，中心是白点，圆环和圆点之间是底色
        assert_eq!(pixel(0, 0)[3], 0);
        assert_eq!(pixel(16, 16), [255, 255, 255, 255]);
        assert_eq!(pixel(16, 10), [0xdc, 0x26, 0x26, 255]);
    }
}
