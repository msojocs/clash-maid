//! 导出诊断信息（docs/06-ui.md 设置“高级”）：选择保存位置后由 cg-core 打包，界面只补充自己知道的信息

use std::path::PathBuf;

use gpui_kit::{App, AsyncApp, Window};
use rust_i18n::t;

use super::{core, notify};

/// 设置页的入口：选择保存位置，默认在下载目录
pub fn export(window: &mut Window, cx: &mut App) {
    let name = format!("clash-master-diagnostics-{}.zip", jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M%S"));
    let dir = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_default();
    let picked = cx.prompt_for_new_path(&dir, Some(&name));
    let about = about(window);
    cx.spawn(async move |cx| {
        let path = match picked.await {
            Ok(Ok(Some(path))) => path,
            // 没有可用的文件选择门户时直接存到默认位置
            Ok(Err(e)) => {
                tracing::warn!("save dialog failed: {e:#}");
                dir.join(name)
            }
            _ => return,
        };
        save(path, about, cx).await;
    })
    .detach();
}

async fn save(path: PathBuf, about: Vec<(String, String)>, cx: &mut AsyncApp) {
    let task = cx.update(|cx| core(cx).export_diagnostics(path.clone(), about));
    let result = task.await;
    cx.update(|cx| match result {
        Ok(()) => notify::success(t!("settings.advanced.diagnostics_done", path = path.display()), cx),
        Err(e) => notify::core_error(&e, cx),
    });
}

/// 写进诊断包 info.yaml 的 app 下
fn about(window: &Window) -> Vec<(String, String)> {
    let mut about = vec![
        ("version".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
        ("gpui-kit".to_owned(), env!("GPUI_KIT_VERSION").to_owned()),
        ("language".to_owned(), rust_i18n::locale().to_string()),
        ("scale-factor".to_owned(), window.scale_factor().to_string()),
    ];
    // 只有 Linux 上拿得到
    if let Some(gpu) = window.gpu_specs() {
        let software = if gpu.is_software_emulated { ", software rendering" } else { "" };
        let gpu = format!("{} ({} {}{software})", gpu.device_name, gpu.driver_name, gpu.driver_info);
        about.push(("gpu".to_owned(), gpu));
    }
    about
}
