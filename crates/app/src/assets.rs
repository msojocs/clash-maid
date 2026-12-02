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
