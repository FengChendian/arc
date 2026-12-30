# Arc 的 Finder 按需同步盘

面向 Apple Silicon（arm64），最低版本 macOS 15。主程序继续使用 Rust 和 GPUI，扩展采用 Apple 的 [Replicated File Provider](https://developer.apple.com/documentation/fileprovider/replicated-file-provider-extension)。Windows 保留原来的 NTFS、CFAPI、凭据管理器和发布任务。

## 使用方式

1. 在 Arc 添加云端存储。密钥写入本机钥匙串。Windows 上保存的凭据不随项目转移，在 Mac 上需单独配置。
2. 创建项目或库时选择「接入已有目录」或「创建空盘」。一个绑定对应一个独立的 Finder 位置，由系统决定本地路径。要上传已有本地文件，先创建空盘，再将文件复制进去。
3. 初次接入未经 Arc 管理的目录会流式读取正文计算摘要并建立版本日志。已建索引的项目按元数据列举，打开文件时下载指定版本。文件和目录改名或在同一同步盘内移动时，内容未变的普通文件由云端复制，目录中的规则文件复用已校验的本地规则缓存。
4. 远端变化由 Arc 启动检查、手动检查、可选的定期检查和 Finder 请求新目录列表时发现。需要无人操作时定期刷新，请保持 Arc 运行并开启定期检查。没有独立常驻轮询服务或云端推送。
5. 本地保存通过扩展上传。网络中断时 Finder 可继续编辑已下载文件，未提交的更改需等待系统重试。云端冲突和批量删除在 Arc 内处理。
6. 解绑时先检查待提交数据，再以 [preserveDirtyUserData](https://developer.apple.com/documentation/fileprovider/nsfileprovidermanager/domainremovalmode/preservedirtyuserdata) 移除对应域。已同步缓存会被移除，云端对象保留。需要保留本地完整副本时，请在解绑前将文件复制到域外。

## 代码与数据边界

| 位置 | 职责 |
|---|---|
| [Platform.swift](../macos/Platform.swift) 和 [apple.rs](../src/apple.rs) | 获取共享容器、读写钥匙串、注册、通知和移除指定域 |
| [Provider.swift](../macos/Provider.swift) | 系统回调、文件元数据、目录和工作集枚举、临时下载 URL |
| [provider.rs](../src/provider.rs) 和 [ArcProvider.h](../macos/ArcProvider.h) | 构建扩展使用的 Rust 动态库和 C 接口，不启动 GPUI |
| [finder/request.rs](../src/sync/finder/request.rs) | 校验域、项目、版本及文件名，暂存上传，处理增删改和移动 |
| [finder/catalog.rs](../src/sync/finder/catalog.rs) | 持久化 Finder 项目 ID、父子关系、变更序号和删除记录 |
| [reconcile.rs](../src/sync/reconcile.rs) 和 [history](../src/sync/history) | 两个平台共用版本决策、提交恢复、冲突处理和删除审核 |

沿用 [Arc 版本协议](hash-sync.md)。远端普通对象存正文，`.arcsync/` 存项目和路径日志。OSS 使用追加日志，兼容 S3 的服务需支持条件写入。云端不保存 Finder 专用 ID，也不改变 Windows 客户端读取的协议版本。受管项目应只通过支持同一协议的 Arc 客户端写入。

两个进程通过 [App Group](https://developer.apple.com/documentation/technologyoverviews/shared-data) 共享配置和私有状态，使用 [Keychain Access Group](https://developer.apple.com/documentation/security/sharing-access-to-keychain-items-among-a-collection-of-apps) 共享凭据。JSON 文件中不保存密钥。主程序独占工作区写锁，扩展只读工作区配置。域写入共用 `sync.lock`，索引使用同目录临时文件原子替换，避免主程序和扩展同时发布。

```text
<App Group>/ArcSync/
  workspace.json
  workspace.s3.json
  workspace.domains/<drive_id>/
    .arcsync/
      sync.lock
      versions.json
      history/<drive_id>/
      finder.json
      provider-event
    <路径摘要>                  待提交正文，成功后清理
```

- `drive_id` 同时用于域标识和私有目录校验。扩展按 ID 找到已绑定项目，再从对应存储配置中恢复密钥。
- Finder 目录的可见内容来自已提交的版本。扩展不会通过查找本地缺失文件生成删除。系统回收缓存没有删除语义，只有明确的删除或移动回调会提交本地删除意图。
- 目录中的文件使用持久化 UUID 标识。本机正常改名保留 ID，其他设备通过路径协议进行的改名可能显示为删除和新建。目录版本包含子树变化，过期的整目录操作会被拒绝。
- 增量游标由索引代次 UUID 与序号组成。跨代或未来游标会过期。超过 8192 条删除记录时重置代次，触发重新枚举。
- 下载复用冲突导出的指定版本读取，检查日志头、ETag、字节数和 SHA-256。系统只收到完整且验证成功的临时文件。缓存回收由系统负责，参见 [Apple 的同步流程](https://developer.apple.com/videos/play/wwdc2021/10182/)。
- 两端沿用 Windows 文件名限制，比较路径时统一转为小写并按 NFC 规范化，保留云端原始键。文件和文件夹均可只改大小写，本机改名保留 Finder 项目 ID 和 Arc 版本历史。仅改变 Unicode 规范形式仍需经中间名。拒绝通过扩展写入符号链接、`.DS_Store` 和 `._*`。
- Finder 在暂存前拒绝移入排除范围的操作。Windows 在文件系统改名后核对被排除的占位文件，发现原对象将被删除或覆盖时暂停同步。将占位文件移回原路径或调整 `.ignore` 后重新检查。
- 当前只同步普通文件正文和目录。Finder 标签、扩展属性、资源分叉及软件包的原子语义不在协议内。多文件移动按路径提交，中断后可能暂时同时出现新旧路径。大目录索引使用整份 JSON，首次枚举和批量操作的耗时需要在目标规模上实测。

## 构建与签名

在 Apple Silicon Mac 安装完整 Xcode、命令行工具、Rust stable 和 Python 3。检查构建会创建临时应用包、执行本地签名及结构检查，随后清理，不注册 Finder 域。

```bash
rustup target add aarch64-apple-darwin
export MACOSX_DEPLOYMENT_TARGET=15.0
cargo test --locked --target aarch64-apple-darwin --bin arc
bash macos/build.sh --check
```

[macOS CI](../.github/workflows/check-macos-arm64.yml) 在相关 PR 或手动触发时执行上述检查。Windows 安装包和标签发布流程不依赖该任务。构建脚本将扩展放在 `Arc.app/Contents/PlugIns/ArcFileProvider.appex`，两个进程分别从自己的 Frameworks 目录加载原生库。

正式分发须使用签名团队实际注册的标识与配置。主程序 Bundle ID 为 `ARC_BUNDLE_ID`，扩展追加 `.FileProvider`。两个描述文件均需授权相同的 App Group 和 `<Team ID>.<主程序 Bundle ID>` 钥匙串访问组。两者启用沙盒和网络客户端权限，主程序还需要用户选择文件的读写权限。以下为变量示例。

```bash
export ARC_TEAM_ID="ABCDEFGHIJ"
export ARC_BUNDLE_ID="com.example.ArcSync"
export ARC_GROUP_ID="group.com.example.ArcSync"
export ARC_SIGN_IDENTITY="Developer ID Application: Example (ABCDEFGHIJ)"
export ARC_APP_PROFILE="/path/Arc.provisionprofile"
export ARC_EXTENSION_PROFILE="/path/ArcFileProvider.provisionprofile"
bash macos/build.sh
```

输出在 `target/aarch64-apple-darwin/release/Arc-<版本>-arm64.dmg`。若指定 `ARC_NOTARY_PROFILE`，发布脚本还会使用对应钥匙串配置向 Apple 提交公证并装订结果。描述文件、证书、密钥和公证配置不得提交到仓库。

## 发布前验收

所有验证都使用新建临时目录、独立测试配置和环回模拟对象存储。不得读取现有应用配置、密钥或实际同步目录，不连接真实 Bucket。原生验收应使用独立测试签名、Bundle ID、App Group、钥匙串组和临时测试用户。记录每个测试域 ID，无论测试成功或失败都要移除本次创建的域、确认域列表中已不存在这些 ID，清理凭据及临时目录。不要调用全局删除所有域的 API。

| 检查 | 通过条件 |
|---|---|
| [Rust 测试](../src/sync/tests/finder.rs) | 版本下载、并发冲突恢复、目录过期、删除审核、名称碰撞、索引游标和条件读取失败符合预期 |
| arm64 原生构建 | 主程序、扩展、两个动态库可链接，签名和权限校验通过 |
| 签名后加载 | 系统识别扩展，添加、重启、禁用、恢复和解绑只影响目标域 |
| 下载与回收 | 已索引目录列举不下载文件正文，离线和错误版本不交付损坏文件，回收不产生远端删除 |
| 跨客户端 | 两个隔离客户端共享同一个模拟存储，修改、改名、删除和冲突解决后正文及提交版本一致 |
| 中断恢复 | 中途停止扩展、网络失败、磁盘空间不足以及解绑重试均保留待处理数据 |
| Windows 回归 | 默认测试与独立 NTFS 临时目录上的 CFAPI 按需读取、编辑、冲突和解绑测试通过 |

仅凭 Windows 上的 Rust 测试无法确认 Swift SDK 兼容性、签名授权、系统扩展加载或 Finder 行为。正式发布前需完成以上原生验收。
