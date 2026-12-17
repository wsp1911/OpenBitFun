# GitHub 和飞书项目收件箱

`openbitfun-project-agent` 是可独立运行的本机宿主。在同一进程内使用 [Threadport](https://github.com/wsp1911/threadport) 校验消息和路由回帖，使用 [ProjectHost](../../../docs/architecture/agent-runtime-deployment-design.md) 运行一个项目主会话和多个 Worker。无需启动桌面端或 CLI。默认产品不会开启监听。

## 启动

1. 准备有提交记录的本机 Git 仓库和仓库外的私有状态目录。只允许运行用户访问该目录，例如在 Unix 上使用 `umask 077`。消息、回帖、模型历史和授权记录会明文落盘。不要在目标仓库内保存宿主配置或密钥。
2. 复制 [example.json](example.json) 到可信目录。填写绝对路径、项目名、绑定范围和允许的用户 ID。删除不用的渠道。选择本机 OpenBitFun 中已配置、支持工具调用的模型 ID。使用 `primary` 时，每次启动都会解析当时的主模型。
3. 按下表通过环境变量注入凭据。首次测试可将所有 `reply` 设为 `false`，只接收输入。只要对应渠道有启用回帖的规则，就需要其回帖凭据。
4. 在 OpenBitFun 仓库根目录运行以下命令。省略 `--console` 可无交互运行，所有文件访问默认拒绝。按 Ctrl+C 停止收件，等待已启动的轮次结束。

```sh
cargo run --locked -p openbitfun-project-agent -- /absolute/path/inbox.json --console
```

| 渠道及 POST 路径 | 接收凭据 | 回帖凭据 |
| --- | --- | --- |
| GitHub `/hooks/github` | `GITHUB_WEBHOOK_SECRET`、`GITHUB_BOT_LOGIN`（不含 @）、`GITHUB_BOT_ID`（数字） | `GITHUB_REPLY_TOKEN` |
| 飞书 `/hooks/feishu` | `FEISHU_APP_ID`、`FEISHU_TENANT_KEY`、`FEISHU_BOT_OPEN_ID`、`FEISHU_ENCRYPT_KEY`、`FEISHU_VERIFICATION_TOKEN` | `FEISHU_APP_SECRET` |

只监听 `127.0.0.1:<port>`。通过 HTTPS 反向代理仅暴露所需路径，原样转发请求体、事件类型、签名、时间戳和 nonce。保持宿主时钟准确。每个状态目录只运行一个实例，支持一个 GitHub 机器人和一个飞书应用与租户。更换身份时使用新目录。HTTP 200 表示已处理平台握手、忽略事件或持久化接收决定，含拒绝和去重。派工、执行和回帖异步进行。

## 绑定和授权

- GitHub 订阅 `issues`、`pull_request` 的 opened，以及 `issue_comment`、`pull_request_review_comment` 的 created。使用正文开头的 `@机器人登录名` 唤起。路径按仓库数字 ID、Issue 或 PR 编号、行内讨论根评论 ID 排列，全部使用字符串。PR 普通评论和行内讨论独立跟踪。
- 飞书使用加密事件回调，订阅 v2 的 `im.message.receive_v1` 文本消息。私聊直接寻址，群聊需要真实的机器人 @ 提及。路径为 chat_id 和根消息 ID。只收到 @ 事件的机器人无法处理未送达的普通跟帖。
- 每条绑定的 `path` 可以是完整路径或非空前缀。最长匹配唯一生效。更精确的规则被禁用或拒绝访问时，不回退到宽规则。绑定的 `actors` 使用 GitHub 用户数字 ID 或飞书 open_id。项目还会检查带渠道前缀的 `policy.actors`。
- `project:demo` 将消息交给同一主会话。新请求要显式寻址。项目绑定设为 `require_addressed: false` 可让已授权用户在已关联的线程里继续补充。主会话可直接答复，也可派给独立 Worker，收到报告后再回原讨论。
- `session:discussion` 在此宿主的私有存储中创建或复用一个普通对话，无项目工具。示例中 GitHub #77 的请求只进入该对话。这里的名称不能用来接管已有桌面会话。
- 共享同一项目或同名普通对话的来源会共享上下文。只合并允许互相看到信息的来源。切换信任范围时隔离数据目录。回帖地址始终取自验签后的原消息。
- Worker 从本机 HEAD 创建托管工作树。消息只提供文本，没有自动拉取 PR 分支、读取平台差异、提交、推送或发布 PR 的权限。该入口尚不支持远程工作区、跨设备控制和 Detached Dispatch。

## 本地操作与恢复

仅交互终端能执行下列命令。外部消息无法批准工具权限或修改策略。

| 命令 | 作用 |
| --- | --- |
| `status` | 查看工单、运行中和失败的动作、最近 20 条回帖的发件箱 ID 与平台回执，以及所有待核对 ID |
| `approve ID` / `reject ID` | 对本次具体文件请求做决定，120 秒超时拒绝。写入还要求策略和派工都允许写 |
| `stop TICKET` | 请求停止工单，工作树保留 |
| `reload` | 重新读取配置中的 bindings。可将规则改为 `enabled: false` 再执行此命令。首次启用新渠道或回帖客户端、变更模型或策略需要重启。修改策略须递增 version |
| `sent ID RECEIPT` | 已在原平台查到对应消息后，为 unknown 发件箱记录真实回执 |
| `not-sent ID` | 仅在确认平台没有收到时允许重新发送，误判可能重复发帖 |
| `skip DELIVERY` | 人工核对中断的普通对话后，跳过这条输入并解除该对话的排队阻塞。不会自动重放或补发 |

停用或修改规则会撤销旧交付，停止相关工单并拦截未发出的回帖。重新启用不会重放旧消息。已经发送到平台或模型的请求无法撤回。无终端模式下重启加载变更。请将整个状态目录作为一个单元停机备份和恢复。

引擎暂存消息后，只有 Threadport 已提交匹配的接收回执才能确认派工。中断后按交付 ID 恢复，旧租约可能需要等待到期。回帖先记录稳定的报告 ID，再登记发件箱 ID，最后记录平台回执。发送中断或超时且结果未知时只核对，避免自动重发或重跑 Worker。

## 验证

```sh
cargo test --locked -p openbitfun-project-agent
```

本地测试使用临时仓库、签名 GitHub 请求、加密飞书请求、可控模型和内存发送器。真实平台验收需分别接通回调和回帖权限。可先用测试仓库发起任务，在 Worker 等待文件审批时从测试群 @ 询问状态，再补充原帖并完成审批。核对回复的讨论、回执及重复投递后的任务数。最后验证精确会话覆盖、停用绑定和重启。
