# qwen-ocr（moye 附件）

通用「本地图片目录 → 百炼 OCR / VLM 复核 / 预览包」执行器，moye/mbws 插件体系的
**自研附件**。不含任何视频/帧语义——CLI 只认图片目录（stem = 文件名去扩展名），
任何需要「图片 → 文字区域」的插件都可复用（首个消费者：moye-plugins/video-ocr
视频文字标注）。

| 项 | 值 |
| --- | --- |
| 附件名 | `qwen-ocr` |
| 版本 | Cargo.toml（附件库 name@version 不可覆写，重发必须升版本） |
| entry | 包根的 `qwen-ocr` 二进制 |
| 平台 | darwin-arm64（起步）；跨平台 `TARGETS=darwin-arm64,darwin-x64 scripts/release.sh` |
| 语言/依赖 | Rust（reqwest blocking + rustls / serde / image / base64 / anyhow），零 ffmpeg 依赖 |

## 子命令

| 子命令 | 参数 | 产物 |
| --- | --- | --- |
| `ocr` | `--images-dir D --out-dir D --report F [--images a,b] [--concurrency N(3)] [--prompt-file F]` | 每图 `<out-dir>/<stem>.json`：`{image, boxes:[{text, bbox:[x_min,y_min,x_max,y_max], polygon:[8], is_subtitle, source:"ocr"}]}` |
| `review` | `--images-dir D --boxes-dir D --out-dir D --report F [--images a,b] [--concurrency N(3)] [--prompt-file F]` | 每图 `{image, boxes(合并后), light, mohu, tiny_or_angle}`（VLM keep=false 弃框、text 纠错、is_subtitle 缺省几何兜底 y_min≥0.72h）。0.2.2 起与 ocr 同款并发闸，此前串行；0.2.4 起 boxes 带 `confidence`（VLM 打的文本置信度 0-100，钳制越界；无分不序列化） |
| `pack` | `--images-dir D --out-dir D [--max-width 960] [--quality 70]` | 每图 `<out-dir>/<stem>.txt`：`data:image/jpeg;base64,...`（规避 job.read 4MB 上限） |
| `count` | `--images-dir D --out F --report R [--images a,b] [--concurrency N(2)] [--box-thresh 0.55] [--max-side N] [--batch-size 8]` | 文本检测**计数**（不识别文字、不调大模型）：帧图 `multipart/form-data` 批量 POST 给外部计数服务 `POST {TEXT_DETECT_API_URL}/v1/detect/batch`（字段 `files`，头 `X-API-Key`；服务端单批 ≤32 张/≤64MB，缺省按 `--batch-size` 8 张小批发——请求体小、回得快），写 `--out`：`{items:[{image,count,width,height}], failed:[{image,reason}]}`。整批因坏帧被拒（400/413）→ 逐帧重发，坏帧只记自己；整批超限 → 对半拆批；503/429/网络抖动重试（见下）；一帧都没数出且是整批级故障（401/服务不可用）→ 退出码 4。**0.2.7 起**每完成一批就重写一次 `--out`（原子替换，内容为已完成的批），逐帧 `<stem> ok <N>` 行也按批输出——消费方可边跑边取数字；开跑多一行 `count service=<url> frames=<n> batches=<n> batch-size=<n> concurrency=<n>`。消费方用作「这帧文字多不多」的参考数字 |
| `scene` | `--images-dir D --image a --out F --report R [--prompt-file F]` | 单帧 VLM 场景分类 → `{image, scene_type}` 写 `--out`；已有结果 skip（断点续跑）。scene_type 是模型给的短标签（**不设枚举**，示例引导，≤10 字），形状不合格整体失败 |

**`--prompt-file`（0.2.4 起）**：提示词外置——调用方优化措辞不必重新发版附件。
ocr/scene 传纯文本整体替换；review 传模板，占位符 `{width}` `{height}` `{items}`
（items = `[{idx, text, bbox}]` JSON，缺 `{items}` 视为坏模板回落内置默认）。
读失败/空白回落内置默认并 stderr 提示，不 fail；生效时 stdout 出一行
`prompt-file <path>`。优先级：`--prompt-file` > env `QWEN_OCR_TEXT_PROMPT`（仅 ocr）> 内置默认。

- stdout 进度行：`<stem> ok <N框>` / `<stem> skip`（已有合法结果，断点续跑）/
  `<stem> fail <reason>` / `scene ok <短语>` / `scene skip`，
  开跑先来一行 `config ocr_model=<..> vlm_model=<..>`（当前生效模型——凭据覆盖值
  只有附件进程知道，面板顶栏展示靠它），
  结尾 `summary done=N failed=N skipped=N in=<入token> out=<出token>`（in/out 由
  API 响应 usage 累计；pack 等无 API 子命令不带）；报告 JSON
  `{done, failed:[{image,reason}], skipped, usage:{input_tokens, output_tokens}}`。
- 退出码：`usage=1 read=2 decode=3 api=4 write=5`；stderr 行 `qwen-ocr: <message> (<code>)`。
- 8 点 → bbox 口径：奇偶位取横纵、round、min 钳 0、max 钳画布（≤0 不封顶）、
  退化框/空文本丢弃。消费插件 TS 侧同口径（video-ocr `src/shared/qwenOcr.ts`），改这边要同步那边。

## API 与环境变量

- OCR 走 DashScope 原生 multimodal-generation（同主机 netloc 拼
  `/api/v1/services/aigc/multimodal-generation/generation`），model 默认 `qwen-vl-ocr`，
  `ocr_options.task=advanced_recognition`，min_pixels 3072 / max_pixels 8388608；
  报文 content 里带文字提示（需求口径：**繁体字不转简体，古文牌匾/楹联/碑文按古文
  阅读顺序从右至左、从上至下输出；敏感信息（身份证/车牌/门牌）不识别标注直接跳过**
  ——数据集不收录个人信息，review 的 keep 判据同口径兜底；env `QWEN_OCR_TEXT_PROMPT`
  可覆盖，留空则不发送）；
- VLM 走同主机 OpenAI 兼容 `/chat/completions`，model 默认 `qwen3.8-flash`
  （temperature 0 / max_tokens 1024 / enable_thinking false）；review 与 scene 共用；
- 重试 4 次（HTTP 429/5xx + 连接/超时），退避 1/2/4s，单请求超时 120s；
- `count` 子命令另读两个 env（宿主经消费插件 manifest `credentials` 声明注入）：`TEXT_DETECT_API_URL`
  （服务地址，协议 + 主机）、`TEXT_DETECT_API_KEY`（`X-API-Key`）。服务在海外：连接超时 30s、
  单请求超时 300s，瞬时错误最多试 3 次（退避 1/2s）；
- env：`QWEN_OCR_API_KEY`（fallback `DASHSCOPE_API_KEY` / `BAILIAN_API_KEY`——宿主经
  manifest `credentials` 声明注入）、`QWEN_OCR_BASE_URL`、`QWEN_OCR_MODEL`、`QWEN_VLM_MODEL`、
  `QWEN_OCR_TEXT_PROMPT`（并发不由 env 控制，走 `--concurrency` 参数）。
- 已实测：百炼 MaaS 上 `qwen-vl-ocr` 可用、`qwen3.5-ocr` 报 Model not exist。

## 开发

```bash
cargo test          # 12 例：prompt 组装与模板覆盖 / bbox 转换 / 合并与 confidence / 退避序列 / CLI 解析
cargo build --release
```

插件仓里的 dev 替身（macOS Vision OCR，无 key 可跑）在
`moye-plugins/video-ocr/scripts/dev/mock-qwen-ocr.mjs`，与本仓 CLI 契约同形。

## 发布（附件交付）

```bash
scripts/release.sh                          # 构建 + 打包 + sha256 + 打印录入元数据
GITEA_TOKEN=xxx scripts/release.sh          # 另外建 release（tag att/qwen-ocr/v<ver>）并传资产
PLUGIN_CONFIG=../moye-plugins/video-ocr/mbws.config.ts scripts/release.sh   # 附带消费插件版本一致性检查
```

release API 按 git remote 自动识别双平台：`github.com` → api.github.com /
uploads.github.com（token 用 GitHub PAT），其余（union 自建 Gitea）→ 同主机
`/api/v1` + multipart。本仓当前 remote 是
`github.com:mobiwusi-dev/qwen-ocr`。

流程：release（或直传资产）→ union 附件库页面录入发布单（name/version/entry/
platform/sha256，填 source_repo/source_ref 出处供审计）→ 平台审批上架 → 消费插件
`pnpm build` 可过。附件未上架期间，插件仓本地自检用
`MBWS_BUILD_ALLOW_UNRESOLVED_ATTACHMENTS=1 pnpm build`（SDK 0.5.2+ 逃生门）。

**版本规则**：附件库 name@version 不可覆写——任何修正都升 Cargo.toml 版本号再发，
并同步消费插件的 `attachments` 声明（可用 `PLUGIN_CONFIG=` 自查）。
