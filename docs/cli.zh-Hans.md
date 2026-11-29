# `kiwano` 命令行

`kiwano` 让你不用桌面应用就能管理供应商、Agent 和路由。它和 app 一样是**网关的
客户端**:读写都经管理面 API,共享库唯一的写入者是网关。所以在完全没有显示器的
机器上也能用 —— 而且配上[两个环境变量](remote-gateway.md),还能管另一台机器上的
网关。

它自己碰的只有这台机器的事实:某个 Agent 的配置在哪、有没有带着网关的 key,以及
共享库旁边那个小库(你声明过的目录、接管可以撤销所依赖的备份)。

它与应用共用同一份实现,而不是重新实现一遍:本文档里的每条命令都是对
`kiwano-core` 的一次调用,桌面应用链接的也是同一个 crate。在这里添加的供应商,
和在那里添加的是同一行,写法也相同。

## 安装

在 Linux 或 macOS 服务器上,一条命令就能做完所有事——二进制文件、校验和验证,
以及把网关注册为你的用户服务:

```sh
curl -fsSL https://hub.kiwano.cc/install.sh | sh
```

它不需要 root,这是刻意为之,而不是图方便:`agents takeover` 会改写 Agent 在它
自己 `$HOME` 下的配置,所以 CLI 和 Agent 必须是同一个账号。它一步一步做了什么,
以及全机器范围的替代做法,见
[`packaging/INSTALL.md`](../packaging/INSTALL.md)。

## 全局选项

| 标志 | 含义 |
| --- | --- |
| `--db <PATH>` | SQLite 文件。默认 `~/.kiwano/kiwano.db`,或 `KIWANO_DB_PATH` |
| `--admin-socket <TARGET>` | 网关管理平面的位置:unix 上是 socket 路径,Windows 上是 pipe 名称。默认:数据库旁边的 `admin.sock`,或 `KIWANO_ADMIN_SOCKET` |
| `--json` | stdout 上的机器可读输出 |
| `--quiet` | 抑制信息性提示 |
| `--data-port <PORT>` | 接管 Agent 时,其配置被指向的端口。默认 8317,或 `KIWANO_DATA_PORT` |
| `--home <PATH>` | Agent 配置文件所在的根目录。默认 `$HOME` |

全局选项与位置无关:`kiwano --json providers list` 和
`kiwano providers list --json` 是同一条命令。

## 输出与退出码

**stdout 只承载有效载荷,别无其他。** 在 `--json` 下,那正好是一份 JSON 文档,
所以 `kiwano --json providers list | jq` 能用。诊断信息——路由重载后的提示、
警告、错误——一律走 stderr,*包括*在 `--json` 之下。

列表以表格输出,数字列(请求数、token 数、成本、延迟)右对齐,方便按数量级
阅读:

```
+-------------------------+----------+--------+------------------+---------+---------------------------+
| ID                      | NAME     | PROTO  | ENDPOINT         | BILLING | AGENTS                    |
+-------------------------+----------+--------+------------------+---------+---------------------------+
| api-deepseek-com-271eb4 | DeepSeek | openai | api.deepseek.com | payg    | codex*,demo-route-00b40a* |
+-------------------------+----------+--------+------------------+---------+---------------------------+
```

表格会按照它输出到的终端来排版:最宽的列先让出空间,最多缩到六个字符的下限,
放不下的单元格用 `…` 省略。当输出不是终端——管道、文件——没有宽度可适配,
表格就完整写出;可以自己用 `COLUMNS` 指定宽度(`COLUMNS=100 kiwano providers
list`),脚本也能借此刻意取得窄版布局。

错误**不会**以 JSON 对象的形式输出到 stdout。放一个进去,会让部分成功的管道
无从判断它读的是哪份文档,而退出码已经给出了答案:

| 代码 | 含义 |
| --- | --- |
| `0` | 成功 |
| `1` | 答案是「否」——网关已停止时的 `status`。这不算失败:存储读取正常,只是没有网关可报告 |
| `2` | 用法或校验错误(clap 自己的解析失败也用这个) |
| `3` | 运行时错误:存储、IO、管理平面、网络 |

## 命令参考

完整的标志列表请运行 `kiwano <command> --help`。下面的地图是轮廓,不是每个
标志。

### 状态

```
kiwano status              gateway, store, today's totals, and the blocked list
kiwano gateway start       start one, adopting an already-running gateway
kiwano gateway stop        ask the running gateway to stop (graceful: it checkpoints its WAL)
kiwano gateway restart     stop and start
```

`status` 会列出网关当前**拒绝路由到**的供应商及其原因——
`capped-1  1.00 of 1.00 requests this period`。那是派生状态,只在网关运行时
存在,所以这是 shell 唯一能看到它的地方,通常也就是「为什么什么都没在路由」
的答案。

在 systemd 主机上,请用 `systemctl restart kiwanod` 代替 `gateway` 子命令——
见 INSTALL.md。

### 供应商

```
kiwano providers list [--agent AGENT]
kiwano providers add --name N --endpoint URL [--key K] [--protocol P]
                     [--billing plan|payg|unl] [--limit N --unit U] [--reset R]
                     [--bind AGENT]...
kiwano providers edit <ID> [any of the above]
kiwano providers use <ID> --agent AGENT      switch an agent, forcing single strategy
kiwano providers enable <ID>                 make it the current route, keeping the strategy
kiwano providers remove <ID>
kiwano providers quota <ID> [--force]        plan quota windows
kiwano providers price <ID> --model M --input X --output Y
                            [--cache-read Z] [--cache-creation W]
                            [--cache-creation-1h H] [--currency CODE]
kiwano providers price <ID> --model M --clear
kiwano providers probe latency|endpoint|models
```

`providers price` 声明某个供应商对某个模型的收费，按每百万 token —— 只有你能提供的数字，因为 Hub 给的是**它自己**目录条目的价，而没挂目录条目的供应商没有任何公布价。一个供应商的声明是**一个币种加一整张模型表**，所以这条命令会读出已存的、把这个模型折进去、再把整张表送回去：给第二个模型声明价**不会**丢掉第一个。`--clear` 丢掉其中一个。

它同时也是 Hub 定不了价的那个模型名的出口 —— 比如计划自己的名字（它指的是订阅当时给你的那个模型）。`kiwano history import` 会报出它算不出价的模型名，给其中之一声明一个价，那些行才算得进钱。

`--cache-creation-1h` 用于厂商对两档缓存写入分别定价的情况（Anthropic：5 分钟按输入的 1.25×、1 小时按 2×；Kimi：¥20 对 ¥40）。不写它**不是**零 —— 它的意思是这个供应商只有一档写入价，那一档同时管两个窗口。两个数字是**同一桶的切分**：App 把 1 小时那一片按这个价算，其余按 `--cache-creation` 算。

`--openai-wire` 说明一个 OpenAI 供应商服务的是**哪一种**请求形状，只在两者不一致时才有意义：`chat` 表示它只讲 `/v1/chat/completions`，于是 agent 发来的 `/v1/responses`（Codex）会在出去时被翻译成 Chat Completions、回来时再翻回去；`responses` 表示只讲 `/v1/responses`，此时 `/v1/chat/completions` 会**带理由拒绝**而不是猜；`both`（默认）原样透传，由厂商回答它到底服务什么。这个旗标出现之前加的供应商都是 `both`，所以不设即什么都不变。

`add` 和 `edit` 也都接受转发与配额选项:

```
--timeout SECS                 upstream wait for response headers (1–3600)
--retries N                    same-provider attempts before failover (0–5)
--header 'Name: value'         repeatable; merged after credential injection,
                               so these can override the injected credentials
--endpoint-extra PROTO=URL     repeatable; the same vendor on another protocol
--plan-limit-5h PCT            plan: share of the five-hour window
--plan-limit-weekly PCT        plan: share of the weekly window
--plan-query JSON              {"template":"kimi","fields":{…}} — this is what
                               `providers quota` reads
```

`edit` 另外接受 `--no-headers` 和 `--clear-plan-query`。

`providers edit` 会保留供应商的 **id**,这正是它存在的理由:绑定、轮换密钥和
用量行都引用它,所以「先删后加」是另一回事。只有你给出的标志会被修改;其余
一切都会从已存储的那一行沿用过来。

这套沿用对 `--timeout`、`--retries`、`--header`、`--endpoint-extra` 和
`--plan-limit-*` 至关重要:每一个都是底层 API 会整体重算的对象的*一部分*,所以
只指定其中一个的编辑,仍会把其余的一起送出。重命名供应商不会清掉它的
timeout。

清除一律要明说——`--no-headers`、`--clear-plan-query`——因为没给的标志意味着
保留。`--key` 同理:省略它会保留已存储的密钥,而不是把它清空。

除非供应商是套餐,否则 `--plan-limit-*` 会被拒绝(否则底层会默默丢弃这个值,
而一个什么都不做的标志比一个会拒绝的标志更糟)。`--plan-query` 才是
`providers quota` 能问到任何东西的前提。

`--unit` 说明 `--limit` 计数的是什么:`requests`、`wan_tokens`,或 Hub 公布了
汇率的某种货币。最后一种只做检查而不存储,遇到不认识的就以退出码 2 结束,并
列出它认识的货币:限额要用来与以其他货币计价的成本比较,没有汇率的限额会被
按 1:1 并入其中。从未同步过的机器完全没有汇率表,只接受 `USD` 和 `CNY`——
Hub 公布汇率所参照的两种货币。

### 轮换密钥

```
kiwano keys list <PROVIDER_ID> [--days N]   masked; also what each entry spent
kiwano keys add <PROVIDER_ID> --key K [--label L]
kiwano keys remove <KEY_ID>
```

轮换密钥跟在供应商的主密钥之后。轮换**按会话**进行:一次会话保持它开始时
用的那把密钥(上游的 prompt cache 按密钥所属的账号隔离),新会话在整个池上
摊开。不带会话标识的请求仍按每个请求轮换。

池子里可以放**不同账号**的密钥——给每把加个 `--label`,花费表就会说明哪个
账号花了多少,并按它实际花掉的币种列出(这里**绝不跨币种相加**;唯一做换算
的地方是 Dashboard)。报表里显示的名字是标签,没有标签就是 `#<id>`,供应商
自己的主钥则是 `primary`。密钥本身永远不会被打印、导出,也不会进账本。

### 规则

```
kiwano rules user [--rule TEXT]… [--clear]     你自己写的规则
kiwano rules apply <AGENT> [--days N]          把它们（以及 insights 的建议）写进去
kiwano rules status <AGENT>                    文件里现在有什么
kiwano rules remove <AGENT>                    把两块都摘掉
```

`rules apply` 写进 agent 自己的指令文件 —— Claude Code 是 `CLAUDE.md`，其余是
`AGENTS.md` —— 用注释标记包起来，所以只要标记还在，移除就是"剥掉一段"而不是"整份还原"。
文件里住着**两块、彼此独立**：**`insights`**（`kiwano insights` 找出来的建议，受
设置 → 功能 → 规则注入 的开关管）与 **`yours`**（你自己写的）。摘掉一块不动另一块，
重写一块也碰不到另一块的行。

**你写的规则是"每台机器一套"**，不是每个 agent 一套：一个人写下的规则通常是他到处都遵守的
约定（"用中文回答""没有问过就不要提交"）。它会写进**哪些** agent 由 `rules apply <agent>`
决定 —— 所以规则只写一次，在你想用到的地方应用。`rules remove` 会把两块都摘掉但**保留规则库**，
下次 `apply` 就装回去；`rules user --clear` 才是清空规则库本身的那一下。

你的规则**不依赖 insights 那一半**：没有发现、规则注入关着，它们照样能写进文件。那个开关说的是
Kiwano 推导出来的建议，不是你写的东西。

### 本机历史

```
kiwano history import [--agent claude|codex]… [--machine LABEL] [--dry-run]
```

Agent 自己的历史：从它们的会话文件里读出来并导入，于是一台今天早上才装 Kiwano 的机器，
dashboard 上已经有昨天的花费。`import` 读 Claude Code 与 Codex 的记录文件并把它们说的
东西送过去；App 会在首次启动时跑同一趟扫描。一个 Claude Code 会话是**整份**读的:
transcript 本身,加上它派生的子代理 transcript(`<session>/subagents/agent-*.jsonl`)——
那些 token 属于这个会话,在用代理的机器上它们占了约两成的用量,之前一直被漏掉。
一份 transcript 就是一个会话,身份取自**文件名**:对话被压缩或续接时,文件内部的
id 会变,而按那些 id 记账会把一场对话列成好几个。`--dry-run` 只读只报告、什么都不写 ——
这是"我的 dashboard 怎么还是空的"唯一诚实的回答，因为文件可能根本不在这个机器期望的
位置（那些行走 stderr：扫描正是你 `| jq` 的那种命令）。

看数字之前要知道两件事：

- **只导入早于网关的部分。** 接管之后的每个请求都已经在账本里，而 Agent 无论如何都会
  写自己的文件；分界线是每个 Agent 自己最早那条计量行，所以同一个请求不会被数两次。
  `import` 会报告这条线挡掉了多少行。
- **花费是估算。** 文件里只有 token、没有钱，而导入的请求没有可以套用声明价的供应商 ——
  所以每行按该模型的通用价估算。从未同步过 Hub 的机器干脆什么都定不了价（行会带着 token
  落地、没有花费）；之后再跑一次 `history import` 会补上，因为导入是幂等的。
- **每一行都记得自己是从哪台机器来的。** 两台笔记本可以把历史导入同一个网关，合并后的
  账本就需要有办法分清哪些行是谁的。导入会记下一个机器**标签** —— 这台机器能查到的自己
  的名字（尽力而为，通常是主机名），报告里也会写出它。它是标签，不是身份：两台机器可以
  同名、名字也可以变，查不到名字的机器就什么都不记（显示为 `unnamed`）。网关路由的流量
  根本没有导入机器可言。

  `--machine LABEL` 直接声明这个标签，而不是问系统。给那些自己答不出有用名字的机器用:
  容器的主机名是一串十六进制,笔记本的名字也可能中途变掉。你传什么就记什么。

导入进来的是什么，由 `kiwano sessions`（见下）列出，和网关自己路由的流量并排在一起。

### 会话

```
kiwano sessions [--project P] [--agent A] [--days N]
```

每个会话一行，来自**两个来源**，`SOURCE` 列说明是哪一个：

- `gateway` —— 这个会话的请求是网关路由的。它知道请求数、token 与花费，但对项目、
  轮次和工具一无所知。
- `imported` —— 只有 Agent 自己的文件里有它（由 `kiwano history import` 读入）。它知道
  项目、轮次与工具，却没有钱：文件里只有 token，没有花费。
- `both` —— 两边都有这个 id，这是接管之后跑过的会话的常见状态。

**两个来源从不相加。** 它们描述的是相互重叠但不相等的事 —— 一次重试在文件里是一轮、
在网关里是两个请求 —— 所以两边都有某个字段时，由其中一边胜出、另一边的值被舍弃而不是
相加：请求数、token 与花费以**流量**为准，项目、起止、轮次与工具以**文件**为准。`both`
行的 token 列是网关数出来的那个数,不是文件数加网关数。

**`TITLE` 是文件对"这是干什么的"的回答**,而且它优先取更好的那个来源:文件里有
agent 自己给这场对话起的名字时(Claude Code 写 `ai-title` 记录,并随会话演进重写,
所以**最后一条**才是定稿),就用它;否则用开头的用户消息。只有网关见过的会话
根本没有标题 —— 没有文件可问。

标题是**标签,不是对话本身**:读取器把它压成一行、限定长度,并且**丢弃**任何触发
凭据检测器的标题(与网关对出站流量跑的是同一个检测器)。一个开头就粘了密钥的
会话照常导入,只是没有标题。

各列如下：

```
TITLE  PROJECT  MACHINE  AGENT  SOURCE  LAST  REQ  TURNS  TOKENS (in/out/read/write)  COST  TOOLS
```

`imported` 行的 `REQ` 是 0，`gateway` 行的 `TURNS` 是 0：哪一边都不会替另一边编一个数。
`COST` 是流量花的钱，按币种分别给出、从不换算；`-` 表示文件里没有流量（不是"免费"），
如果某个会话的请求没能全部定价，会写明（`2.50 USD (+3 unpriced)`）。`LAST` 是
这个会话最后一次活动的时间 —— 列表就是按它排序的，也是读列表的人真正在问的那个数。
（起止的起点在 `--json` 里，需要的人自取；这一列不同时放两个时间戳，因为一张"最近"
列表不是时间线。）

`MACHINE` 是某条导入行来自哪台机器（见上面的**本机历史**）：导入方客户端给自己记下的
标签，查不到自己的名字时是 `unnamed`，只有网关看到的行同样是 `unnamed` —— 它是网关路由
来的，不是从文件来的。它只是给读者看的标签，不是用来确定区分两台机器的身份。

项目是从记录里的工作目录推导出的**标签** —— 仓库的目录名，不是路径，因为网关从不被告知
这台机器的布局。也正因为只有网关看到的行没有项目，`--project` 只会列出文件放得下的会话。

末尾一行会说明文件上次扫描的时间（或从未扫过：请跑 `kiwano history import`）。

### 客户端密钥

```
kiwano clients list [--agent A]                 句柄、Agent、限额与白名单
kiwano clients show <ID>                        按句柄（ck-…）看一把密钥
kiwano clients add --agent A [--label L]        铸造一把；密钥只打印这一次
                   [--model M]… [--provider P]… [--window PERIOD:LIMIT[:UNIT]]…
kiwano clients remove <ID>
kiwano clients rotate <ID>                      换新密钥，句柄与预算不变
kiwano clients limits <ID> [--window PERIOD:LIMIT[:UNIT]]…   不给 --window 就清空
kiwano clients policy <ID> [--label L] [--model M]… [--provider P]…
```

数据面的凭据：Agent 拿它来出示，也用它约束自己能做什么。一把密钥对应一个 Agent，
而同一个 Agent 的第二把密钥就是第二份预算 —— 之所以要有两把，是一台笔记本和一台
台式机在跑同一个 Agent。窗口写成 `day:200:requests`、`monthly:20:USD` 或
`weekly:5:wan_tokens`；单位可以省略，省略即 `requests`。超出一个窗口，网关回 429 并带上
`Retry-After`；模型或供应商落在白名单之外，回 403。模型项可以以 `*` 结尾来表示一个**族**
（`claude-haiku-*`）—— 这是**唯一**的通配形态；`*` 出现在别处会在写入时被拒，而不是被存成一条
什么都匹配不到的条目。已存的密钥**读不回来**：只有 `add`
和 `rotate` 会打印一次。

`list` 的最后一列是**最后使用** —— 这把密钥最近一次承载请求的时间，从未用过则显示
`never`。撤销一把密钥靠的就是这一列，所以两种状态分开表达：`never` 是"铸出来还没用过"，
有日期是"用过、之后可能闲置了"。它读的是计量行，因此只知道经过**本网关**的流量。

### Agent

```
kiwano agents detect                    which agents are installed
kiwano agents versions                  version strings (slow: one subprocess each)
kiwano agents takeover <AGENT>          route it through the gateway, backing up its config
kiwano agents restore <AGENT>           put the original config back
kiwano agents list                      built-in and user-defined agents, with keys
kiwano agents add --name NAME [--note TEXT] [--protocol P]
                                        define your own agent: a named route with its own key
kiwano agents remove <ID>               delete it and its key (its usage history stays)
```

`takeover` 是让服务器变得可用的命令。它会导入 Agent 当前配置的供应商、签发该
Agent 的占位密钥,并改写 Agent 自己的配置以指向网关。密钥很关键:数据平面只
路由它自己签发的密钥,其他的一律以 401 拒绝,所以手动把 Agent 指向网关是行不
通的。

它会打印占位密钥,因为那是结果中唯一从外部看不见的部分。

`takeover` 写入 `--home` 之下,所以请以你要改其配置的那个用户身份运行——或者
为服务账号显式传入 `--home`。

`agents add` 是取得路由的另一条路:一个 Kiwano 检测不到、也不会为它改写任何
东西的 Agent。你会得到一个名称、一个 id、一个密钥,以及一个可绑定供应商的
策略——磁盘上什么都不会变,所以请用打印出的密钥把客户端指向网关。
`agents list` 对还没有密钥的 Agent 会打印 `-`,而 `--json` 会带出该行上的
每一个字段。

`--protocol` 记录该 Agent 的客户端说的是什么:`anthropic`、`openai` 或
`gemini`。省略它意味着该 Agent 不作表态,这是与三者都不同的另一个答案,
`agents list` 会显示为 `-`。它是一个**标签**——没有任何路由、转换或校验依赖
它;请求的线上格式由它到达的路径决定。

### 路由

```
kiwano routes list
kiwano routes strategy <AGENT> single|failover|roundrobin|timewindow|quota
                               [--limit N --unit requests|tokens]
kiwano routes reorder <AGENT> <PROVIDER_ID>...
kiwano routes apply --from SOURCE --to TARGET
kiwano routes binding add|remove <AGENT> <PROVIDER_ID>
kiwano routes binding set <AGENT> <PROVIDER_ID> [--weight N] [--window HH:MM-HH:MM] [--no-window]
```

`routes reorder` 以参数决定候选顺序:你写下的顺序就成为优先级 0、1、2……

配额载荷由网关自己的解析器校验,所以 CLI 写出的配置不会是引擎会默默重新解释
的那种。在不理会 `--limit` 的策略上加 `--limit`,会被拒绝,而不是当作无操作
接受。

### 用量与日志

```
kiwano usage [--days N] [--agent AGENT] [--provider ID]
kiwano dashboard [--window today|7d|30d|all] [--provider ID] [--agent AGENT]
kiwano insights [--days N] [--agent AGENT]
kiwano alerts [--mark-notified]

kiwano logs list [--agent A] [--provider P] [--status ok|error]
                 [--from RFC3339] [--to RFC3339] [--session ID]
                 [--page N] [--page-size N]
kiwano logs show <ID>
kiwano logs export --out PATH [same filters] [--include-bodies]
kiwano logs clear --yes
kiwano logs dir
```

`--from` 为包含、`--to` 为排除,与存储的半开区间一致。`--session` 收下某个请求携带
的会话 id —— 也就是 `kiwano sessions` 列出它的那个字符串 —— 于是那里的某一行可以
在这里打开。

`insights` 是一页式的报告,说明 token *如何*被花掉:每个 Agent 的记分卡(缓存
命中率、会话上下文增长、推理占比、重试)、标上 `cache` / `bloat` / `retry` /
`overhead` 的规则发现,以及上下文增长最多的那些会话。每一项发现都带着它背后
的 `request_logs` id——用 `kiwano logs show <ID>` 重新打开其中一条——而且全部
都在本地从日志计算:请求体会被抽样以测量固定的 tools/system 载荷,但它们从不
离开这台机器,任何地方都不会出现金额(成本是仪表盘的事)。全局 `--json` 标志
会输出同一份报告供机器使用。

`alerts` 默认**只读**。它原本会写入的去重键,正是桌面应用在发出通知前查询的
那一个,所以脚本化的轮询会默默吞掉你正在等的那条告警。如果你确实想让 CLI
接手投递,请传入 `--mark-notified`。

`logs clear` 需要 `--yes`:应用用对话框确认,而对没有 TTY 的 shell 来说,标志
就是对等的做法。

### 数据库文件

```
kiwano db stats
kiwano db vacuum [--dry-run]
```

`db stats` 分四部分报告占用:文件在磁盘上占多大、实际用了多少、空闲多少(被清理
或清空腾出来、留着复用的页),以及抓取的请求体有多大。和其它读取一样走管理平面,
因为 CLI 从不直接打开守护进程的数据库,所以只有网关在运行时它才有答案。

`db vacuum` 把文件重写成只含在用的页。它需要排他锁,因此**必须先把网关停掉**——
它通过询问守护进程来检查,并给出该执行的命令,而不是照样改写。`--dry-run` 只报告
能腾出多少而不动手。

占满文件的主要是请求体,它们按去重方式存储:聊天客户端每一轮都会重发整段对话,
所以每一轮被切成块,重复的块只存一次。在那次改动之前写入的数据库,会在升级后
第一次运行时于后台自行转换;`db stats` 会一直报告转换进度,直到没有行需要处理。

### 设置、配置与目录

```
kiwano settings get
kiwano settings set --key KEY=VALUE [--key ...] [--patch JSON]

kiwano config export --out PATH [--include-keys]
kiwano config import --file PATH
kiwano import cc-switch

kiwano catalog list [--tag official|aggregate|third|free] [--search QUERY]
kiwano catalog sync
kiwano catalog currency
```

`settings set` 的值只要能解析成 JSON 就会按 JSON 解析,所以
`--key cost_alert=false` 是布尔值,`--key log_retention_days=30` 是数字。

两个请求体上限很容易混,而它们不是同一个:

- **请求接纳**(`max_body_bytes`,App 的 Settings 里叫「Request admission」)是网关愿意
  收下的最大入站请求。默认 **32 MiB**;其它值会被夹在 1 MiB 与 256 MiB 之间,`0` 表示
  默认值。越过它的请求在**读体时**就以 **413** 拒绝——不解析路由,也不转发——这次拒绝
  会带着它携带的 agent、session 与大小写进请求日志,所以客户端的 "413 Payload Too
  Large" 有一个看得见的原因。客户端和日志拿到的都是**上限本身**(「over this gateway's
  32 MiB admission limit」)和改它的那个设置项,而不是一句光秃秃的 "length limit
  exceeded"。传输中途断掉的请求体是 **400** 而不是 413:只有真的越过上限的体才按「太大」
  拒绝。调高这个上限要付出内存:请求体是整段缓冲的,因为它在离开之前要被计量和修复。
- **报文体上限**(`log_max_body_bytes`)限制的是**存多少**,不是收多少:超过它的报文被
  截断保存。`0` 表示每个字节都存。

请求体带压缩(`Content-Encoding: gzip`、`br` 等)的请求以 **415** 拒绝。Kiwano 自己读
请求体——为了计量,也为了核对 client key 的 model 白名单——而它没有请求侧解压器,所以压
缩过的报文会被按它根本没解析过的字节去计量和白名单检查。Agent 不会压缩请求体;这样做
的客户端不在这个网关能讲的协议之内。

`config export --include-keys` 会写出正在使用的凭证,因此该文件以仅限属主
(`0600`)的方式创建。不带该标志的 `config export` 可以放心放进版本控制;两者
都能经由 `config import` 往返,导入时按名称和端点合并,而不是覆盖。

`import cc-switch` 读取 `~/.cc-switch/cc-switch.db`(v3.20+ 的 SQLite,以只读
方式打开)或较旧的 `~/.cc-switch/config.json`,并且只写入 Kiwano 自己的数据
库。`~/.cc-switch` 下的任何东西都不会被修改或删除,所以在做决定期间,两者可以
并存。

它把它认识的全部八个应用——claude、claude-desktop、codex、grokbuild、
opencode、openclaw、hermes 和 pi——映射到同名的 Agent,而 cc-switch 里*当前*
的那个供应商会成为该 Agent 的主绑定,所以迁移过来的是你实际在用的配置,而不是
一份要你重新挑选的候选列表。

重复运行是安全的,在已经用着的 Kiwano 旁边运行也安全。如果这里已经有相同端点
和协议的供应商——你手动添加的,或之前某次导入的——会被*复用*而不是再添加一条,
而且它的名称、密钥和计费都不动:导入只补上原本没有的东西。已经有路由的 Agent
会留在原路由上;只有还没有路由的 Agent 会被导入,所以重跑绝不会把 Agent 搬回
你后来已经切走的东西上。

有两种情况会被报告出来,而不是擅自猜测。cc-switch 的 `gemini` 行会被跳过:它们
的目标是 Gemini CLI,其设置是 Gemini 的形状,而本网关没有可将它们导入的协议。
没有 base URL 或没有密钥的供应商会被列为跳过,而不是创建成空的。每一次跳过都
附上原因。

`catalog list` 只读 Hub 缓存,别的什么都不读——没有内置副本,所以从未同步过的
机器列出来的是空的,而不是过期的目录。请先运行 `catalog sync`;全新的服务器在
从货架添加任何东西之前就该这么做,之后缓存便能像其他缓存一样离线供应。

**没有 `catalog add`。** 货架上的一键「添加」会打开用该条目预填的供应商表单——
它不调用自己的 API,所以这项能力就是 `providers add`,而值来自
`catalog list --json`:

```sh
kiwano catalog list --json --search deepseek
kiwano providers add --name DeepSeek --endpoint https://api.deepseek.com/anthropic \
    --protocol anthropic --billing payg --limit 50 --unit CNY --bind claude
```

预填规则(`payg` 限额 50,以及某些目录条目自带的 Agent 预绑定)存在于应用的
表单里,不在共用的层里。如果那套映射日后移进 `kiwano-core`,这就会变成一条命令
的捷径——在那之前,它是 CLI 没有的一项便利,而不是它欠缺的能力。

CLI *确实*会记录的是供应商对应哪个条目,因为那决定了它的请求要按该条目自己
公布的价格计价。这是从端点推断出来的,而不是询问得来的:`providers add` 在端点
恰好对应一个条目时链接该供应商,`catalog sync` 也对还没有链接的供应商做同样的
事。不做任何猜测——匹配不到任何条目、或匹配到多个条目(两个条目共用一个主机)
的端点会保持未链接,并按一般价格计价。

## 升级

```
kiwano upgrade [--check | --dry-run] [--version TAG]
```

应用能自我更新,因为它是一个附带安装器的窗口。服务器两者都没有,`upgrade` 就是
它们的替代:它向发布记录询问最新版本,除非停在 `--check`,否则下载本平台的套件、
用发布方声明的摘要校验它,并就地替换正在运行的客户端旁边的 `kiwano` 与 `kiwanod`。

- `--check` 只报告发布了什么,不安装任何东西。适合一个唯一职责是"有新版就喊一声"
  的 cron 任务。
- `--dry-run` 说明它会安装什么,不下载任何东西。
- `--version v0.4.19` 即使不更新也要安装该版本——这是回滚一个有问题的发布的方式。

以下情况它会拒绝安装:发布没有声明摘要、下载与摘要不符、或套件里少了任何一个
二进制。每个二进制先写到临时名字,再改名覆盖旧的,所以中途中断的升级留下的是旧的
一对二进制,而不是一个被截断的可执行文件。

**它不会重启网关。** 守护进程是系统级 unit、用户级 unit,还是有人手工启动的进程,
只有那台机器自己知道,而在错误的登记方式里重启,正是 `INSTALL.md` 警告的
`Restart=on-failure` 拉锯。命令会打印适用的那一条:

```
the running gateway is still the old build — restart it to pick this up:
  systemctl --user restart kiwanod
```

在它执行之前,`kiwano --version` 和磁盘上的二进制已经是新的,而回答 `status` 的
网关仍是旧构建——`kiwano status` 首行打印的是守护进程自己的版本,两边可以直接对照。

最新版本从 `install.sh` 使用的镜像下载,GitHub 作为兜底;指定的 `--version` 一律
从发布本身下载,因为镜像的对象名不带版本,无论要求什么都会给出最新的字节。

## 与应用的对应关系

桌面应用里每一项面向用户的能力在这里都能到达,除了本质上是图形的那几项(托盘、
窗口、主题、通知、i18n、应用内自我更新)。

| 应用能力 | 命令 |
| --- | --- |
| 网关状态 + 今日总计 | `status` |
| 供应商列表 / 添加 / 编辑 / 删除 | `providers list\|add\|edit\|remove` |
| 把供应商设为当前 | `providers enable`, `providers use` |
| 延迟 / 端点 / 模型探测 | `providers probe …` |
| 套餐配额环 | `providers quota` |
| 轮换 API 密钥 | `keys list\|add\|remove` |
| Agent 路由 + 策略 | `routes list`, `routes strategy` |
| 候选顺序、权重、时间窗 | `routes reorder`, `routes binding …` |
| 在 Agent 之间复制路由 | `routes apply` |
| Agent 检测与版本 | `agents detect`, `agents versions` |
| 接管 / 还原 | `agents takeover`, `agents restore` |
| 你自己的 Agent(具名路由) | `agents list\|add\|remove` |
| 用量总计 | `usage` |
| 仪表盘趋势 | `dashboard` |
| 用量告警 | `alerts` |
| 请求日志、明细、CSV 导出、清除 | `logs …` |
| 日志文件位置 | `logs dir` |
| 设置 | `settings get\|set` |
| 配置导出 / 导入 | `config export\|import` |
| cc-switch 迁移 | `import cc-switch` |
| 目录货架 + Hub 同步 + 货币 | `catalog list\|sync\|currency` |
| 数据库占用与压缩 | `db stats`, `db vacuum` |
| 守护进程生命周期 | `gateway start\|stop\|restart` |
| 更新检查与安装 | `upgrade [--check] [--version TAG]` |

与这里不共享的是:更新时应用在窗口里显示的进度事件流。`upgrade` 一次性下载完
再报告,这是 shell 提示符装得下的形态。

## 从 `kiwano-cli` 迁移

`kiwano-cli` 已经移除,也没有别名。它做过的一切都在 `kiwano` 之下,有两个值得
知道的差异:

1. **计费词汇以应用为准。** `--billing plan|payg|unl` 是规范写法;
   `subscription|metered|unlimited` 仍能解析为别名。对**套餐**供应商,
   `--limit`、`--unit` 和 `--reset` 现在会被拒绝——套餐的配额来自它的
   plan query,而那些标志过去会写入应用从不读取的列。

2. **`--json` 输出是 stdout 上的单份文档。** 诊断信息移到了 stderr,这修好了
   会改变状态的命令:`kiwano-cli --json providers add … | jq` 以前无法解析,
   因为重载提示被打印在 JSON 之后的 stdout 上。

搬迁的子命令:

| 原本 | 现在 |
| --- | --- |
| `kiwano-cli status` | `kiwano status` |
| `kiwano-cli providers use <ID> --agent A` | `kiwano providers use <ID> --agent A` (unchanged) |
| `kiwano-cli keys list\|add\|remove` | `kiwano keys list\|add\|remove` (unchanged) |
| `kiwano-cli usage --days N` | `kiwano usage --days N` (unchanged) |

退出码是新的,但重要的那个在精神上没变:网关停止时,`status` 仍以 `1` 退出。
