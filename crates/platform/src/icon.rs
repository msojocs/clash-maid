//! 应用和托盘图标：圆角方底上一个白色线条蝴蝶结。图形来自 `assets/icon.svg`，按需画出各种尺寸和底色，
//! 安装包里的 PNG、ICO、SVG 也由这里生成（`cargo xtask bundle`）

use resvg::{tiny_skia, usvg};

/// 应用图标的底色，也是托盘在代理未开启时的颜色
pub const APP_COLOR: [u8; 3] = [0xec, 0x48, 0x99];

/// 底色写成 [`APP_COLOR`]，换色时整体替换
const SVG: &str = include_str!("../../../assets/icon.svg");

/// macOS 菜单栏用的透明底蝴蝶结轮廓：居中裁切、加粗描边，用 mask 在结周围留出透明缝隙
const GLYPH_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="240" height="240" viewBox="8 23 240 240">
  <defs>
    <mask id="knot-gap">
      <rect x="0" y="0" width="256" height="256" fill="#fff"/>
      <circle cx="128" cy="128" r="34" fill="#000"/>
    </mask>
  </defs>
  <g fill="none" stroke="#000000" stroke-width="24" stroke-linecap="round" stroke-linejoin="round" mask="url(#knot-gap)">
    <path d="M128,128 C112,108 88,78 62,80 C38,82 30,112 36,134 C42,156 68,164 90,152 C104,144 118,136 128,128"/>
    <path d="M128,128 C144,108 168,78 194,80 C218,82 226,112 220,134 C214,156 188,164 166,152 C152,144 138,136 128,128"/>
    <path d="M118,152 L98,208 M138,152 L158,208"/>
  </g>
  <circle cx="128" cy="128" r="24" fill="#000000"/>
</svg>"##;

/// `size × size` 的 RGBA（非预乘）
pub fn rgba(color: [u8; 3], size: u32) -> Vec<u8> {
    render_rgba(&svg(color), size)
}

/// 透明底蝴蝶结轮廓（`size × size` 非预乘 RGBA），供 macOS 菜单栏模板与状态图标使用
pub fn glyph_rgba(color: [u8; 3], size: u32) -> Vec<u8> {
    render_rgba(&glyph_svg(color), size)
}

fn render_rgba(svg_text: &str, size: u32) -> Vec<u8> {
    // 图形是内置的，解析不会失败
    let tree = usvg::Tree::from_str(svg_text, &usvg::Options::default()).expect("icon SVG");
    let mut pixmap = tiny_skia::Pixmap::new(size, size).expect("icon size");
    let scale = size as f32 / tree.size().width();
    resvg::render(&tree, tiny_skia::Transform::from_scale(scale, scale), &mut pixmap.as_mut());
    pixmap.take_demultiplied()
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

/// macOS `.icns`：内嵌常见标准及 Retina 尺寸的 PNG 块（macOS 10.7 起支持）
pub fn icns(color: [u8; 3]) -> Vec<u8> {
    const ENTRIES: [([u8; 4], u32); 10] = [
        (*b"icp4", 16),
        (*b"icp5", 32),
        (*b"icp6", 64),
        (*b"ic07", 128),
        (*b"ic08", 256),
        (*b"ic09", 512),
        (*b"ic10", 1024),
        (*b"ic11", 32),
        (*b"ic12", 64),
        (*b"ic13", 256),
    ];
    let mut body = Vec::new();
    for (ostype, size) in ENTRIES {
        let image = png(color, size);
        body.extend_from_slice(&ostype);
        body.extend_from_slice(&((8 + image.len()) as u32).to_be_bytes());
        body.extend_from_slice(&image);
    }
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&((8 + body.len()) as u32).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// 与 [`rgba`] 同样的图形
pub fn svg(color: [u8; 3]) -> String {
    SVG.replace(&hex(APP_COLOR), &hex(color))
}

/// 与 [`glyph_rgba`] 同样的透明底蝴蝶结轮廓
pub fn glyph_svg(color: [u8; 3]) -> String {
    GLYPH_SVG.replace("#000000", &hex(color))
}

fn hex([r, g, b]: [u8; 3]) -> String {
    format!("#{r:02x}{g:02x}{b:02x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draws_the_bow() {
        let size = 32;
        let data = rgba([0xdc, 0x26, 0x26], size);
        assert_eq!(data.len(), (size * size * 4) as usize);
        let pixel = |x: u32, y: u32| &data[((y * size + x) * 4) as usize..][..4];
        // 圆角外透明，中心是白色的结，上方是底色
        assert_eq!(pixel(0, 0)[3], 0);
        assert_eq!(pixel(16, 16), [255, 255, 255, 255]);
        assert_eq!(pixel(16, 4), [0xdc, 0x26, 0x26, 255]);
    }

    #[test]
    fn draws_the_glyph() {
        let size = 36;
        let color = [0x3b, 0x82, 0xf6];
        let data = glyph_rgba(color, size);
        assert_eq!(data.len(), (size * size * 4) as usize);
        let pixel = |x: u32, y: u32| &data[((y * size + x) * 4) as usize..][..4];
        // 四角和上方留白透明（无方底）
        assert_eq!(pixel(0, 0)[3], 0);
        assert_eq!(pixel(size / 2, 2)[3], 0);
        // 中心结（viewBox y=23..263，结心在 y=128 -> (128-23)/240 * 36 ≈ 16）为目标色
        assert_eq!(pixel(size / 2, 16), [color[0], color[1], color[2], 255]);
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
    fn encodes_icns() {
        let file = icns(APP_COLOR);
        assert_eq!(&file[..4], b"icns");
        assert_eq!(u32::from_be_bytes(file[4..8].try_into().unwrap()) as usize, file.len());
        let mut at = 8;
        let mut count = 0;
        while at < file.len() {
            let len = u32::from_be_bytes(file[at + 4..at + 8].try_into().unwrap()) as usize;
            assert!(len > 16 && at + len <= file.len());
            assert_eq!(&file[at + 8..at + 16], b"\x89PNG\r\n\x1a\n");
            at += len;
            count += 1;
        }
        assert_eq!((at, count), (file.len(), 10));
    }

    #[test]
    fn recolors_svg() {
        assert_eq!(svg(APP_COLOR), SVG);
        let text = svg([0x16, 0xa3, 0x4a]);
        // 底色和结的描边都换掉
        assert_eq!(text.matches("#16a34a").count(), 2, "{text}");
        assert!(!text.contains(&hex(APP_COLOR)), "{text}");
    }
}
