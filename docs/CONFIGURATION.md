# kiro-rs 配置与接口参考

本文档收录 kiro-rs 的完整配置项、API 端点、模型映射与 Admin 说明。快速上手与功能介绍见 [README](../README.md)。

## 目录

- [配置详解](#配置详解)
  - [config.json](#configjson)
  - [credentials.json](#credentialsjson)
  - [Region 配置](#region-配置)
  - [代理配置](#代理配置)
  - [认证方式](#认证方式)
  - [环境变量](#环境变量)
- [API 端点](#api-端点)
- [模型映射](#模型映射)
- [Admin（可选）](#admin可选)
- [注意事项](#注意事项)
- [项目结构](#项目结构)

## 配置详解

### config.json

| 字段 | 类型 | 默认值 | 描述 |
|------|------|--------|------|
| `host` | string | `127.0.0.1` | 服务监听地址 |
| `port` | number | `8080` | 服务监听端口 |
| `apiKey` | string | - | 自定义 API Key（用于客户端认证，必配） |
| `region` | string | `us-east-1` | AWS 区域 |
| `authRegion` | string | - | Auth Region（用于 Token 刷新），未配置时回退到 region |
| `apiRegion` | string | - | API Region（用于 API 请求），未配置时回退到 region |
| `kiroVersion` | string | `0.9.2` | Kiro 版本号 |
| `machineId` | string | - | 全局设备 ID（64 位 hex 或 UUID）。未配置时按凭据 refreshToken 派生。从本机 Kiro IDE 读取：macOS `~/Library/Application Support/Kiro/machineid`；Windows `%APPDATA%\Kiro\machineId`；Linux `~/.config/Kiro/machineid` |
| `systemVersion` | string | 随机 | 系统版本标识 |
| `nodeVersion` | string | `22.21.1` | Node.js 版本标识 |
| `streamingSdkVersion` | string | `1.0.39` | `@aws/codewhisperer-streaming-client` 版本，用于主 API / MCP 的 aws-sdk-js User-Agent。获取方式见 [上游指纹获取](#上游指纹获取) |
| `ssoOidcSdkVersion` | string? | `3.980.0` | `@aws-sdk/client-sso-oidc` 版本，用于 IdC Token 刷新 User-Agent；省略时使用默认值。获取方式见 [上游指纹获取](#上游指纹获取) |
| `runtimeSdkVersion` | string? | `1.0.0` | `@amzn/codewhisperer-runtime` 版本，用于额度查询 / Profile 列表等 auxiliary API User-Agent；省略时使用默认值。获取方式见 [上游指纹获取](#上游指纹获取) |
| `tlsBackend` | string | `native-tls` | TLS 后端：`native-tls`（默认，对代理 / token 刷新更稳）或 `rustls`。省略即 `native-tls`。注意 rustls-only 的构建（`ENABLE_NATIVE_TLS=false`）里设 `native-tls` 会自动回退到 rustls 并告警 |
| `countTokensApiUrl` | string | - | 外部 count_tokens API 地址 |
| `countTokensApiKey` | string | - | 外部 count_tokens API 密钥 |
| `countTokensAuthType` | string | `x-api-key` | 外部 API 认证类型：`x-api-key` 或 `bearer` |
| `proxyUrl` | string | - | HTTP/SOCKS5 代理地址 |
| `proxyUsername` | string | - | 代理用户名 |
| `proxyPassword` | string | - | 代理密码 |
| `adminApiKey` | string | - | Admin API 密钥，配置后启用凭据管理 API 和 Web 管理界面 |
| `loadBalancingMode` | string | `priority` | 负载均衡模式：`priority`（按优先级，主备式黏住最高优先级凭据）、`balanced`（按累计成功数 least-used 均衡）或 `round-robin`（真·轮询，在可用凭据间严格依次轮转，不看使用次数） |
| `sessionAffinityTtlSecs` | number | `0` | 仅 `round-robin` 模式生效的会话保持（默认关闭）：同一会话（`metadata.user_id` 中的 session UUID + 首条 user 消息指纹；Codex 取 `prompt_cache_key` 等。Claude Code 主对话与子 agent 共用 UUID，靠首条消息区分，各自独立轮转）在空闲该秒数内固定落到首次分配的凭据，避免相邻轮次交替路由到不同凭据、破坏上游前缀缓存。每次命中刷新计时；绑定凭据被禁用 / 不支持该模型 / RPM 打满时重新轮转并改绑。无会话标识的请求仍逐请求轮转。`0` = 关闭。实测同一账号（`profileArn` 相同）的凭据之间共享上游缓存，此时无需开启；凭据分属不同账号时建议设为 `360`：上游缓存空闲约 5 分钟失效（命中会续期），绑定更久没有缓存收益，反而削弱按剩余额度分配 |
| `credentialRpm` | number | `0` | 单凭据目标 RPM（60 秒滑动窗口内请求数）；达到上限时跳过该凭据并分流到其他凭据；**全部打满时向客户端返回 429**；`0` 表示不限制。作为 Opus/Sonnet/Haiku 未单独配置时的兜底值 |
| `credentialRpmOpus` | number | - | 单凭据 Opus 模型专用 RPM，未配置时回退到 `credentialRpm` |
| `credentialRpmSonnet` | number | - | 单凭据 Sonnet 模型专用 RPM，未配置时回退到 `credentialRpm` |
| `credentialRpmHaiku` | number | - | 单凭据 Haiku 模型专用 RPM，未配置时回退到 `credentialRpm` |
| `credentialRpmMaxWaitMs` | number | `0` | 当所有可用凭据都达到 RPM 上限时，请求发出前最多等待的毫秒数（平滑突发）。`0` 表示不等待，立即向客户端返回 **429**。大于 0 时先等待至多该时长，仍无空位再返回 429。等待不消耗上游重试次数 |
| `passthroughRetryAfter` | boolean | `false` | 向客户端透传 429 时是否附带 `Retry-After` 响应头（上游或本地 RPM 计算的等待秒数）。默认关闭，避免部分客户端按大值长时间退避 |
| `extractThinking` | boolean | `true` | 非流式响应的 thinking 块提取。启用后 `<thinking>` 标签会被解析为独立的 `thinking` 内容块 |
| `chunkedWritePolicy` | object | 关闭 | Write/Edit 分块写入策略，字段 `enabled` / `triggerLines`（默认 150）/ `chunkLines`（默认 50）。启用后向工具描述与系统提示词注入「超长内容分块写入」约束，规避模型输出被截断导致 tool_use 参数不完整、整次调用作废。内容超过 `triggerLines` 才分块，每块不超过 `chunkLines`。每块的 50 对齐 Kiro IDE 本体导出的 `WRITE_LIMIT` 常量（值为 `"50 lines"`，官方用行数且该常量仅为提示词文本、不参与程序校验）；官方对 `fs_write` 用同一个 50 既作阈值又作块大小，这里把阈值放宽到 150，让中小文件一次写完少扣一次配额。`/cc` 截断后回灌给模型的纠正指令使用 `chunkLines`。注意 Kiro 按请求次数计费，分块会拆成多次工具往返，**增加**配额消耗，故默认关闭。兼容旧写法：裸布尔 `true`、单值 `writeLimitLines`（同时作阈值与块大小）、`triggerBytes`/`chunkBytes`（按 35 字节/行折回行数并打告警）。`triggerLines` 小于 `chunkLines` 时会被抬到 `chunkLines`。可在 Admin UI 设置中调整 |
| `codexTruncationCorrection` | bool | `true` | codex（`/v1/responses`）端点工具参数被 `max_tokens` 截断时（收到开始却无 `stop`）是否回灌一段分块纠正文本，提示模型分块写。code mode 下写文件走标准 JSON tool_call，截断的残缺调用原本会被静默丢弃、客户端一无所知；开启后追加与 `/cc` 一致的纠正文本，纠正行数取 `chunkedWritePolicy.chunkLines`（默认 50）。关闭后仅追加纠正文本这一步停用，**挂空 item 的封口修复（补 `output_item.done`、置 `status=incomplete`）无条件生效**。注意此开关只作用于 codex 客户端，其对纠正文本的实际响应需自行验证 |
| `ccMessageStartMaxDelayMs` | number | `5000` | 仅影响 `/cc/v1/messages`。`/cc` 默认缓冲 `message_start` 直到上游 `contextUsageEvent`（或首个非空正文事件）到达，以填入精确 `input_tokens`。但上游在首个有意义事件前可能思考数分钟，期间客户端只收到 ping、迟迟等不到 `message_start`，Claude Code 会触发 "Waiting for API response … will retry" 的重试倒计时。超过此上限（毫秒）仍未放行时，先用估算 `input_tokens` 放行 `message_start`；后续 `contextUsageEvent` / `metadataEvent` 仍会在 `message_delta` 与用量上报中修正真实 token 数，语义无损。`0` = 不设上限（无限等待，旧行为） |
| `defaultEndpoint` | string | `ide` | 默认 Kiro 端点。凭据未显式指定 `endpoint` 时使用。当前支持：`ide` |
| `models` | array | 内置默认表 | 模型列表（驱动 `/v1/models` 展示、模型名映射、上下文窗口判断）。未配置时使用内置默认表，**完全向后兼容**；一旦提供则整张表以配置为准。每项字段见下方说明 |
| `modelAliases` | object | `{}` | 客户端模型名 → 本服务模型名（`displayId` / `kiroId` / 别名）的显式映射，键不区分大小写。用于 Codex 等固定发送 `gpt-5.x` 的客户端，例如 `{"gpt-5.5": "gpt-5.6-terra"}` |

#### `models` 项字段

未配置 `models` 时使用内置默认表（涵盖 Opus 4.8/5.5、Sonnet 4.6/5.5、Haiku 4.5、GPT 5.6 Sol/Terra/Luna），老配置无需改动。如需自定义（增删模型、改窗口/展示信息），提供完整的 `models` 数组，每项：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `family` | string | 模型族，模糊匹配第一段：`sonnet` / `opus` / `haiku` |
| `version` | string? | 版本号如 `4.6`；匹配时同时尝试 `4-6`/`4.6` 两种写法。省略则仅靠 `family` 命中（如 haiku） |
| `kiroId` | string | 映射后的 Kiro 模型 ID，如 `claude-sonnet-4.6` |
| `displayId` | string | `/v1/models` 展示 ID，如 `claude-sonnet-4-6`（`-thinking` 变体自动派生） |
| `displayName` | string | `/v1/models` 展示名，如 `Claude Sonnet 4.6` |
| `created` | number | `/v1/models` 创建时间戳（Unix 秒） |
| `maxTokens` | number | `/v1/models` 的 max_tokens。启动后会按上游模型目录自动校正 |
| `contextWindow` | number | 上下文窗口大小，如 `200000` / `1000000`。启动后会按上游模型目录自动校正 |

#### 上游指纹获取

以下字段用于对齐 Kiro IDE 发往 AWS 的请求指纹，建议从**已安装 Kiro IDE 的本机**读取，并在 Kiro 升级后重新核对。

Kiro 将各 SDK 版本打进扩展 bundle，路径因平台而异（`extension.js` 位于 Kiro 安装目录下）：

| 平台 | `extension.js` 路径 |
| --- | --- |
| macOS | `/Applications/Kiro.app/Contents/Resources/app/extensions/kiro.kiro-agent/dist/extension.js` |
| Windows | `%LOCALAPPDATA%\Programs\Kiro\resources\app\extensions\kiro.kiro-agent\dist\extension.js`（例：`C:\Users\你\AppData\Local\Programs\Kiro\...`） |
| Linux | `/usr/share/kiro/resources/app/extensions/kiro.kiro-agent/dist/extension.js` 或 `~/.local/share/Kiro/resources/app/extensions/kiro.kiro-agent/dist/extension.js`（视安装方式而定） |

下文命令均将 `$EXT` 替换为上表实际路径。

**`streamingSdkVersion`**（`@aws/codewhisperer-streaming-client`，主 API / MCP）

```bash
# macOS / Linux
grep -A6 'codewhisperer-streaming-client/package.json' "$EXT" | grep 'version:'
```

```powershell
# Windows PowerShell
Select-String -Path "$env:LOCALAPPDATA\Programs\Kiro\resources\app\extensions\kiro.kiro-agent\dist\extension.js" -Pattern 'codewhisperer-streaming-client/package.json' -Context 0,6 | Select-String 'version:'
```

输出中的 `version: "1.0.39"` 即为应填写的 semver。抓包备选：Kiro IDE 发对话时，从 `User-Agent` 读取 `api/codewhispererstreaming#1.0.39` 的 `#` 后缀。

**`ssoOidcSdkVersion`**（`@aws-sdk/client-sso-oidc`，IdC Token 刷新）

```bash
# macOS / Linux
grep -A6 'client-sso-oidc/package.json' "$EXT" | grep 'version:'
```

```powershell
# Windows PowerShell
Select-String -Path "$env:LOCALAPPDATA\Programs\Kiro\resources\app\extensions\kiro.kiro-agent\dist\extension.js" -Pattern 'client-sso-oidc/package.json' -Context 0,6 | Select-String 'version:'
```

输出中的 `version: "3.980.0"` 即为应填写的 semver。抓包备选：IdC 凭据 Token 过期触发刷新时，请求发往 `oidc.{region}.amazonaws.com/token`，从 `User-Agent` 读取 `api/sso-oidc#3.980.0` 的 `#` 后缀。

**`runtimeSdkVersion`**（`@amzn/codewhisperer-runtime`，额度查询 / Profile 列表）

```bash
# macOS / Linux
grep -A6 'codewhisperer-runtime/package.json' "$EXT" | grep 'version:'
```

```powershell
# Windows PowerShell
Select-String -Path "$env:LOCALAPPDATA\Programs\Kiro\resources\app\extensions\kiro.kiro-agent\dist\extension.js" -Pattern 'codewhisperer-runtime/package.json' -Context 0,6 | Select-String 'version:'
```

输出中的 `version: "1.0.0"` 即为应填写的 semver。抓包备选：在 Admin 界面查看凭据余额，或 Kiro IDE 打开用量面板时，从 `getUsageLimits` 请求的 `User-Agent` 读取 `api/codewhispererruntime#1.0.0` 的 `#` 后缀。

**其他指纹字段（简要）**

| 字段 | 获取方式 |
| --- | --- |
| `kiroVersion` | Kiro「关于」页面显示的版本号；或读取安装目录下 `resources/app/package.json` 的 `version` |
| `machineId` | 见上表 `machineId` 行（macOS / Windows / Linux 配置文件路径） |
| `systemVersion` / `nodeVersion` | 抓包看 Kiro IDE 请求的 `User-Agent`：`os/darwin#25.4.0`、`md/nodejs#22.22.0` 两段 |

> 匹配按数组顺序取首个命中项，请把同族不同版本按区分度排列。客户端传入的模型名（含日期后缀、`-thinking` 后缀）通过 `family` + `version` 模糊命中对应项。

完整配置示例：

```json
{
   "host": "127.0.0.1",
   "port": 8990,
   "apiKey": "sk-kiro-rs-qazWSXedcRFV123456",
   "region": "us-east-1",
   "tlsBackend": "native-tls",
   "kiroVersion": "0.9.2",
   "machineId": "64位十六进制机器码",
   "systemVersion": "darwin#24.6.0",
   "nodeVersion": "22.21.1",
   "streamingSdkVersion": "1.0.39",
   "ssoOidcSdkVersion": "3.980.0",
   "runtimeSdkVersion": "1.0.0",
   "authRegion": "us-east-1",
   "apiRegion": "us-east-1",
   "countTokensApiUrl": "https://api.example.com/v1/messages/count_tokens",
   "countTokensApiKey": "sk-your-count-tokens-api-key",
   "countTokensAuthType": "x-api-key",
   "proxyUrl": "http://127.0.0.1:7890",
   "proxyUsername": "user",
   "proxyPassword": "pass",
   "adminApiKey": "sk-admin-your-secret-key",
   "loadBalancingMode": "priority",
   "extractThinking": true,
   "credentialRpm": 0,
   "credentialRpmOpus": 3,
   "credentialRpmSonnet": 10,
   "credentialRpmHaiku": 20,
   "credentialRpmMaxWaitMs": 0,
   "models": [
      {
         "family": "opus",
         "version": "4.8",
         "kiroId": "claude-opus-4.8",
         "displayId": "claude-opus-4-8",
         "displayName": "Claude Opus 4.8",
         "created": 1779897600,
         "maxTokens": 64000,
         "contextWindow": 1000000
      },
      {
         "family": "sonnet",
         "version": "4.6",
         "kiroId": "claude-sonnet-4.6",
         "displayId": "claude-sonnet-4-6",
         "displayName": "Claude Sonnet 4.6",
         "created": 1784249340,
         "maxTokens": 64000,
         "contextWindow": 1000000
      },
      {
         "family": "haiku",
         "kiroId": "claude-haiku-4.5",
         "displayId": "claude-haiku-4-5-20251001",
         "displayName": "Claude Haiku 4.5",
         "created": 1760486400,
         "maxTokens": 64000,
         "contextWindow": 200000
      }
   ]
}
```

> `models` 为可选项。**不配置即使用内置默认表**（涵盖 Opus 4.8/5.5、Sonnet 4.6/5.5、Haiku 4.5、GPT 5.6 Sol/Terra/Luna），上方示例仅演示自定义写法；一旦提供则整张表以配置为准（按数组顺序匹配，`-thinking` 变体自动派生）。`haiku` 一项省略了 `version`，仅靠 `family` 命中。

### credentials.json

支持单对象格式（向后兼容）或数组格式（多凭据）。

#### 字段说明

| 字段             | 类型     | 描述                                          |
|----------------|--------|---------------------------------------------|
| `id`           | number | 凭据唯一 ID（可选，仅用于 Admin API 管理；手写文件可不填）        |
| `accessToken`  | string | OAuth 访问令牌（可选，可自动刷新）                        |
| `refreshToken` | string | OAuth 刷新令牌                                  |
| `profileArn`   | string | AWS Profile ARN（可选，登录时返回）                   |
| `expiresAt`    | string | Token 过期时间 (RFC3339)                        |
| `authMethod`   | string | 认证方式：`social` 或 `idc`                       |
| `clientId`     | string | IdC 登录的客户端 ID（IdC 认证必填）                     |
| `clientSecret` | string | IdC 登录的客户端密钥（IdC 认证必填）                      |
| `priority`     | number | 凭据优先级，数字越小越优先，默认为 0                         |
| `region`       | string | 凭据级 Auth Region, 兼容字段                       |
| `authRegion`   | string | 凭据级 Auth Region，用于 Token 刷新, 未配置时回退到 region |
| `apiRegion`    | string | 凭据级 API Region，用于 API 请求                    |
| `machineId`    | string | 凭据级设备 ID（可选；优先于 config 全局值）。来源路径同 config.machineId |
| `email`        | string | 用户邮箱（可选，从 API 获取）                           |
| `proxyUrl`     | string | 凭据级代理 URL（可选，特殊值 `direct` 表示不使用代理）       |
| `proxyUsername`| string | 凭据级代理用户名（可选）                                |
| `proxyPassword`| string | 凭据级代理密码（可选）                                 |
| `endpoint`     | string | 凭据级端点名称（可选，未配置时使用 `config.defaultEndpoint`）|

说明：
- IdC / Builder-ID / IAM 在本项目里属于同一种登录方式，配置时统一使用 `authMethod: "idc"`
- 为兼容旧配置，`builder-id` / `iam` 仍可被识别，但会按 `idc` 处理

#### 单凭据格式（旧格式，向后兼容）

```json
{
   "accessToken": "请求token，一般有效期一小时，可选",
   "refreshToken": "刷新token，一般有效期7-30天不等",
   "profileArn": "arn:aws:codewhisperer:us-east-1:111112222233:profile/QWER1QAZSDFGH",
   "expiresAt": "2025-12-31T02:32:45.144Z",
   "authMethod": "social",
   "clientId": "IdC 登录需要",
   "clientSecret": "IdC 登录需要"
}
```

#### 多凭据格式（支持故障转移和自动回写）

```json
[
   {
      "refreshToken": "第一个凭据的刷新token",
      "expiresAt": "2025-12-31T02:32:45.144Z",
      "authMethod": "social",
      "priority": 0
   },
   {
      "refreshToken": "第二个凭据的刷新token",
      "expiresAt": "2025-12-31T02:32:45.144Z",
      "authMethod": "idc",
      "clientId": "xxxxxxxxx",
      "clientSecret": "xxxxxxxxx",
      "region": "us-east-2",
      "priority": 1,
      "proxyUrl": "socks5://proxy.example.com:1080",
      "proxyUsername": "user",
      "proxyPassword": "pass"
   },
   {
      "refreshToken": "第三个凭据（显式不走代理）",
      "expiresAt": "2025-12-31T02:32:45.144Z",
      "authMethod": "social",
      "priority": 2,
      "proxyUrl": "direct"
   }
]
```

多凭据特性：
- 按 `priority` 字段排序，数字越小优先级越高（默认为 0）
- 单凭据最多重试 3 次，单请求最多重试 9 次
- 自动故障转移到下一个可用凭据
- 多凭据格式下 Token 刷新后自动回写到源文件

负载均衡模式（`loadBalancingMode`，可在 config 配置或 Admin UI 运行时切换）：
- `priority`（默认）：主备式，始终使用优先级最高（priority 最小）的凭据，仅当其被禁用、额度用尽或撞上 RPM 上限时才故障转移到下一个。**同级凭据是主备关系，不会分摊负载。**
- `balanced`：least-used，每次请求选累计成功次数（`success_count`）最少的凭据。注意成功计数会持久化到 `kiro_stats.json` 并跨重启加载，因此切换初期会偏向历史计数低的凭据。
- `round-robin`：真·轮询，在可用凭据间按 `(priority, id)` 顺序严格依次轮转，**完全不看使用次数**，低流量下也能均匀分摊。可选开启会话保持（`sessionAffinityTtlSecs`，默认 `0` 关闭；同一账号的凭据之间共享上游缓存，凭据分属不同账号时建议设为 `360`）：开启后轮转粒度是「新会话」而非「单个请求」，同一会话的多轮请求留在同一凭据上以命中上游前缀缓存；新会话按各凭据剩余额度平滑加权轮转（剩余多的分到更多新会话，各凭据大致同时用完；交错分配，并发子 agent 不扎堆）。剩余额度来自上游 getUsageLimits：Admin 查余额时更新，并在该模式下每 10 分钟后台刷新；未查到额度时等权轮转。无会话标识的请求仍逐请求等权轮转。

> 三种模式的候选集都会先过滤掉禁用 / 不支持 Opus 订阅 / 已达 RPM 上限的凭据。

### Region 配置

支持多级 Region 配置，分别控制 Token 刷新和 API 请求使用的区域。

**Auth Region**（Token 刷新）优先级：
`凭据.authRegion` > `凭据.region` > `config.authRegion` > `config.region`

**API Region**（API 请求）优先级：
`凭据.apiRegion` > `config.apiRegion` > `config.region`

### 代理配置

支持全局代理和凭据级代理，凭据级代理会覆盖该凭据产生的所有出站连接（API 请求、Token 刷新、额度查询）。

**代理优先级**：`凭据.proxyUrl` > `config.proxyUrl` > 无代理

| 凭据 `proxyUrl` 值 | 行为 |
|---|---|
| 具体 URL（如 `http://proxy:8080`、`socks5://proxy:1080`） | 使用凭据指定的代理 |
| `direct` | 显式不使用代理（即使全局配置了代理） |
| 未配置（留空） | 回退到全局代理配置 |

凭据级代理示例：

```json
[
   {
      "refreshToken": "凭据A：使用自己的代理",
      "authMethod": "social",
      "proxyUrl": "socks5://proxy-a.example.com:1080",
      "proxyUsername": "user_a",
      "proxyPassword": "pass_a"
   },
   {
      "refreshToken": "凭据B：显式不走代理（直连）",
      "authMethod": "social",
      "proxyUrl": "direct"
   },
   {
      "refreshToken": "凭据C：使用全局代理（或直连，取决于 config.json）",
      "authMethod": "social"
   }
]
```

### 认证方式

客户端请求本服务时，支持两种认证方式：

1. **x-api-key Header**
   ```
   x-api-key: sk-your-api-key
   ```

2. **Authorization Bearer**
   ```
   Authorization: Bearer sk-your-api-key
   ```

### 环境变量

可通过环境变量配置日志级别：

```bash
RUST_LOG=debug ./target/release/kiro-rs
```

## API 端点

### 标准端点 (/v1)

| 端点 | 方法 | 描述 |
|------|------|------|
| `/v1/models` | GET | 获取可用模型列表 |
| `/v1/messages` | POST | 创建消息（对话） |
| `/v1/messages/count_tokens` | POST | 估算 Token 数量 |

### Claude Code 兼容端点 (/cc/v1)

| 端点 | 方法 | 描述 |
|------|------|------|
| `/cc/v1/models` | GET | 获取可用模型列表（与 `/v1` 相同） |
| `/cc/v1/messages` | POST | 创建消息（延迟 `message_start` 以校正 `input_tokens`） |
| `/cc/v1/messages/count_tokens` | POST | 估算 Token 数量（与 `/v1` 相同） |

> **`/cc/v1/messages` 与 `/v1/messages` 的区别**（注意：`/cc` 并不会全程缓冲整个流）：
> - `/v1/messages`：立即发送 `message_start`（`input_tokens` 为估算值），正文实时流式
> - `/cc/v1/messages`：等待上游 `contextUsageEvent` 后再发送 `message_start`（准确 `input_tokens`），之后实时流式；等待期间每 25 秒发送 `ping` 保活
> - `/cc/v1/messages` 还会按 tool id 缓冲 `tool_use` 事件直到 `stop`，若流在参数写到一半时结束（模型输出被截断），丢弃残缺事件并回灌一段纠正文本，提示模型分块写入

### OpenAI / Codex 兼容端点

供 Codex CLI 等 OpenAI 客户端使用，与 `/v1` 共用同一套认证与凭据池。

| 端点 | 方法 | 描述 |
|------|------|------|
| `/v1/chat/completions` | POST | Chat Completions（转换模式） |
| `/v1/responses` | POST | Responses API（原生模式，Codex 默认） |

`~/.codex/config.toml` 配置示例：

```toml
model_provider = "kiro"
model = "claude-sonnet-4-6"

[model_providers.kiro]
name = "Kiro RS"
base_url = "http://127.0.0.1:8990/v1"
env_key = "KIRO_RS_API_KEY"
wire_api = "responses"
```

然后设置环境变量：`export KIRO_RS_API_KEY=<config.json 中的 apiKey>`

> Codex 常固定发送 `gpt-5.x` 之类的模型名，可通过 `config.json` 的 `modelAliases` 映射到实际 Kiro 模型。`/v1/responses` 端点的工具参数截断纠正由 `codexTruncationCorrection` 控制（默认开）。

### 运维探针

无需认证，适合健康检查与监控接入。

| 端点 | 方法 | 描述 |
|------|------|------|
| `/healthz` | GET | 进程存活探针，恒返回 `{"status":"ok"}` |
| `/readyz` | GET | 就绪探针，至少有一个未禁用凭据时返回就绪，否则返回 503 |
| `/metrics` | GET | Prometheus 格式指标（含可用/总凭据数等） |

### Thinking 模式

支持 Claude 的 extended thinking 功能：

```json
{
  "model": "claude-sonnet-4-20250514",
  "max_tokens": 16000,
  "thinking": {
    "type": "enabled",
    "budget_tokens": 10000
  },
  "messages": [...]
}
```

### 工具调用

完整支持 Anthropic 的 tool use 功能：

```json
{
  "model": "claude-sonnet-4-20250514",
  "max_tokens": 1024,
  "tools": [
    {
      "name": "get_weather",
      "description": "获取指定城市的天气",
      "input_schema": {
        "type": "object",
        "properties": {
          "city": {"type": "string"}
        },
        "required": ["city"]
      }
    }
  ],
  "messages": [...]
}
```

## 模型映射

模型名映射由**模型注册表**驱动（`config.json` 的 `models`，未配置时用内置默认表），按 `family` + `version` 模糊匹配客户端传入的模型名（含日期后缀、`-thinking` 后缀），命中项的 `kiroId` 即为上游 Kiro 模型 ID。`match_model_def`（见 `src/anthropic/converter.rs`）是唯一的事实来源。

内置默认表：

| 客户端模型名（模糊匹配） | Kiro 模型 ID | 展示 ID | 上下文窗口 | maxTokens |
|----------------|-----------|---------|-----------|-----------|
| `*opus*` 4.8 | `claude-opus-4.8` | `claude-opus-4-8` | 1,000,000 | 64,000 |
| `*opus*` 5.5 | `claude-opus-5.5` | `claude-opus-5-5` | 1,000,000 | 64,000 |
| `*sonnet*` 5.5 | `claude-sonnet-5.5` | `claude-sonnet-5-5` | 1,000,000 | 64,000 |
| `*haiku*` | `claude-haiku-4.5` | `claude-haiku-4-5-20251001` | 200,000 | 64,000 |
| `*gpt-5.6-sol*` | `gpt-5.6-sol` | `gpt-5.6-sol` | 986,000 | 64,000 |
| `*gpt-5.6-terra*` | `gpt-5.6-terra` | `gpt-5.6-terra` | 986,000 | 64,000 |
| `*gpt-5.6-luna*` | `gpt-5.6-luna` | `gpt-5.6-luna` | 986,000 | 64,000 |
| `*sonnet*` 4.6 | `claude-sonnet-4.6` | `claude-sonnet-4-6` | 1,000,000 | 64,000 |

> 上下文窗口与 maxTokens 取自上游 `List-Available-Models` 的 `tokenLimits`。启动 5 秒后会用可用的 Kiro 凭据拉取上游模型目录，之后每 6 小时一次，按 `kiroId` 自动校正模型表里的这两项（含 `config.json` 里手写的 `models`，以及 Admin 保存后的模型表）。校正只改内存，不回写 `config.json`；拉取失败时沿用配置值。日志搜「按上游目录校正」「模型表已按上游目录校正」。

> 匹配按数组顺序取首个命中项。未命中任何规则时返回「模型不支持」（若凭据池内有 anthropic 透传凭据，则 fallback 到原样透传）。`modelAliases` 可为固定发送某模型名的客户端提供显式映射。

## Admin（可选）

当 `config.json` 配置了非空 `adminApiKey` 时，会启用：

- **Admin API（认证同 Admin API Key，`x-api-key` 或 `Authorization: Bearer`）**
  - `GET /api/admin/credentials` - 获取所有凭据状态
  - `POST /api/admin/credentials` - 添加新凭据
  - `DELETE /api/admin/credentials/:id` - 删除凭据
  - `POST /api/admin/credentials/:id/disabled` - 设置凭据禁用状态
  - `POST /api/admin/credentials/:id/priority` - 设置凭据优先级
  - `POST /api/admin/credentials/:id/reset` - 重置失败计数
  - `POST /api/admin/credentials/:id/refresh` - 强制刷新 Token
  - `GET /api/admin/credentials/:id/balance` - 获取凭据余额
  - `GET /api/admin/metrics` - 运行时监控指标（请求量、模型统计等）
  - `GET|PUT /api/admin/config/load-balancing` - 查询 / 设置负载均衡模式
  - `GET|PUT /api/admin/config/app` - 查询 / 热更新应用配置（RPM、分块写入等）

- **Admin UI**
  - `GET /admin` - 访问管理页面（需要在编译前构建 `admin-ui/dist`），提供凭据管理、实时监控与模型统计

## 注意事项

1. **凭证安全**: 请妥善保管 `credentials.json` 文件，不要提交到版本控制
2. **Token 刷新**: 服务会自动刷新过期的 Token，无需手动干预
3. **WebSearch 工具**: 当 `tools` 列表仅包含一个 `web_search` 工具时，会走内置 WebSearch 转换逻辑

## 项目结构

```
kiro-rs/
├── src/
│   ├── main.rs                 # 程序入口
│   ├── http_client.rs          # HTTP 客户端构建
│   ├── token.rs                # Token 计算模块
│   ├── metrics.rs              # Prometheus 指标
│   ├── model_stats.rs          # 模型级运行时统计
│   ├── debug.rs                # 调试工具
│   ├── test.rs                 # 测试
│   ├── model/                  # 配置和参数模型
│   │   ├── config.rs           # 应用配置
│   │   └── arg.rs              # 命令行参数
│   ├── anthropic/              # Anthropic API 兼容层
│   │   ├── router.rs           # 路由配置
│   │   ├── handlers.rs         # 请求处理器
│   │   ├── middleware.rs       # 认证中间件
│   │   ├── types.rs            # 类型定义
│   │   ├── converter.rs        # 协议转换器
│   │   ├── stream.rs           # 流式响应处理
│   │   └── websearch.rs        # WebSearch 工具处理
│   ├── openai/                 # OpenAI / Codex 兼容层
│   │   ├── handlers.rs         # /v1/chat/completions 处理器
│   │   ├── responses_handlers.rs # /v1/responses 处理器
│   │   ├── converter.rs        # Chat Completions 转换
│   │   ├── responses_converter.rs # Responses API 转换
│   │   ├── code_mode.rs        # Codex code mode 处理
│   │   ├── stream.rs           # 流式响应处理
│   │   └── responses_stream.rs # Responses 流式响应处理
│   ├── kiro/                   # Kiro API 客户端
│   │   ├── provider.rs         # API 提供者
│   │   ├── token_manager.rs    # Token 管理
│   │   ├── machine_id.rs       # 设备指纹生成
│   │   ├── model/              # 数据模型
│   │   │   ├── credentials.rs  # OAuth 凭证
│   │   │   ├── events/         # 响应事件类型
│   │   │   ├── requests/       # 请求类型
│   │   │   ├── common/         # 共享类型
│   │   │   ├── token_refresh.rs # Token 刷新模型
│   │   │   └── usage_limits.rs # 使用额度模型
│   │   └── parser/             # AWS Event Stream 解析器
│   │       ├── decoder.rs      # 流式解码器
│   │       ├── frame.rs        # 帧解析
│   │       ├── header.rs       # 头部解析
│   │       ├── error.rs        # 错误类型
│   │       └── crc.rs          # CRC 校验
│   ├── admin/                  # Admin API 模块
│   │   ├── router.rs           # 路由配置
│   │   ├── handlers.rs         # 请求处理器
│   │   ├── service.rs          # 业务逻辑服务
│   │   ├── types.rs            # 类型定义
│   │   ├── middleware.rs       # 认证中间件
│   │   └── error.rs            # 错误处理
│   ├── admin_ui/               # Admin UI 静态文件嵌入
│   │   └── router.rs           # 静态文件路由
│   └── common/                 # 公共模块
│       └── auth.rs             # 认证工具函数
├── admin-ui/                   # Admin UI 前端工程（构建产物会嵌入二进制）
├── tools/                      # 辅助工具
├── Cargo.toml                  # 项目配置
├── config.example.json         # 配置示例
├── docker-compose.yml          # Docker Compose 配置
└── Dockerfile                  # Docker 构建文件
```
