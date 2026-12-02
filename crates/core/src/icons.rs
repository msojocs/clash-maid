//! 代理组图标（docs/06-ui.md §4）：组的 `icon` 可以是 http(s) 链接、`data:` URI，或者直接写的 SVG。
//!
//! 第一次用到时下载或解码，存到 `<data>/icons/`，文件名取 `icon` 的哈希，之后一直用缓存的文件。
//! 只缓存认得出的图片，下载到的网页、错误信息不缓存。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::alphabet;
use base64::engine::DecodePaddingMode;
use base64::engine::general_purpose::{GeneralPurpose, GeneralPurposeConfig};
use cg_config::subscription::percent_decode;
use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::core::manager::RunState;
use crate::error::{CoreError, ErrorKind, Result};
use crate::profiles::download::{CoreProxy, Downloader, Request, Strategy};
use crate::runtime::RuntimeConfig;

/// 图标一般只有几 KB，再大的不当作图标
const MAX_ICON_BYTES: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(15);
/// 缓存文件名的前缀，和从 CVR 导入的托盘图标分开
const PREFIX: &str = "group-";
/// 缓存文件可能的扩展名，和 [`image_ext`] 一致
const EXTS: [&str; 7] = ["png", "jpg", "gif", "webp", "ico", "bmp", "svg"];

pub struct IconDeps {
    pub dir: PathBuf,
    pub core: watch::Receiver<Arc<RunState>>,
    pub config: watch::Receiver<Option<Arc<RuntimeConfig>>>,
}

#[derive(Clone)]
pub struct IconCache {
    inner: Arc<Inner>,
}

struct Inner {
    deps: IconDeps,
    downloader: Downloader,
}

impl IconCache {
    pub fn new(deps: IconDeps) -> Self {
        Self { inner: Arc::new(Inner { deps, downloader: Downloader::new() }) }
    }

    /// 图标文件的路径，还没有缓存时下载或解码
    pub async fn get(&self, icon: &str) -> Result<PathBuf> {
        let icon = icon.trim();
        let stem = cache_stem(icon);
        let dir = self.inner.deps.dir.clone();
        let found = {
            let (dir, stem) = (dir.clone(), stem.clone());
            tokio::task::spawn_blocking(move || cached(&dir, &stem)).await?
        };
        if let Some(path) = found {
            return Ok(path);
        }
        let bytes = match source(icon)? {
            Source::Url(url) => self.download(url).await?,
            Source::Inline(bytes) => bytes,
        };
        let path = tokio::task::spawn_blocking(move || store(&dir, &stem, &bytes)).await??;
        tracing::debug!(path = %path.display(), "group icon cached");
        Ok(path)
    }

    /// 内核在运行时先走内核代理：图标多在 GitHub 和 CDN 上，一些网络里直连很慢
    async fn download(&self, url: &str) -> Result<Vec<u8>> {
        let core_proxy = self.core_proxy();
        let preferred = if core_proxy.is_some() { Strategy::CoreProxy } else { Strategy::Direct };
        let request =
            Request { url, user_agent: None, timeout: TIMEOUT, accept_invalid_certs: false, preferred, core_proxy };
        self.inner.downloader.download_bytes(&request, MAX_ICON_BYTES, &mut |_, _| {}).await
    }

    fn core_proxy(&self) -> Option<CoreProxy> {
        let deps = &self.inner.deps;
        if !deps.core.borrow().core.is_running() {
            return None;
        }
        CoreProxy::from_config(deps.config.borrow().as_deref()?)
    }
}

enum Source<'a> {
    Url(&'a str),
    Inline(Vec<u8>),
}

fn source(icon: &str) -> Result<Source<'_>> {
    let has_prefix = |prefix: &str| icon.get(..prefix.len()).is_some_and(|head| head.eq_ignore_ascii_case(prefix));
    if has_prefix("http://") || has_prefix("https://") {
        return Ok(Source::Url(icon));
    }
    if has_prefix("data:") {
        return data_uri(&icon[5..])
            .map(Source::Inline)
            .ok_or_else(|| CoreError::new(ErrorKind::Unsupported, "the icon is not a valid data URI"));
    }
    if icon.starts_with('<') {
        return Ok(Source::Inline(icon.as_bytes().to_vec()));
    }
    Err(CoreError::new(ErrorKind::Unsupported, "the icon is neither a link, a data URI nor an SVG"))
}

/// `data:` 之后的部分：`[<类型>][;base64],<数据>`
fn data_uri(rest: &str) -> Option<Vec<u8>> {
    const BASE64: GeneralPurpose = GeneralPurpose::new(
        &alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent),
    );
    let (meta, data) = rest.split_once(',')?;
    if meta.split(';').any(|part| part.trim().eq_ignore_ascii_case("base64")) {
        let data = String::from_utf8(percent_decode(data)).ok()?;
        let compact: String = data.chars().filter(|c| !c.is_ascii_whitespace()).collect();
        BASE64.decode(compact).ok()
    } else {
        Some(percent_decode(data))
    }
}

/// 认得出的图片格式的扩展名。GPUI 按内容识别格式，扩展名只是给人看的
fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    const MAGIC: [(&[u8], &str); 5] = [
        (b"\x89PNG\r\n\x1a\n", "png"),
        (b"\xff\xd8\xff", "jpg"),
        (b"GIF8", "gif"),
        (b"\0\0\x01\0", "ico"),
        (b"BM", "bmp"),
    ];
    if let Some((_, ext)) = MAGIC.iter().find(|(magic, _)| bytes.starts_with(magic)) {
        return Some(ext);
    }
    if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    is_svg(bytes).then_some("svg")
}

/// 以标签开头、含有 `<svg` 的文本，网页除外（网页里也常有内联的 SVG）
fn is_svg(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else {
        return false;
    };
    let text = text.trim_start_matches('\u{feff}').trim_start();
    let head: String = text.chars().take(512).collect::<String>().to_ascii_lowercase();
    text.starts_with('<') && !head.contains("<html") && !head.contains("<!doctype html") && text.contains("<svg")
}

/// 同一个 `icon` 总是同一个文件名（不含扩展名）
fn cache_stem(icon: &str) -> String {
    format!("{PREFIX}{}", hex::encode(&Sha256::digest(icon.as_bytes())[..16]))
}

fn cached(dir: &Path, stem: &str) -> Option<PathBuf> {
    EXTS.iter().map(|ext| dir.join(format!("{stem}.{ext}"))).find(|path| path.is_file())
}

/// 认得出的图片才写入
fn store(dir: &Path, stem: &str, bytes: &[u8]) -> Result<PathBuf> {
    let ext = image_ext(bytes).ok_or_else(|| CoreError::new(ErrorKind::Unsupported, "the icon is not an image"))?;
    let path = dir.join(format!("{stem}.{ext}"));
    cg_config::fs::write_atomic(&path, bytes, false)?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    const SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1 1"/>"#;

    fn inline(icon: &str) -> Vec<u8> {
        match source(icon).unwrap() {
            Source::Inline(bytes) => bytes,
            Source::Url(url) => panic!("{url} is not inline"),
        }
    }

    #[test]
    fn reads_every_kind_of_icon() {
        assert!(matches!(source("HTTPS://cdn.example/a.png"), Ok(Source::Url("HTTPS://cdn.example/a.png"))));
        assert!(matches!(source("http://cdn.example/a.png"), Ok(Source::Url(_))));

        let encoded = base64::engine::general_purpose::STANDARD.encode(PNG);
        assert_eq!(inline(&format!("data:image/png;base64,{encoded}")), PNG);
        // 换行和省略的填充
        let wrapped = format!("data:image/png;BASE64,{}\n{}", &encoded[..8], encoded[8..].trim_end_matches('='));
        assert_eq!(inline(&wrapped), PNG);
        assert_eq!(inline("data:image/svg+xml,%3Csvg%2F%3E"), b"<svg/>");
        assert_eq!(inline("data:image/svg+xml;utf8,<svg/>"), b"<svg/>");
        assert_eq!(inline(SVG), SVG.as_bytes());

        assert!(source("data:image/png;base64,***").is_err());
        assert!(source("data:image/png").is_err());
        assert!(source("ftp://example/a.png").is_err());
        assert!(source("hong-kong").is_err());
    }

    #[test]
    fn caches_only_images() {
        let images: [&[u8]; 6] =
            [PNG, b"\xff\xd8\xff\xe0\0\x10JFIF", b"GIF89a", b"RIFF\x24\0\0\0WEBPVP8 ", b"\0\0\x01\0\x01\0", b"BM6\0"];
        let exts: Vec<_> = images.iter().map(|bytes| image_ext(bytes)).collect();
        assert_eq!(exts, ["png", "jpg", "gif", "webp", "ico", "bmp"].map(Some));
        let svg = format!("\u{feff}\n<?xml version=\"1.0\"?>\n{SVG}");
        assert_eq!(image_ext(svg.as_bytes()), Some("svg"));
        // 找缓存时每种扩展名都要试
        assert!(exts.iter().flatten().chain(["svg"].iter()).all(|ext| EXTS.contains(ext)));

        // 错误页、网页里的内联 SVG、普通文本都不是图标
        assert_eq!(image_ext(b"404: Not Found"), None);
        assert_eq!(image_ext(format!("<!DOCTYPE html><html><body>{SVG}</body></html>").as_bytes()), None);
        assert_eq!(image_ext(b"<html><head></head></html>"), None);
        assert_eq!(image_ext(b"RIFF\x24\0\0\0WAVE"), None);
        assert_eq!(image_ext(b""), None);
    }

    #[test]
    fn same_icon_same_file() {
        let stem = cache_stem("https://cdn.example/a.png");
        assert!(stem.starts_with(PREFIX) && stem.len() == PREFIX.len() + 32);
        assert_eq!(stem, cache_stem("https://cdn.example/a.png"));
        assert_ne!(stem, cache_stem("https://cdn.example/b.png"));

        let dir = tempfile::tempdir().unwrap();
        assert_eq!(cached(dir.path(), &stem), None);
        let err = store(dir.path(), &stem, b"<p>not found</p>").unwrap_err();
        assert_eq!(err.kind, ErrorKind::Unsupported);
        assert_eq!(cached(dir.path(), &stem), None);

        let path = store(dir.path(), &stem, SVG.as_bytes()).unwrap();
        assert_eq!(path, dir.path().join(format!("{stem}.svg")));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), SVG);
        assert_eq!(cached(dir.path(), &stem), Some(path));
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
