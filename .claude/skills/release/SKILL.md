---
name: release
description: 发布 Clash Maid 的新版本（正式版、beta、alpha），或排查 Release 工作流失败。当用户要求发版、升版本号、打 v* tag、发布预览版，或 release CI 报错（如 "the tag ... does not match the version ..."）时使用。
---

# 版本发布

发布由 `.github/workflows/release.yml` 完成，设计说明在 `docs/08-roadmap.md` §3。核心规则：**`v<version>` tag 指向的提交里，`Cargo.toml` 的版本必须正好是 `<version>`**。所以先升版本并提交，再打 tag。

| 触发 | `Cargo.toml` 的版本 | 结果 |
| --- | --- | --- |
| 推送 `v*` tag | 与 tag 一致 | 发布该版本，带 `-` 的标记为预发布 |
| 推送 `v*` tag | 与 tag 不一致 | `version` job 失败，什么都不发布 |
| 推送到 main | 预发布版本（`0.2.0-alpha.1`） | 自动发布预览版 `0.2.0-alpha.1.<运行序号>`，不用打 tag |
| 推送到 main | 正式版本（`0.2.0`） | 不构建、不发布 |
| 手动运行 | 任意 | 只构建，产物在 artifact 中 |

推送 main 和 tag 都会公开发布或影响用户收到的更新。用户没有明确要求推送时，做完本地步骤后停下来确认。

## 步骤

以下用 `0.2.0` 举例。

1. **检查状态**：在 main 上，工作区干净，与远端同步，tag 和发布都还不存在。

   ```bash
   git fetch origin && git status -sb
   git ls-remote --tags origin v0.2.0
   gh release view v0.2.0
   gh run list --branch main --limit 5
   ```

2. **升版本**：不要手改文件。

   ```bash
   cargo xtask set-version 0.2.0
   git diff --stat
   ```

   应当正好改动 4 个文件：`Cargo.toml`、`Cargo.lock`、`fuzz/Cargo.lock`、`packaging/linux/io.github.msojocs.clash_maid.metainfo.xml`。metainfo 的日期是 UTC 当天。

3. **本地检查**：

   ```bash
   cargo metadata --locked --format-version 1 > /dev/null
   cargo metadata --manifest-path fuzz/Cargo.toml --locked --format-version 1 > /dev/null
   cargo fmt --all --check
   cargo clippy --workspace --all-targets --locked -- -D warnings
   cargo test --workspace --locked
   cargo xtask licenses --check
   ```

4. **提交并推送 main**，提交信息沿用 `chore: 版本改为 0.2.0`，等这个提交的 CI 通过：

   ```bash
   git push origin main
   gh run list --workflow CI --commit "$(git rev-parse HEAD)"
   gh run watch <run-id> --exit-status
   ```

   版本是预发布版本时，这次推送本身就会发布一个预览版。

5. **核对后打 tag**，只推送这一个 tag，不用 `--tags`：

   ```bash
   git show HEAD:Cargo.toml | grep -m1 '^version = '   # 必须是 "0.2.0"
   git tag v0.2.0 && git push origin v0.2.0
   ```

6. **跟踪并验证**：

   ```bash
   gh run list --workflow Release --branch v0.2.0
   gh run watch <run-id> --exit-status
   gh release view v0.2.0 --json isPrerelease,assets --jq '.isPrerelease, .assets[].name'
   gh release download updater-alpha --pattern latest.json --output - | head -c 300
   ```

   附件应当有：两种架构的 deb、rpm、tar.gz、AppImage，Windows 的安装程序和 zip，以及 `SHA256SUMS` 和 `latest.json`。`updater-alpha` 下的 `latest.json` 应当是新版本。

7. **开始下一个开发周期**（可选，由用户决定）：`cargo xtask set-version 0.3.0-alpha.1`，提交并推送后，main 恢复自动发布预览版。

## 失败处理

先看原因：`gh run view <run-id>`，再 `gh run view <run-id> --log-failed`。runner 分配失败时没有日志，原因在前一条命令的 ANNOTATIONS 里。

- **`the tag vX does not match the version Y`**：打 tag 之前没有升版本。重跑没有用，因为 tag 仍指向旧提交。按步骤 2～4 升版本，再把 tag 移到新提交（见下）。
- **`has no <release> for X`**：metainfo 缺少该版本，说明版本是手改的。改用 `set-version`。
- **`--locked` 报 lock 文件需要更新**：同上，`Cargo.lock` 或 `fuzz/Cargo.lock` 没有同步。
- **runner 分配不到、下载超时等偶发问题**：`gh run rerun <run-id> --failed`。
- **`manifest` job 失败**：发布已经公开，只重跑失败的 job，不要移动 tag。
- **代码或打包脚本的问题**：发布还没有创建时，修复、提交后移动 tag；已经创建时，发一个新版本。

### 移动 tag

只有 `gh release view vX` 显示 `release not found` 时才能移动。已经发布的 tag 不移动，用户可能已经下载，应当发新的版本号。移动远端 tag 之前先得到用户同意。

```bash
gh release view v0.2.0                      # 必须是 release not found
git tag -d v0.2.0
git push origin :refs/tags/v0.2.0
git tag v0.2.0 && git push origin v0.2.0    # 当前提交的版本已经是 0.2.0
```
