//! 便携版用的 zip：每个文件用 deflate 压缩，不支持 zip64，单个文件和整个压缩包都不能超过 4 GiB。

use std::io::Write as _;

use anyhow::{Result, ensure};
use flate2::write::DeflateEncoder;
use flate2::{Compression, Crc};
use jiff::Timestamp;
use jiff::tz::TimeZone;

/// DOS 时间只能表示 1980 年以后
const DOS_EPOCH: i64 = 315_532_800;
const LOCAL_HEADER: u32 = 0x0403_4b50;
const CENTRAL_HEADER: u32 = 0x0201_4b50;
const END_OF_CENTRAL_DIRECTORY: u32 = 0x0605_4b50;
/// 2.0：deflate 和目录
const VERSION: u16 = 20;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// 名字用 `/` 分隔，以 `/` 结尾、没有内容的是目录。`mtime` 是 Unix 时间，按 UTC 写入
pub fn zip(entries: &[(String, Option<Vec<u8>>)], mtime: i64) -> Result<Vec<u8>> {
    let (time, date) = dos_time(mtime);
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data) in entries {
        ensure!(name.is_ascii() && !name.is_empty(), "unsupported zip entry name {name:?}");
        ensure!(name.ends_with('/') == data.is_none(), "only directory names end with a slash: {name}");
        let (method, crc, size, compressed) = match data {
            Some(data) => {
                let mut crc = Crc::new();
                crc.update(data);
                let mut encoder = DeflateEncoder::new(Vec::new(), Compression::best());
                encoder.write_all(data)?;
                (8, crc.sum(), u32::try_from(data.len())?, encoder.finish()?)
            }
            None => (0, 0, 0, Vec::new()),
        };
        let offset = u32::try_from(out.len())?;
        // 本地头和中央目录共有的字段：需要的版本、标志、压缩方法、时间、CRC、大小和名字长度
        let mut common = Vec::with_capacity(26);
        for half in [VERSION, 0, method, time, date] {
            common.extend(half.to_le_bytes());
        }
        for word in [crc, u32::try_from(compressed.len())?, size] {
            common.extend(word.to_le_bytes());
        }
        common.extend(u16::try_from(name.len())?.to_le_bytes());

        out.extend(LOCAL_HEADER.to_le_bytes());
        out.extend(&common);
        out.extend(0u16.to_le_bytes());
        out.extend(name.as_bytes());
        out.extend(&compressed);

        central.extend(CENTRAL_HEADER.to_le_bytes());
        // 创建者 MS-DOS 2.0，属性按 Windows 的解释
        central.extend(VERSION.to_le_bytes());
        central.extend(&common);
        // 扩展字段、注释、起始磁盘号、内部属性
        central.extend([0; 8]);
        let attributes = if data.is_none() { FILE_ATTRIBUTE_DIRECTORY } else { 0 };
        central.extend(attributes.to_le_bytes());
        central.extend(offset.to_le_bytes());
        central.extend(name.as_bytes());
    }
    let count = u16::try_from(entries.len())?;
    let (size, offset) = (u32::try_from(central.len())?, u32::try_from(out.len())?);
    out.extend(central);
    out.extend(END_OF_CENTRAL_DIRECTORY.to_le_bytes());
    out.extend([0; 4]);
    for half in [count, count] {
        out.extend(half.to_le_bytes());
    }
    for word in [size, offset] {
        out.extend(word.to_le_bytes());
    }
    out.extend(0u16.to_le_bytes());
    ensure!(u32::try_from(out.len()).is_ok(), "the zip file is larger than 4 GiB");
    Ok(out)
}

/// (时间, 日期)；早于 1980 年的按 1980-01-01 00:00 写
fn dos_time(unix: i64) -> (u16, u16) {
    let Ok(t) = Timestamp::from_second(unix.max(DOS_EPOCH)) else {
        return (0, (1 << 5) | 1);
    };
    let t = t.to_zoned_datetime(TimeZone::UTC);
    let year = u16::try_from(t.year() - 1980).unwrap_or(0).min(127);
    let date = (year << 9) | ((t.month() as u16) << 5) | t.day() as u16;
    let time = ((t.hour() as u16) << 11) | ((t.minute() as u16) << 5) | (t.second() as u16 / 2);
    (time, date)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dos_times() {
        assert_eq!(dos_time(0), (0, (1 << 5) | 1));
        // 2026-12-03 12:34:56 UTC
        assert_eq!(dos_time(1_796_301_296), ((12 << 11) | (34 << 5) | 28, (46 << 9) | (12 << 5) | 3));
    }

    #[test]
    fn readable_by_the_core_extractor() {
        let core = b"MZ core ".repeat(1000);
        let entries = [
            ("clash-master/".to_owned(), None),
            ("clash-master/.portable".to_owned(), Some(Vec::new())),
            ("clash-master/cores/mihomo.exe".to_owned(), Some(core.clone())),
        ];
        let data = zip(&entries, 1_796_301_296).unwrap();
        // 压缩过
        assert!(data.len() < core.len() / 10);
        assert_eq!(crate::fetch::extract(&data, "zip").unwrap(), core);
        assert!(zip(&[("a/".to_owned(), Some(Vec::new()))], 0).is_err());
    }
}
