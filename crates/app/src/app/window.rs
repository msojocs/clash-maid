//! 主窗口：打开、隐藏到托盘、记住位置和大小（docs/06-ui.md §1）

use std::sync::Arc;

use cm_config::AppState;
use cm_config::settings::{CloseBehavior, Page};
use cm_config::state::WindowState;
use gpui_kit::component::TitleBar;
use gpui_kit::{
    AnyWindowHandle, App, AppContext as _, Bounds, Entity, TitlebarOptions, Window, WindowBounds, WindowDecorations,
    WindowOptions, point, px, size,
};

use super::AppGlobal;
use crate::models;
use crate::views::MainView;

const DEFAULT_SIZE: (f32, f32) = (1000.0, 680.0);
const MIN_SIZE: (f32, f32) = (800.0, 560.0);
/// 判断保存的位置是否还在某个显示器上时，只看窗口顶部这一条（标题栏）
const TITLE_BAR_HEIGHT: f32 = 40.0;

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

fn restore_bounds(saved: &WindowState, cx: &App) -> WindowBounds {
    let window_size = size(px(saved.width.max(MIN_SIZE.0)), px(saved.height.max(MIN_SIZE.1)));
    let title_bar = Bounds::new(point(px(saved.x), px(saved.y)), size(window_size.width, px(TITLE_BAR_HEIGHT)));
    // 显示器拔掉之后，保存的位置可能已经不在屏幕上
    let visible = cx.displays().iter().any(|display| display.bounds().intersects(&title_bar));
    let bounds =
        if visible { Bounds::new(title_bar.origin, window_size) } else { Bounds::centered(None, window_size, cx) };
    if saved.maximized { WindowBounds::Maximized(bounds) } else { WindowBounds::Windowed(bounds) }
}

fn window_icon() -> Option<Arc<image::RgbaImage>> {
    let size = 64;
    image::RgbaImage::from_raw(size, size, cm_platform::icon::rgba(cm_platform::icon::APP_COLOR, size)).map(Arc::new)
}

fn open(cx: &mut App) {
    let saved = super::core(cx).app_state().borrow().window;
    let bounds = match &saved {
        Some(saved) => restore_bounds(saved, cx),
        None => WindowBounds::centered(None, size(px(DEFAULT_SIZE.0), px(DEFAULT_SIZE.1)), cx),
    };
    let options = WindowOptions {
        window_bounds: Some(bounds),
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
