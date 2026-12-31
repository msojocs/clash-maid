//! 主窗口：打开、隐藏到托盘、记住位置和大小（docs/06-ui.md §1）

use std::sync::Arc;

use cm_config::AppState;
use cm_config::settings::{CloseBehavior, Page};
use cm_config::state::WindowState;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, DisplayId, Entity, Pixels, TitlebarOptions, Window, WindowBounds,
    WindowDecorations, WindowOptions, point, px, size,
};

use super::AppGlobal;
use crate::models;
use crate::views::MainView;

const DEFAULT_SIZE: (f32, f32) = (1000.0, 680.0);
const MIN_SIZE: (f32, f32) = (800.0, 560.0);
/// 判断保存的位置是否还在某个显示器上时，只看窗口顶部这一条（标题栏）
const TITLE_BAR_HEIGHT: f32 = 40.0;
/// 非最大化窗口高度（或宽度）距离工作区边缘不足该阈值时，视为占满屏幕并回退到舒适尺寸
const FULL_EDGE_EPSILON: f32 = 8.0;
/// 回退默认尺寸时，最多占工作区高度/宽度的比例
const FALLBACK_MAX_RATIO: f32 = 0.85;

pub struct MainWindow {
    pub handle: AnyWindowHandle,
    pub view: Entity<MainView>,
}

pub fn handle(cx: &App) -> Option<AnyWindowHandle> {
    cx.global::<AppGlobal>().window.as_ref().map(|w| w.handle)
}

pub fn view(cx: &App) -> Option<Entity<MainView>> {
    cx.global::<AppGlobal>().window.as_ref().map(|w| w.view.clone())
}

/// 主窗口打开并且在前台
pub fn is_active(cx: &mut App) -> bool {
    handle(cx).is_some_and(|handle| handle.update(cx, |_, window, _| window.is_window_active()).unwrap_or(false))
}

/// 把窗口提到前台。`cx.activate` 在 Windows 上是空实现，需要同时调用 `window.activate_window()`
fn activate(handle: AnyWindowHandle, cx: &mut App) {
    cx.defer(move |cx| {
        if handle.update(cx, |_, window, _| window.activate_window()).is_ok() {
            cx.activate(true);
        }
    });
}

/// 打开主窗口，已经打开时提到前面
pub fn show(cx: &mut App) {
    if let Some(handle) = handle(cx) {
        // 在窗口自己的事件中调用时窗口正在更新，update 会失败，误以为窗口已经关闭就会再打开一个：
        // 按窗口列表判断它是否还在，更新结束后再提到前面
        if cx.windows().contains(&handle) {
            activate(handle, cx);
            return;
        }
        cx.global_mut::<AppGlobal>().window = None;
    }
    if cx.global::<AppGlobal>().window_opening {
        return;
    }
    open(cx);
}

pub fn toggle(cx: &mut App) {
    if handle(cx).is_some() { close(cx) } else { show(cx) }
}

/// 打开窗口并切换到某一页
pub fn go(page: Page, cx: &mut App) {
    if let Some(view) = view(cx) {
        show(cx);
        view.update(cx, |view, cx| view.set_page(page, cx));
    } else {
        cx.global_mut::<AppGlobal>().last_page = Some(page);
        show(cx);
    }
}

/// 窗口收进托盘，应用继续运行
pub fn close(cx: &mut App) {
    if let Some(handle) = handle(cx) {
        let _ = handle.update(cx, |_, window, cx| {
            if hide(window, cx) {
                window.remove_window();
            }
        });
    }
}

/// 保存窗口状态。托盘可用时返回 true，由调用者销毁窗口；否则最小化
fn hide(window: &mut Window, cx: &mut App) -> bool {
    remember(window, cx);
    if cx.global::<AppGlobal>().tray_available {
        true
    } else {
        window.minimize_window();
        false
    }
}

/// 用户点了关闭按钮。
/// 关闭到托盘时由 GPUI 自己走 `remove_window()` 并返回 false，阻止 Windows `DefWindowProcW(WM_CLOSE)`
/// 在 GPUI 清理之前直接销毁 HWND（否则会触发一连串 0x80070578 / 0x80040102 无效句柄错误）
fn should_close(window: &mut Window, cx: &mut App) -> bool {
    match models::settings(cx).general.close_behavior {
        CloseBehavior::Quit => {
            super::quit(cx);
            false
        }
        CloseBehavior::ToTray => {
            if hide(window, cx) {
                window.remove_window();
            }
            false
        }
    }
}

/// 窗口的状态（大小、位置、当前页），写入 state.yaml
pub fn state_edit(window: &Window, cx: &App) -> impl FnOnce(&mut AppState) + Send + use<> {
    let bounds = window.window_bounds().get_bounds();
    let maximized = window.is_maximized();
    let page = view(cx).map(|view| view.read(cx).page());
    let state = WindowState {
        width: bounds.size.width.into(),
        height: bounds.size.height.into(),
        x: bounds.origin.x.into(),
        y: bounds.origin.y.into(),
        maximized,
    };
    move |s: &mut AppState| {
        s.window = Some(state);
        if page.is_some() {
            s.last_page = page;
        }
    }
}

fn remember(window: &Window, cx: &mut App) {
    if let Some(view) = view(cx) {
        let page = view.read(cx).page();
        cx.global_mut::<AppGlobal>().last_page = Some(page);
    }
    let edit = state_edit(window, cx);
    super::core(cx).update_state(edit).detach();
}

fn initial_page(cx: &App) -> Page {
    cx.global::<AppGlobal>().last_page.unwrap_or_else(|| models::settings(cx).general.start_page)
}

fn restore_bounds(saved: Option<&WindowState>, cx: &App) -> (WindowBounds, Option<DisplayId>) {
    let displays: Vec<(DisplayId, Bounds<Pixels>)> =
        cx.displays().into_iter().map(|d| (d.id(), d.visible_bounds())).collect();
    let primary = cx.primary_display().map(|d| (d.id(), d.visible_bounds())).or_else(|| displays.first().copied());
    resolve_window_bounds(saved, &displays, primary)
}

/// 根据保存的窗口状态与当前各显示器的可见工作区（不含任务栏），计算合理的窗口位置、大小与目标显示器。
///
/// 解决两类会导致非最大化窗口高度占满屏幕的问题：
/// 1. Windows 上若未传 `display_id` 或窗口中心不在主显示器，GPUI 会回退到 `DEFAULT_WINDOW_SIZE`（1536×1095）
///    并贴满屏幕高度；
/// 2. 贴边吸附、切换分辨率/DPI 或此前异常保存导致非最大化高度已占满工作区时，回退到舒适高度并限制在工作区内。
fn resolve_window_bounds(
    saved: Option<&WindowState>,
    displays: &[(DisplayId, Bounds<Pixels>)],
    primary: Option<(DisplayId, Bounds<Pixels>)>,
) -> (WindowBounds, Option<DisplayId>) {
    let comfortable =
        |default: f32, min: f32, avail: f32| -> f32 { default.min(avail * FALLBACK_MAX_RATIO).max(min.min(avail)) };

    let Some(saved) = saved else {
        let Some((id, area)) = primary else {
            let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)));
            return (WindowBounds::Windowed(bounds), None);
        };
        let w = comfortable(DEFAULT_SIZE.0, MIN_SIZE.0, f32::from(area.size.width));
        let h = comfortable(DEFAULT_SIZE.1, MIN_SIZE.1, f32::from(area.size.height));
        let bounds = centered_in(area, w, h);
        return (WindowBounds::Windowed(bounds), Some(id));
    };

    let raw_w = if saved.width.is_finite() { saved.width } else { DEFAULT_SIZE.0 };
    let raw_h = if saved.height.is_finite() { saved.height } else { DEFAULT_SIZE.1 };
    let raw_x = if saved.x.is_finite() { saved.x } else { 0.0 };
    let raw_y = if saved.y.is_finite() { saved.y } else { 0.0 };

    let raw_bounds =
        Bounds::new(point(px(raw_x), px(raw_y)), size(px(raw_w.max(MIN_SIZE.0)), px(raw_h.max(MIN_SIZE.1))));
    let title_bar = Bounds::new(raw_bounds.origin, size(raw_bounds.size.width, px(TITLE_BAR_HEIGHT)));

    // 优先选包含窗口中心点的显示器，其次选与标题栏相交的显示器，否则回退到主显示器
    let matched = displays
        .iter()
        .find(|(_, area)| area.contains(&raw_bounds.center()))
        .or_else(|| displays.iter().find(|(_, area)| area.intersects(&title_bar)))
        .copied();
    let Some((display_id, area)) = matched.or(primary) else {
        let w = raw_w.max(MIN_SIZE.0);
        let h = raw_h.max(MIN_SIZE.1);
        let bounds = Bounds::new(point(px(raw_x), px(raw_y)), size(px(w), px(h)));
        let wb = if saved.maximized { WindowBounds::Maximized(bounds) } else { WindowBounds::Windowed(bounds) };
        return (wb, None);
    };

    let avail_w = f32::from(area.size.width);
    let avail_h = f32::from(area.size.height);
    let min_w = MIN_SIZE.0.min(avail_w);
    let min_h = MIN_SIZE.1.min(avail_h);

    let full_w = raw_w >= avail_w - FULL_EDGE_EPSILON;
    let full_h = raw_h >= avail_h - FULL_EDGE_EPSILON;
    let w = if full_w { comfortable(DEFAULT_SIZE.0, MIN_SIZE.0, avail_w) } else { raw_w.clamp(min_w, avail_w) };
    let h = if full_h { comfortable(DEFAULT_SIZE.1, MIN_SIZE.1, avail_h) } else { raw_h.clamp(min_h, avail_h) };

    let bounds = if matched.is_some() {
        let area_x = f32::from(area.origin.x);
        let area_y = f32::from(area.origin.y);
        let x = if full_w {
            area_x + ((avail_w - w) / 2.0).max(0.0)
        } else {
            raw_x.clamp(area_x, area_x + (avail_w - w).max(0.0))
        };
        let y = if full_h {
            area_y + ((avail_h - h) / 2.0).max(0.0)
        } else {
            raw_y.clamp(area_y, area_y + (avail_h - h).max(0.0))
        };
        Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
    } else {
        centered_in(area, w, h)
    };

    let wb = if saved.maximized { WindowBounds::Maximized(bounds) } else { WindowBounds::Windowed(bounds) };
    (wb, Some(display_id))
}

fn centered_in(area: Bounds<Pixels>, w: f32, h: f32) -> Bounds<Pixels> {
    let x = f32::from(area.origin.x) + ((f32::from(area.size.width) - w) / 2.0).max(0.0);
    let y = f32::from(area.origin.y) + ((f32::from(area.size.height) - h) / 2.0).max(0.0);
    Bounds::new(point(px(x), px(y)), size(px(w), px(h)))
}

fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let size = 64;
    image::RgbaImage::from_raw(size, size, cm_platform::icon::rgba(cm_platform::icon::APP_COLOR, size)).map(Arc::new)
}

fn open(cx: &mut App) {
    let saved = super::core(cx).app_state().borrow().window;
    let (bounds, display_id) = restore_bounds(saved.as_ref(), cx);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        display_id,
        window_min_size: Some(size(px(MIN_SIZE.0), px(MIN_SIZE.1))),
        window_decorations: Some(WindowDecorations::Client),
        app_id: Some(cm_platform::APP_ID.to_owned()),
        icon: window_icon(),
        titlebar: Some(TitlebarOptions { title: Some(cm_platform::APP_NAME.into()), ..TitleBar::title_bar_options() }),
        ..TitleBar::window_options()
    };
    let page = initial_page(cx);
    cx.global_mut::<AppGlobal>().window_opening = true;
    let opened = gpui_kit::open_window(options, cx, move |window, cx| {
        window.on_window_should_close(cx, should_close);
        cx.new(|cx| MainView::new(page, window, cx))
    });
    cx.spawn(async move |cx| {
        let result = opened.await;
        cx.update(|cx| {
            let global = cx.global_mut::<AppGlobal>();
            global.window_opening = false;
            match result {
                Ok((handle, view)) => {
                    let target_page = global.last_page;
                    global.window = Some(MainWindow { handle, view: view.clone() });
                    if let Some(target_page) = target_page
                        && target_page != page
                    {
                        view.update(cx, |view, cx| view.set_page(target_page, cx));
                    }
                    activate(handle, cx);
                    super::update::show_pending(cx);
                }
                Err(e) => tracing::error!("cannot open the main window: {e:#}"),
            }
        });
    })
    .detach();
}

/// Linux 上客户端绘制的关闭按钮不经过 `on_window_should_close`
pub fn on_close_button(window: &mut Window, cx: &mut App) {
    should_close(window, cx);
}

#[cfg(target_os = "macos")]
pub fn minimize(cx: &mut App) {
    if let Some(handle) = handle(cx) {
        let _ = handle.update(cx, |_, window, _| window.minimize_window());
    }
}

#[cfg(target_os = "macos")]
pub fn zoom(cx: &mut App) {
    if let Some(handle) = handle(cx) {
        let _ = handle.update(cx, |_, window, _| window.zoom_window());
    }
}

#[cfg(target_os = "macos")]
pub fn toggle_fullscreen(cx: &mut App) {
    if let Some(handle) = handle(cx) {
        let _ = handle.update(cx, |_, window, _| window.toggle_fullscreen());
    }
}

pub fn watch_closed(cx: &mut App) {
    cx.on_window_closed(|cx, id| {
        let global = cx.global_mut::<AppGlobal>();
        if global.window.as_ref().is_some_and(|w| w.handle.window_id() == id) {
            global.window = None;
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display(id: u64, x: f32, y: f32, w: f32, h: f32) -> (DisplayId, Bounds<Pixels>) {
        (DisplayId::new(id), Bounds::new(point(px(x), px(y)), size(px(w), px(h))))
    }

    #[test]
    fn full_height_windowed_state_resets_to_comfortable_height() {
        let primary = display(1, 0.0, 0.0, 1920.0, 1032.0);
        let saved = WindowState { width: 1000.0, height: 1032.0, x: 200.0, y: 0.0, maximized: false };
        let (wb, did) = resolve_window_bounds(Some(&saved), &[primary], Some(primary));
        assert_eq!(did, Some(primary.0));
        let WindowBounds::Windowed(b) = wb else { panic!("expected windowed") };
        assert_eq!(f32::from(b.size.width), 1000.0);
        assert_eq!(f32::from(b.size.height), DEFAULT_SIZE.1);
        assert!(f32::from(b.origin.y) > 0.0);
    }

    #[test]
    fn secondary_monitor_keeps_display_id_and_position() {
        let primary = display(1, 0.0, 0.0, 1920.0, 1032.0);
        let secondary = display(2, 1920.0, 0.0, 1920.0, 1032.0);
        let saved = WindowState { width: 1100.0, height: 720.0, x: 2100.0, y: 120.0, maximized: false };
        let (wb, did) = resolve_window_bounds(Some(&saved), &[primary, secondary], Some(primary));
        assert_eq!(did, Some(secondary.0));
        let WindowBounds::Windowed(b) = wb else { panic!("expected windowed") };
        assert_eq!((f32::from(b.origin.x), f32::from(b.origin.y)), (2100.0, 120.0));
        assert_eq!((f32::from(b.size.width), f32::from(b.size.height)), (1100.0, 720.0));
    }

    #[test]
    fn high_dpi_small_screen_clamps_default_height() {
        let primary = display(1, 0.0, 0.0, 1280.0, 672.0);
        let (wb, did) = resolve_window_bounds(None, &[primary], Some(primary));
        assert_eq!(did, Some(primary.0));
        let WindowBounds::Windowed(b) = wb else { panic!("expected windowed") };
        assert!(f32::from(b.size.height) < 672.0);
        assert!(f32::from(b.size.height) >= MIN_SIZE.1);
    }
}
