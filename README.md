# AI Session Bar

在 Windows 上，用一个会话列表查找和切换 **Codex、Antigravity 和 Claude Desktop（Code）** 的本地对话。每个应用窗口的标题栏都有自己的悬浮条，可以直接看到当前会话、活动状态和剩余额度。

**[下载 Windows x64 版](https://github.com/frankfoxy/ai-session-bar/releases/latest)** · [v0.8.1 更新说明](CHANGELOG.md) · [源码](https://github.com/frankfoxy/ai-session-bar/tree/v0.8.1)

## 功能亮点

- **跨三端找会话**。一个搜索框查三端标题，支持中文、拼音和首字母。记得提问或回复里的原话时，还可以搜 Codex 和 Antigravity 的消息正文。
- **给会话换图标**。给相似标题加上不同的 Emoji，在悬浮条和列表中一眼认出常用会话。
- **用 Tag 组织工作**。按应用、项目、分组和彩色自定义标签缩小范围，多个标签可组合筛选。
- **看进度和额度**。区分运行中、等待输入、失败和刚完成的会话，查看最近活动、模型、Token 速率和额度重置时间。
- **从手机接着聊**。飞书卡片带上会话标题、本轮提问和回复，可把手机消息送回对应的 Codex 或 Antigravity 会话。
- **管理本地会话**。找出占用磁盘最多的 Codex 会话，批量分析、归档、清理或压缩。

![Codex、Antigravity 和 Claude Desktop 各自的标题栏悬浮条](assets/images/preview-multi-provider-bars.png)

## 跨三端搜索与跳转

点悬浮条上的会话名称打开列表。默认显示当前应用的会话，再点一次已选中的来源图标即可查看全部来源。输入标题关键词或拼音首字母，点中结果就能跳到对应应用的原会话。

如果只记得一条报错或回复中的一句话，打开搜索框旁的**正文搜索**，输入其中一段文字。结果会显示命中的消息片段并高亮关键词。

| 可搜索的内容 | Codex | Antigravity | Claude Desktop（Code） |
| --- | --- | --- | --- |
| 会话标题、拼音、首字母 | ✓ | ✓ | ✓ |
| 历史提问与回复正文 | ✓ | ✓（已建索引的消息） | 暂未支持 |

![正文搜索结果中的消息片段与关键词高亮](assets/images/preview-body-search.png)

## 给会话添加图标

点悬浮条或列表中会话名前的图标，打开 Emoji 选择器。例如，用 🐞 标记故障排查，用 📐 标记设计评审。可以搜索或按分类挑选，也可以让程序根据标题推荐、随机选择，或移除已有图标。

![会话图标选择器，可搜索 Emoji 或按分类挑选](assets/images/preview-icons.png)

## 按项目和 Tag 筛选

点击会话行里的标签即可筛选，也可以从左上角的标签图标打开侧栏，按名称或拼音找标签。项目和分组标签由应用提供。点会话行里的 `+`，可以创建彩色自定义标签，也可以把已有标签加到多个会话上。

例如，先点某个**项目**，再点自定义标签**排查**，列表只显示两者都匹配的会话。此时仍可搜索「时序」继续缩小范围。再次点击某个标签就能取消它，清空搜索文字则保留已选标签。

![项目、分组和自定义标签筛选侧栏](assets/images/preview-tags.png)

## 看会话进度、最近消息和额度

- **跟踪进度**。悬停可看最近活动和时间，区分正在处理、等待输入或审批、停止和完成。列表打开期间，后台更新状态时会保持行的位置。
- **预览与切换**。悬停会话行可预览最新提问与 Markdown 回复。展开父会话右侧的箭头可查看子 Agent，也可固定常用会话、切换紧凑视图，或右键复制会话 ID 和可用的深链接。
- **用量与重置**。按应用可用数据展示模型、Token 总量、「实时 / 上轮」速率、5 小时和周额度。Antigravity 可悬停查看各模型额度。Codex 和 Antigravity 的公开重置公告默认来自 NextReset，点击历史记录可读详情。

![会话列表中的图标、项目、最近提问和运行状态](assets/images/readme-session-list-project-tags.png)

[查看额度重置公告示例](assets/images/preview-reset-details.png)

## 飞书通知与手机回复

在「设置 → 扩展 → 消息提醒」选择等待输入、失败、完成或额度重置等事件。飞书卡片以会话标题开头，用应用图标、机器名和标签区分来源，并分区显示本轮提问与回复。也支持飞书群自定义机器人和微信 Server酱 Turbo 通知。

卡片顶部左侧是**原会话的图标和标题**，右侧是**来源应用图标**，下一行显示标签和状态。点击下图可放大查看。Codex 和 Antigravity 两张是手机实收截图，已隐去机器名。Claude 一栏用示例对话展示卡头样式。

| Codex · 实收截图 | Antigravity · 实收截图 | Claude Desktop · 样式示例 |
| --- | --- | --- |
| [![Codex 通知，左侧为 codex session bar 会话标题，右侧为 Codex 图标](assets/images/feishu-notification-codex.png)](assets/images/feishu-notification-codex.png) | [![Antigravity 通知，左侧为 HPSRAMC 会话标题，右侧为 Antigravity 图标](assets/images/feishu-notification-received.png)](assets/images/feishu-notification-received.png) | [![Claude 通知样式示例，左侧为整理发布清单，右侧为橙底 Claude 图标](assets/images/feishu-notification-claude-example.png)](assets/images/feishu-notification-claude-example.png) |

配对飞书应用机器人后，也可以长按通知，引用回复到原会话。Antigravity 支持文字和原生图片附件，Codex 支持文字和本地图片引用，Claude Desktop 卡片提供可用的会话跳转链接。

<details>
<summary>展开飞书应用机器人的配置步骤</summary>

![Session Bar 的消息提醒扩展设置](assets/images/preview-message-notifications.png)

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

</details>

## Codex 会话管理与扩展

从会话列表右上角打开 Session Manager，按磁盘占用或时长排序，筛选普通、归档、异常或孤立会话。选中一批会话即可分析、归档、修复或删除。Codex 关闭后也可独立浏览本地记录。

![Session Manager 中的磁盘占用、记录构成和批量操作](assets/images/preview-session-manager.png)

| 扩展 | 用途 |
| --- | --- |
| 清理与无损压缩 | 分析可回收空间，清理生成文件的差异和可选的命令输入输出，或按大小阈值批量压缩、解压会话。 |
| 容量不足自动继续 | 遇到符合条件的模型容量不足错误时，按设定延迟向原 Codex 会话发送继续消息。 |
| Codex Git 内存防护 | 监测由 Codex 启动的只读 Git 查询，按设置告警或清理异常进程，可查看处理日志。 |
| 桌面设置 | 配置快捷键、开机启动、列宽和刷新频率，在设置里检查 GitHub 更新。 |

## 安装与升级

1. 在 Windows 10/11 x64 上下载发布页的 ZIP，解压到固定目录，运行 `Launch.cmd`。[下载 Windows x64 版](https://github.com/frankfoxy/ai-session-bar/releases/latest)
2. 打开任一受支持的桌面应用即可使用悬浮条。Antigravity 和 Claude Desktop 可在扩展设置中分别开启，未安装时会显示检测状态。
3. 从 0.8.0 或更早版本升级，请先退出旧版，将新包解压到原安装目录。0.8.1 起，设置中的「检查更新」会使用新仓库。

发布包可以直接运行。Codex 的实时状态与桌面控制依赖 App Tools 和 Node.js，通常可使用 Codex 随附的运行时。

<details>
<summary>从源码构建</summary>

安装 Rust MSVC 工具链和 Visual Studio C++ Build Tools 后，在仓库根目录运行以下命令。

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\Build.ps1 -Check
```

</details>

[变更日志](CHANGELOG.md) · [开发与故障排查](DEVELOPMENT.md) · [参与贡献](CONTRIBUTING.md) · [打包与发布](RELEASING.md) · [更多界面截图](assets/images)

Emoji 数据来自 Unicode。[许可说明](UNICODE-LICENSE.txt)
