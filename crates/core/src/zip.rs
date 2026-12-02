//! 最简单的 zip：内核升级包只需要解出一个文件（core/upgrade.rs），诊断包只需要写几个文本文件。不支持 zip64

use std::io::Write as _;

use chrono::{Datelike, NaiveDateTime, Timelike};
use flate2::Compression;
use flate2::write::DeflateEncoder;

pub(crate) const EOCD: [u8; 4] = *b"PK\x05\x06";
pub(crate) const CENTRAL_HEADER: u32 = 0x0201_4b50;
pub(crate) const LOCAL_HEADER: u32 = 0x0403_4b50;
/// 文件名是 UTF-8
const UTF8_NAMES: u32 = 1 << 11;
const DEFLATE: u32 = 8;
/// 2.0：deflate
const VERSION: u32 = 20;
/// 由 Unix 创建，解压后的文件只有自己能读
const MADE_BY: u32 = 3 << 8 | VERSION;
const PRIVATE_FILE: u32 = 0o100_600 << 16;

/// 在内存中拼出整个文件，所有条目都用 deflate 压缩
pub(crate) struct ZipWriter {
    out: Vec<u8>,
    central: Vec<u8>,
    entries: u32,
    /// MS-DOS 格式的日期和时间
    stamp: (u32, u32),
}

impl ZipWriter {
    /// 所有条目的修改时间都是 `time`
    pub(crate) fn new(time: NaiveDateTime) -> Self {
        let date = (time.year().clamp(1980, 2107) as u32 - 1980) << 9 | time.month() << 5 | time.day();
        let clock = time.hour() << 11 | time.minute() << 5 | (time.second() / 2);
        Self { out: Vec::new(), central: Vec::new(), entries: 0, stamp: (date, clock) }
    }

    pub(crate) fn add(&mut self, name: &str, data: &[u8]) {
        let mut encoder = DeflateEncoder::new(Vec::new(), Compression::default());
        // 写入内存不会失败
        let _ = encoder.write_all(data);
        let body = encoder.finish().unwrap_or_default();
        let mut crc = flate2::Crc::new();
        crc.update(data);
        let (date, clock) = self.stamp;
        let (packed, size, name_len) = (body.len() as u32, data.len() as u32, name.len() as u32);
        let offset = self.out.len() as u32;
        // 所需版本、标志、方法、时间、日期、CRC、压缩后大小、原始大小、文件名长度、扩展字段长度
        let common = [
            (VERSION, 2),
            (UTF8_NAMES, 2),
            (DEFLATE, 2),
            (clock, 2),
            (date, 2),
            (crc.sum(), 4),
            (packed, 4),
            (size, 4),
            (name_len, 2),
            (0, 2),
        ];
        put(&mut self.out, &[(LOCAL_HEADER, 4)]);
        put(&mut self.out, &common);
        self.out.extend_from_slice(name.as_bytes());
        self.out.extend_from_slice(&body);
        // 中央目录多了创建版本、注释长度、磁盘号、内外部属性和本地头的位置
        put(&mut self.central, &[(CENTRAL_HEADER, 4), (MADE_BY, 2)]);
        put(&mut self.central, &common);
        put(&mut self.central, &[(0, 2), (0, 2), (0, 2), (PRIVATE_FILE, 4), (offset, 4)]);
        self.central.extend_from_slice(name.as_bytes());
        self.entries += 1;
    }

    pub(crate) fn finish(mut self) -> Vec<u8> {
        let (offset, size) = (self.out.len() as u32, self.central.len() as u32);
        self.out.append(&mut self.central);
        // 结尾记录：签名、磁盘号、中央目录所在磁盘、本盘条目数、总条目数、中央目录大小和位置、注释长度
        self.out.extend_from_slice(&EOCD);
        put(&mut self.out, &[(0, 2), (0, 2), (self.entries, 2), (self.entries, 2), (size, 4), (offset, 4), (0, 2)]);
        self.out
    }
}

/// 小端整数：(值, 字节数)
fn put(out: &mut Vec<u8>, fields: &[(u32, usize)]) {
    for &(value, len) in fields {
        out.extend_from_slice(&value.to_le_bytes()[..len]);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Read as _;

    use flate2::read::DeflateDecoder;

    use super::*;

    fn le(data: &[u8], at: usize, len: usize) -> usize {
        data[at..at + len].iter().rev().fold(0, |n, &b| n << 8 | usize::from(b))
    }

    /// 按中央目录读出所有条目
    pub(crate) fn read(data: &[u8]) -> Vec<(String, Vec<u8>)> {
        let eocd = data.len() - 22;
        assert_eq!(data[eocd..eocd + 4], EOCD);
        let mut at = le(data, eocd + 16, 4);
        let mut entries = Vec::new();
        for _ in 0..le(data, eocd + 10, 2) {
            assert_eq!(le(data, at, 4), CENTRAL_HEADER as usize);
            let (packed, size, name_len) = (le(data, at + 20, 4), le(data, at + 24, 4), le(data, at + 28, 2));
            let offset = le(data, at + 42, 4);
            let name = String::from_utf8(data[at + 46..at + 46 + name_len].to_vec()).unwrap();
            // 本地头和中央目录的记录一致
            assert_eq!(data[offset + 4..offset + 30], data[at + 6..at + 32]);
            let start = offset + 30 + name_len;
            let mut body = Vec::new();
            DeflateDecoder::new(&data[start..start + packed]).read_to_end(&mut body).unwrap();
            assert_eq!(body.len(), size);
            let mut crc = flate2::Crc::new();
            crc.update(&body);
            assert_eq!(crc.sum() as usize, le(data, at + 16, 4));
            entries.push((name, body));
            at += 46 + name_len;
        }
        entries
    }

    #[test]
    fn round_trip() {
        let time = NaiveDateTime::parse_from_str("2026-12-03 10:20:31", "%Y-%m-%d %H:%M:%S").unwrap();
        let mut zip = ZipWriter::new(time);
        let log = "line\n".repeat(10_000);
        zip.add("info.yaml", b"a: 1\n");
        zip.add("logs/app.log", log.as_bytes());
        zip.add("空.txt", b"");
        let data = zip.finish();
        assert!(data.len() < log.len() / 10, "compressed");
        let entries = read(&data);
        let names: Vec<_> = entries.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["info.yaml", "logs/app.log", "空.txt"]);
        assert_eq!(entries[1].1, log.as_bytes());
        assert!(entries[2].1.is_empty());
        // 2026-12-03 10:20:30
        assert_eq!(le(&data, 10, 2), 10 << 11 | 20 << 5 | 15);
        assert_eq!(le(&data, 12, 2), 46 << 9 | 12 << 5 | 3);
    }
}
