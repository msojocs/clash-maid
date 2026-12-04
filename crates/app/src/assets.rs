//! 界面资源：gpui-kit 的默认图标加上本应用额外用到的 lucide 图标

use std::borrow::Cow;

use gpui_kit::assets::Assets;
use gpui_kit::{AssetSource, Result, SharedString};

gpui_kit::assets::icon_assets!(
    ExtraIcons,
    [
        House,
        Cable,
        ListTree,
        ScrollText,
        Gauge,
        Zap,
        Trash,
        Download,
        Link,
        Activity,
        ArrowUpDown,
        ArrowDownAZ,
        Timer,
        ListFilter,
        LocateFixed,
        Package,
        HeartPulse,
        FileUp,
        ClipboardPaste,
        RotateCw,
        SquarePen,
        X,
        LayoutGrid,
        Monitor,
        MapPin,
        FilePen,
        FileCode,
        Layers,
        ListOrdered,
        Server,
        Boxes,
        GripVertical,
        ArrowUpToLine,
        ArrowDownToLine,
        Pencil,
        Code,
        Dices,
        EthernetPort,
        Wrench,
        RotateCcw,
        Keyboard,
        Columns3Cog,
        Scale,
        FileArchive,
        Waypoints,
        MonitorDown,
        MonitorX,
        LockOpen,
        CircleEllipsis,
        CircleCheck,
        CircleAlert,
        CircleX,
        TriangleAlert,
        Clock,
    ]
);

pub struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some(bytes) = ExtraIcons.load(path)? {
            return Ok(Some(bytes));
        }
        Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut paths = Assets.list(path)?;
        paths.extend(ExtraIcons.list(path)?);
        paths.sort();
        paths.dedup();
        Ok(paths)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::path::Path;

    use gpui_kit::assets::IconName;

    use super::*;

    /// `dir` 下所有 Rust 源文件的内容
    pub(crate) fn sources(dir: &Path, out: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                sources(&path, out);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                out.push(std::fs::read_to_string(&path).unwrap());
            }
        }
    }

    /// 代码里用到的图标都打包了，否则运行时显示空白
    #[test]
    fn used_icons_are_bundled() {
        let mut texts = Vec::new();
        sources(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut texts);
        let mut missing = Vec::new();
        for text in &texts {
            for part in text.split("Lucide::").skip(1) {
                let name: String = part.chars().take_while(char::is_ascii_alphanumeric).collect();
                // 这里的字符串本身
                if name.is_empty() {
                    continue;
                }
                let icon = IconName::ALL.iter().find(|icon| format!("{icon:?}") == name);
                let bundled = icon.is_some_and(|icon| AppAssets.load(&icon.path()).ok().flatten().is_some());
                if !bundled && !missing.contains(&name) {
                    missing.push(name);
                }
            }
        }
        assert!(missing.is_empty(), "{missing:?}");
    }
}
