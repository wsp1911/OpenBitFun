# 本机 SuperAgent 与 GitHub、飞书收件箱

`openbitfun-project-agent` 是可独立运行的本机宿主。在同一进程内使用 [Threadport](https://github.com/wsp1911/threadport) 校验消息和路由回帖，使用 [InstanceHost](../../../docs/architecture/agent-runtime-deployment-design.md) 运行实例的主会话及其 Worker。无需启动桌面端或 CLI。默认产品不会开启监听。

## 从设备菜单开始

1. 在会话侧栏打开目标设备的「⋯ → 设备 SuperAgent」。未配置时显示设置。实例名默认是 `default`，可输入新的小写名称，再点「打开或新建」。设备助手独立于账号级 Cloud SuperAgent。
2. 设置主模型 ID 和并发 Worker 数。Worker 模型留空时沿用主模型。可以直接「保存并启动」开始对话，或填入**目标设备上的本地 Git 根目录**允许派工。默认不允许写入。文件读取和写入都要在面板内逐次批准，120 秒无响应按拒绝处理。
3. 添加 GitHub 或飞书绑定，填写允许对话的成员，多个成员用逗号分隔。默认目标是当前实例的主会话，也可填 `session:discussion` 连接一个命名普通会话。需要外部成员派工时，再将其加入项目授权成员，例如 `octocat,feishu:ou_example`。
4. 通过「主会话」发消息，或在已绑定渠道 @ 机器人。面板显示最近 50 条输入和回复记录。「任务」显示工单、工作树路径、Worker 会话、报告与回执，可按状态停止、补充、回答或重试。暂停会阻止新调度，已开始的轮次可继续。停用会关闭该实例并等待已开始的轮次结束。停止单项工作请在任务中操作。
5. 需要退出桌面后保持在线时，在同一用户数据目录下启动 OpenBitFun CLI daemon。两者只由一个进程持有实例，另一进程可接管。把相同的凭据、模型配置和 Git 环境提供给两个进程。关闭所有宿主后无法接收回调。重新启动时恢复已启用的实例，GitHub 轮询会从上次处理的位置继续。

| 渠道 | 路径示例 | 成员示例 |
| --- | --- | --- |
| GitHub | `owner/repo` 或 `https://github.com/owner/repo`。可在范围栏填写 `77` 或 `77/12345`，限定到某个 Issue、PR 或行内讨论 | `octocat` |
| 飞书 | `oc_example` 或 `oc_example/om_root` | `ou_example` |

通过支持该命令的 OBP 客户端可以操作指定设备。监听、项目和 Worker 必须在同一设备，当前不支持 SSH 或 Docker 工作区、跨设备 Worker 及 Detached Dispatch。外部消息不能批准文件访问、修改策略、停止或发布。开启回帖时，在原讨论中发送 `@机器人 /agent status` 可查询本人有记录的最近关联工单状态，不调用模型。无可信关联时请使用设备面板。

### 在设备上连接 GitHub

1. 点击「+ GitHub」，直接填仓库名或链接，也可以从目标设备上的项目 origin 识别仓库。成员填 GitHub 用户名。每个实例可以绑定多个仓库，共用一个机器人账号。需要更换机器人时新建实例。同一个机器人和仓库如果还接入了其他助手，它们可能同时响应同一条消息。去重仅在本实例内生效。
2. 选择机器人的登录方式。已安装 `~/.local/bin/gh-agent` 时默认使用它，包装程序应支持 `auth token --hostname github.com`。选择 `gh` 时可指定已登录的用户名，留空使用当前账号。不会切换个人 CLI 的活动账号。也可以选择 Token，在输入框中填入机器人的访问令牌。令牌和 Webhook 密钥保存在目标设备的加密凭据库，编辑时留空沿用。切换到 CLI 后保存会移除该实例保存的令牌。
3. 默认每 60 秒轮询，间隔可调至 3600 秒。纯轮询无需公网地址或 Webhook 密钥。首次连接从启动时开始，只看新建的 Issue、PR、普通评论和行内评论，不回放旧讨论。限流或断网时会延后重试。需要实时回调时可选 Webhook 或同时启用两者，填写密钥并将 GitHub 事件转发至 `/hooks/github`。同一事件只处理一次。飞书仍使用下文的飞书环境变量和回调。
4. 点「测试连接」确认机器人登录名、仓库和推送权限，然后保存启动。宿主解析并记录账号、仓库和成员的数字 ID，避免同名账户继承权限。测试不会发帖或推送，仓库显示可推送也不能证明令牌有所有写权限。机器人的令牌需要能读取目标仓库、Issue 和 PR，回复需要对应的评论写权限，推送和创建草稿还需要代码与 PR 写权限。
5. 在新 Issue 或 PR 的正文开头输入 `@机器人用户名` 和任务。查看面板的上次同步时间、下一次检查时间及错误。启用回帖时，机器人会在原讨论回复。

### 审查并交付 GitHub 草稿 PR

打开就绪任务的「查看变更」。包含未跟踪文件的 Diff 使用临时 Git 索引生成，保留 Worker 的 HEAD 和原索引。检查目标仓库、分支和内容后，点击确认提交、推送并创建草稿 PR。发布需要写权限和已启用的 GitHub 绑定。项目的单一 origin 推送地址必须指向该绑定的 github.com 仓库。提交、HTTPS 推送和创建草稿使用同一机器人的身份。基线提交必须在该 GitHub 仓库可查。二进制或非 UTF-8 变更需要本地处理，超过 512 KiB 的 Diff 需直接检查工作树。

确认仅对当前工单版本和已审阅的树生效。宿主创建提交，向新分支推送并以仓库默认分支为目标创建草稿。遇到结果不明时，先在 GitHub 检查记录，再用「核对 GitHub 回执」查找匹配草稿。该操作不重新推送。若只创建了远端分支，可从该分支手动建立草稿后再核对。核对完成后，授权成员在已绑定 PR 的普通评论和行内讨论中都可以继续任务。要接收未 @ 的后续消息，绑定需关闭「每条消息都需要 @」。

## 独立宿主与实例目录

以下为独立程序的底层配置。独立程序通过 Webhook 接入，直接使用数字 ID 和环境变量。通过设备菜单配置 GitHub 时，无需准备独立程序的 JSON 文件或环境变量。

一个实例拥有一个可恢复的主会话、一个专属工作区、独立的任务队列和渠道收发记录。实例默认名为 `default`。首次启动自动创建以下目录，默认根目录为 OpenBitFun 用户数据目录下的 `superagents`。可以用绝对路径 `state_root` 覆盖根目录，宿主会在其下追加实例 ID。

```text
superagents/default/
├── workspace/           主会话工作区
├── binding.json         主会话 ID 和已登记的项目路径
├── instance.sqlite      工单、租约、策略与审计
├── threadport.sqlite    渠道收件箱和发件箱
├── handoffs.sqlite      跨库交接、轮询游标与回执
├── projects/            原生会话存储
└── ordinary/            命名普通对话
```

- 只需对话时，可省略 `repositories` 和 `policy.project`。主会话能直接回答，无法派工。无需准备 Git 仓库。
- 需要执行代码任务时，用 `repositories` 将一个项目 ID 映射到本机 Git 仓库根目录，并配置相同 ID 的 `policy.project`。宿主每次只接受一个已授权项目。模型不能传入路径或指定其他仓库。
- 增加或撤销项目授权时递增 `policy.version` 并重启。撤权时同时移除 `policy.project` 和 `repositories`。主会话与工作区保持不变，相关任务停止。已登记的项目 ID 不能重定向至另一仓库。切换项目 ID、首次授权或解除绑定时，旧实例绑定下尚未处理的消息和未发出的回帖会失效，普通对话绑定不受影响。
- 同一台设备上可启动多个实例，每份配置使用独立的 `instance`、监听端口和回调路由。实例名仅允许 ASCII 字母、数字、连字符和下划线。每个实例只处理指向自身的 `superagent:<instance>` 绑定和私有普通对话。
- 使用新的实例目录。开发期间的项目级配置和数据库不提供原地升级。

## 启动独立程序

1. 确保实例的私有状态目录位于仓库外。只允许运行用户访问该目录，例如在 Unix 上使用 `umask 077`。消息、回帖、模型历史和授权记录会明文落盘。不要在目标仓库内保存宿主配置或密钥。
2. 复制 [example.json](example.json) 到可信目录。填写实例名、绑定范围、允许的用户 ID 和选用的项目路径。删除不用的渠道。选择本机 OpenBitFun 中已配置、支持工具调用的模型 ID。使用 `primary` 时，每次启动都会解析当时的主模型。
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
- 每条绑定的 `path` 可以是完整路径或非空前缀。最长匹配唯一生效。更精确的规则被禁用或拒绝访问时，不回退到宽规则。绑定的 `actors` 使用 GitHub 用户数字 ID 或飞书 open_id。实例还会检查带渠道前缀的 `policy.actors`。派工和续办要求用户同时属于 `policy.project.actors`。两级 `allow_write` 都允许时才能派写任务。
- `superagent:default` 将消息交给同一主会话。新请求要显式寻址。实例绑定设为 `require_addressed: false` 可让已授权用户在已关联的线程里继续补充。主会话可直接答复，也可派给独立 Worker，收到报告后再回原讨论。
- `session:discussion` 在此宿主的私有存储中创建或复用一个普通对话，无项目工具。示例中 GitHub #77 的请求只进入该对话。这里的名称不能用来接管已有桌面会话。
- 共享同一实例或同名普通对话的来源会共享上下文。项目授权只控制执行能力，撤权后历史消息仍保留。只合并允许互相看到信息的来源。切换信任范围时隔离数据目录。回帖地址始终取自验签后的原消息。
- Worker 从本机 HEAD 创建托管工作树。消息只提供文本，没有自动拉取 PR 分支、读取平台差异、提交、推送或发布 PR 的权限。独立程序只提供本机控制台。与设备面板管理的实例使用不同的实例名或数据根，避免争用同一个目录。

## 本地操作与恢复

仅交互终端能执行下列命令。外部消息无法批准工具权限或修改策略。

| 命令 | 作用 |
| --- | --- |
| `status` | 查看实例、主会话 ID、工作区、工单、运行中和失败的动作、最近 20 条回帖的发件箱 ID 与平台回执，以及所有待核对 ID |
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
cargo test --locked -p openbitfun-device-agent --lib
cargo check --locked -p openbitfun-project-agent
```

要单独验证设备连接，可以运行只读轮询测试。使用已登录的 gh-agent 或 gh 和一个不同于机器人的成员用户名。测试调用真实 GitHub API，不启用模型，不发帖，不推送。

```sh
OBF_TEST_GITHUB_REPOSITORY=owner/repo OBF_TEST_GITHUB_MEMBER=octocat \
  cargo test --locked -p openbitfun-device-agent --lib management::github_poll_probe -- --ignored --exact
```

本地测试使用临时仓库、签名 GitHub 请求、加密飞书请求、可控模型和内存发送器。独立程序的真实平台验收需分别接通回调和回帖权限。可先用测试仓库发起任务，在 Worker 等待文件审批时从测试群 @ 询问状态，再补充原帖并完成审批。核对回复的讨论、回执及重复投递后的任务数。最后验证精确会话覆盖、停用绑定和重启。
