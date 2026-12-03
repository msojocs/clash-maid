//! 应用和托盘图标：彩色圆底，中间一个白色圆环和圆点。几何图形按需画出各种尺寸，不依赖图片资源，
//! 安装包里的 PNG、ICO、SVG 也由这里生成（`cargo xtask bundle`）

/// 应用图标的底色，也是托盘在系统代理模式下的颜色
pub const APP_COLOR: [u8; 3] = [0x25, 0x63, 0xeb];

/// 圆环内外半径和圆点半径，相对于圆底的半径
const RING_INNER: f32 = 0.44;
const RING_OUTER: f32 = 0.62;
const DOT: f32 = 0.2;

/// `size × size` 的 RGBA（非预乘）
pub fn rgba(color: [u8; 3], size: u32) -> Vec<u8> {
    let [r, g, b] = color;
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
            let ring = cover(outer * RING_OUTER) - cover(outer * RING_INNER);
            let dot = cover(outer * DOT);
            let white = (ring + dot).min(1.0);
            let mix = |c: u8| (c as f32 + (255.0 - c as f32) * white).round() as u8;
            data.extend_from_slice(&[mix(r), mix(g), mix(b), (disc * 255.0).round() as u8]);
        }
    }
    data
}

pub fn png(color: [u8; 3], size: u32) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, size, size);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    // 写到内存里，数据长度也与尺寸一致，不会失败
    let mut writer = encoder.write_header().expect("PNG header");
    writer.write_image_data(&rgba(color, size)).expect("PNG data");
    writer.finish().expect("PNG end");
    out
}

/// 每个尺寸存一张 PNG（Windows Vista 起支持）
pub fn ico(color: [u8; 3], sizes: &[u32]) -> Vec<u8> {
    let images: Vec<Vec<u8>> = sizes.iter().map(|&size| png(color, size)).collect();
    // 文件头：保留、类型（1 是图标）、数量
    let mut out = [0u16, 1, sizes.len() as u16].iter().flat_map(|n| n.to_le_bytes()).collect::<Vec<_>>();
    let mut offset = 6 + 16 * images.len();
    for (&size, image) in sizes.iter().zip(&images) {
        // 宽和高各一个字节，256 记为 0；然后是调色板颜色数、保留、色彩平面数、每像素位数、大小、位置
        let side = if size >= 256 { 0 } else { size as u8 };
        out.extend([side, side, 0, 0]);
        out.extend(1u16.to_le_bytes());
        out.extend(32u16.to_le_bytes());
        out.extend((image.len() as u32).to_le_bytes());
        out.extend((offset as u32).to_le_bytes());
        offset += image.len();
    }
    images.iter().for_each(|image| out.extend(image));
    out
}

/// 与 [`rgba`] 同样的图形
pub fn svg(color: [u8; 3]) -> String {
    let [r, g, b] = color;
    let ring = (RING_INNER + RING_OUTER) / 2.0 * 32.0;
    let width = (RING_OUTER - RING_INNER) * 32.0;
    let dot = DOT * 32.0;
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"64\" height=\"64\" viewBox=\"0 0 64 64\">\n\
         <circle cx=\"32\" cy=\"32\" r=\"32\" fill=\"#{r:02x}{g:02x}{b:02x}\"/>\n\
         <circle cx=\"32\" cy=\"32\" r=\"{ring:.2}\" fill=\"none\" stroke=\"#fff\" stroke-width=\"{width:.2}\"/>\n\
         <circle cx=\"32\" cy=\"32\" r=\"{dot:.2}\" fill=\"#fff\"/>\n\
         </svg>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_a_disc() {
        let size = 32;
        let data = rgba([0xdc, 0x26, 0x26], size);
        assert_eq!(data.len(), (size * size * 4) as usize);
        let pixel = |x: u32, y: u32| &data[((y * size + x) * 4) as usize..][..4];
        // 角落透明，中心是白点，圆环和圆点之间是底色
        assert_eq!(pixel(0, 0)[3], 0);
        assert_eq!(pixel(16, 16), [255, 255, 255, 255]);
        assert_eq!(pixel(16, 10), [0xdc, 0x26, 0x26, 255]);
    }

    #[test]
    fn encodes_png() {
        let file = png(APP_COLOR, 48);
        let mut reader = png::Decoder::new(std::io::Cursor::new(&file)).read_info().unwrap();
        let mut data = vec![0; reader.output_buffer_size().unwrap()];
        let info = reader.next_frame(&mut data).unwrap();
        assert_eq!((info.width, info.height, info.color_type), (48, 48, png::ColorType::Rgba));
        assert_eq!(data, rgba(APP_COLOR, 48));
    }

    #[test]
    fn encodes_ico() {
        let file = ico(APP_COLOR, &[16, 256]);
        let le = |at: usize, len: usize| file[at..at + len].iter().rev().fold(0usize, |n, &b| n << 8 | usize::from(b));
        assert_eq!((le(0, 2), le(2, 2), le(4, 2)), (0, 1, 2));
        assert_eq!((file[6], file[22]), (16, 0));
        for entry in [6, 22] {
            let (len, at) = (le(entry + 8, 4), le(entry + 12, 4));
            assert_eq!(&file[at..at + 8], b"\x89PNG\r\n\x1a\n");
            assert!(at + len <= file.len());
        }
        assert_eq!(le(22 + 12, 4) + le(22 + 8, 4), file.len());
    }

    #[test]
    fn draws_svg() {
        let text = svg(APP_COLOR);
        assert!(text.contains("fill=\"#2563eb\""), "{text}");
        assert!(text.contains("r=\"16.96\""), "{text}");
    }
}
