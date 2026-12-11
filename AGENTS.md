# 开发约定

## UI 组件（GPUI Kit / gpui-component）

- **有现成组件优先使用现成组件**：编写或修改 `crates/app` 的界面时，凡是 `gpui-kit`（即 `gpui_kit::component`，底层为 `gpui-component`）已经提供现成组件或能力（例如 `Notification`、`Dialog` / `AlertDialog`、`Sheet`、`Sidebar`、`TitleBar`、`DataTable`、`Input` / `Editor`、`Select`、`Combobox`、`Switch`、`Checkbox`、`Progress`、`Spinner`、`Tag`、`Tooltip`、`Empty`、`Form`、`SettingPage` 等），必须直接使用现成组件，不要重复造轮子或自行用 `div()` 拼装同等控件。
- 仅在现成组件确实缺失所需能力（例如系统通知需要在无窗口常驻托盘时发送并携带 `SystemNotificationAction` 按钮，而 `gpui-component` 的 `Notification::system()` 依赖窗口且不支持按钮）时，才可直接使用底层 `gpui` API 或自行封装，并需在代码注释中说明原因。
