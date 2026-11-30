# AI Session Bar

**在 Windows 上统一查看和切换 Codex、Antigravity 和 Claude Desktop 的本地会话。**

每个桌面窗口都有自己的悬浮条。看一眼就知道哪个会话正在运行、哪个需要你回答。点会话名称打开列表，用项目、分组和自定义标签（Tag）缩小范围，再按标题、拼音或正文找到要接着处理的对话。

**[源码版本 v0.8.1](https://github.com/frankfoxy/ai-session-bar/tree/v0.8.1)** · [已发布的 Windows 安装包](https://github.com/frankfoxy/ai-session-bar/releases/latest) · [v0.8.1 变更说明](CHANGELOG.md)

![Codex、Antigravity 和 Claude Desktop 的悬浮条示例](assets/images/preview-multi-provider-bars.png)

从 0.8.0 或更早版本升级时，请从发布页手动下载一次。旧版更新器会校验原仓库的下载地址，0.8.1 起使用新仓库检查更新。

## 用标签找到会话

例如，要找回某个项目上次排查时序问题的对话，可以先点项目标签，再选自己加的「排查」标签。列表只保留**同时带有这两个标签**的会话。在会话搜索框输入「时序」，还能继续缩小范围。

| 想做什么 | 在会话列表里怎么操作 |
| --- | --- |
| 找到同一项目或分组的会话 | 直接点会话行里的标签，或点列表左上角的标签图标，从侧栏的「项目」「分组」「自定义标签」中选择。标签名称支持拼音搜索。 |
| 按自己的工作方式分类 | 点会话行的 `+`，选已有标签，或输入名称、选颜色创建新标签。同一会话可以有多个自定义标签，项目和分组标签由应用提供，在这里为只读。 |
| 组合或取消筛选 | 连点多个标签取交集，再点已选标签可取消该项。清空会话搜索文字会保留已选标签，方便换关键词继续找。 |
| 跨应用查找 | 列表默认按打开它的应用筛选。在标签侧栏点来源图标可切换应用，再点已选来源可查看全部来源，并继续按标签筛选。 |

![会话列表的标签筛选侧栏](assets/images/preview-tags.png)

## 主要功能

- **三端会话切换**。从 Codex Desktop、Antigravity 或 Claude Desktop（Code）打开列表，默认只显示当前应用的会话。可通过来源图标切换到其他应用，点击会话后跳转到对应的桌面窗口。
- **实时状态与模型**。悬浮条和列表标记运行、等待输入、等待审批、停止、失败和新完成。悬停可查看最近活动与时间。支持的会话显示模型简称、推理强度、累计 Token，以及「实时速率 / 上一轮速率」。
- **搜索标题与正文**。记得名称时可直接输入中文、拼音或拼音首字母。只记得对话里的某句话时，可在支持正文索引的会话中打开正文搜索，查看高亮的命中内容。
- **列表排序与子 Agent**。列表可按最近使用、磁盘占用或总时长排序。打开列表期间，后台状态更新会保留当前行的位置。点父会话右侧的展开按钮，可在它下方查看所属子 Agent。
- **会话预览与快捷操作**。悬停查看最新提问和回复，支持 Markdown 预览。可固定常用会话、选择 Emoji、右键复制带来源前缀的会话 ID，或在应用支持时复制会话链接。
- **额度与重置公告**。在各自悬浮条查看可用的 5 小时和周额度，以及临近重置的倒计时。Antigravity 可悬停查看各模型的额度。公开重置跟踪默认使用 NextReset，Codex 和 Antigravity 各自显示公告，点击历史记录可查看详情。

## 扩展功能

| 功能 | 能做什么 |
| --- | --- |
| **消息提醒** | 在「设置 → 扩展 → 消息提醒」配置飞书应用机器人、群自定义机器人或微信 Server酱 Turbo，接收等待输入、失败、完成和额度重置提醒。飞书卡片先显示会话标题，下方用标签展示应用、来源电脑和会话标签，并附上可用的提问、回复与会话链接。 |
| **Codex Session Manager** | 筛选普通、归档、异常和孤立会话，查看磁盘占用、使用时长和记录构成，并批量分析、归档、修复或删除。 |
| **清理与无损压缩** | 分析可回收空间，清理会话记录中的生成文件差异和可选的命令输入输出，支持按大小阈值批量压缩及解压。 |
| **容量不足自动继续** | 经启用后，在符合条件的模型容量不足失败发生时，按设定延迟在原 Codex 会话中追加继续消息，并保留操作记录。 |
| **Codex Git 内存防护** | 监测由 Codex 启动的只读 Git 查询，按设置告警或清理异常进程，可在防护日志中查看处理记录。 |
| **桌面集成与更新** | 支持快捷键、开机启动、紧凑列表、列宽和刷新设置，以及通过 GitHub Releases 检查更新。 |

## 界面截图

**会话列表、项目标签与最近提问**

![按项目和标签组织的详细会话列表](assets/images/readme-session-list-project-tags.png)

**公开重置历史与选中公告详情**

![可滚动的重置动态列表和选中公告](assets/images/preview-reset-details.png)

**Session Manager 磁盘分析与批量操作**

![Codex Session Manager](assets/images/preview-session-manager.png)

[消息提醒设置](assets/images/preview-message-notifications.png) · [会话图标选择器](assets/images/preview-icons.png) · [更多界面截图](assets/images)

## 从飞书回复桌面会话

配对飞书应用机器人后，所有已开启的飞书通知都会发到应用机器人的**私聊**。可在飞书私聊中回复对应的 Codex 或 Antigravity 会话。直接发送消息会按选中的通知或最近一条会话通知确定目标。Claude Desktop 通知卡片提供跳转入口。

1. 在[飞书开发者后台](https://open.feishu.cn/app)创建企业自建应用，添加「机器人」能力，申请「以应用的身份发消息」`im:message:send_as_bot` 和「获取用户发给机器人的单聊消息」`im:message.p2p_msg:readonly`。将应用可用范围设为需要使用的人。 [飞书配置指南](https://open.feishu.cn/document/uAjLw4CM/ukzMukzMukzM/feishu-cards/quick-start)
2. 在 Session Bar 安装目录（和 `Launch.cmd` 同一层）装一次飞书官方 Node SDK。此命令需要 Node.js 和 npm。 [官方 Node SDK](https://github.com/larksuite/node-sdk)

   ```powershell
   npm.cmd install --prefix .\feishu-sdk --ignore-scripts --no-save --no-package-lock --no-audit --no-fund @larksuiteoapi/node-sdk@1.77.0
   ```

3. 在「设置 → 扩展 → 消息提醒」开启「飞书私聊通知与会话回复」，填入开发者后台的 **App ID** 和 **App Secret**，先留空 Open ID 并保存。
4. 回到飞书应用的「事件与回调 → 事件配置」，选择「使用长连接接收事件」并添加「接收消息」`im.message.receive_v1`。要启用卡片上的「回复」，在「回调配置」中也选择长连接并订阅「卡片回传交互」`card.action.trigger`。要显示应用图标，为租户令牌添加 `im:resource` 权限。创建版本并发布，飞书验证长连接时保持 Session Bar 运行。 [飞书长连接指南](https://open.feishu.cn/document/event-subscription-guide/callback-subscription/callback-overview)
5. 在飞书里打开这只**应用机器人**的私聊，发 `/whoami`。把机器人返回的 `ou_…` 填入 Open ID 并保存，再按需勾选「任务完成」等通知。私聊配置就绪后，「测试私聊」会把测试消息发给配对的账号。
6. 手机点卡片里的「回复」会选中该会话，十分钟内在机器人私聊里直接发送下一条文字、图片或图文。也可以长按会话通知，使用飞书的引用回复。图片转发需要为应用开通租户令牌的「读取单聊和群组消息」`im:message:readonly` 权限。每条支持最多 4 张图片，单张上限 10 MB，合计上限 24 MB。 [飞书消息资源接口](https://open.feishu.cn/document/uAjLw4CM/ukTMukTMukTM/reference/im-v1/message-resource/get)
7. Session Bar 在后台按 ID 投递。Antigravity 桌面回复支持文字、图片和图文混发，图片作为原会话的附件显示。首次使用或升级 Sidecar 时，运行 `codex-session-bar.exe --install-antigravity-feishu-sidecar`，并保持 Antigravity 打开。Codex 接收本地文件引用，并在回复中展示图片。参考图片文件在约 24 小时后清理。电脑和 Session Bar 需在线。成功投递后静默处理，失败或投递未确认时机器人会提示。应用机器人按设置的 Open ID 校验来信。

## 快速开始

1. 在 Windows 10/11 x64 上，从 [GitHub Releases](https://github.com/frankfoxy/ai-session-bar/releases) 下载 Windows x64 压缩包，解压后运行 `Launch.cmd`。这里提供已上传的安装包，源码标签对应的版本见 [GitHub Tags](https://github.com/frankfoxy/ai-session-bar/tags)。
2. 打开任意已安装的受支持桌面应用。点击悬浮条的会话名称打开列表，或在设置中配置快捷键。Antigravity 与 Claude Desktop 集成可在扩展中分别开关，未安装时设置会显示检测状态。
3. 在会话列表右上角进入 Session Manager。Codex 关闭后，仍可独立浏览和分析本地 Codex 会话。部分修改操作要求可靠识别会话状态，删除前需要手动确认。

安装包无需 Rust、Python 或 Qt。Codex 的实时状态与桌面控制需要可用的 App Tools 和 Node.js 运行时，通常可使用 Codex 随附的运行时。模型、Token 速率、额度和链接按各应用可提供的数据展示。

从源码构建需要 Rust MSVC 和 Visual Studio C++ Build Tools。请在版本对应的源码目录中运行以下命令。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\Build.ps1 -Check
```

[变更日志](CHANGELOG.md) · [开发与故障排查](DEVELOPMENT.md) · [参与贡献](CONTRIBUTING.md) · [打包与发布](RELEASING.md)

截图使用示例会话与数据。Emoji 数据来自 [Unicode](https://unicode.org/Public/emoji/latest/)，许可见 [UNICODE-LICENSE.txt](UNICODE-LICENSE.txt)。
