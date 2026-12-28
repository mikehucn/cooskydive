# cooskydive

Vision-driven desktop GUI agent loop: a low-thinking FAST action loop
(one streaming model call per step, actions executed line-by-line as they
generate) plus a slow reflection verifier that only runs when the fast
loop stops. Derived from MiniSkydive under Apache-2.0 (see NOTICE).

Official website: <https://flzs.top/cooskydive>.

Tasks can be given by typing or by speaking: locally transcribed speech
enters the same loop, a partial utterance can trigger a speculative step,
mid-task spoken additions are injected as live notes without overturning
the running task, and wake-word commands fire instantly at zero LLM cost;
progress and replies can be spoken back.

## Shape

- `Engine` (in `engine.rs`) is host-agnostic. Hosts inject:
  - `CaptureProvider` — screen frames (`capture.rs`; Windows GDI,
    macOS `screencapture`, Android via ADB screencap).
  - `InputExecutor` — click/type/hotkey/open (`executor.rs`; Windows
    SendInput, macOS CoreGraphics CGEvent via raw FFI, Android via
    `adb shell input`).
  - `EngineEventSink` — user-visible events (desktop emit, MCP log, tests).
  - History directory — on-disk archive (`history.txt`, `events.jsonl`,
    `frames/`) used by reflection recall.
- Model endpoint arrives as `VisionModelConfig`; the crate never reads
  host config files, never logs keys, and has no UI-framework dependency.

## Glossary

| Term | Meaning |
|---|---|
| FAST loop | The low-thinking action loop: one streaming call per step, actions executed as they generate |
| Reflection | One slow quality check after the fast loop stops; outputs `task_completed` / `should_continue` / `next_action_plan` |
| Speculation | When a partial utterance arrives, run one step on the likely intent instead of waiting |
| Instant act | A zero-cost action that needs no model call (e.g. spoken “stop” / “clear”) |
| Live note | New speech arriving mid-task, injected as context instead of overturning the running task |
| KV prefill warming | Sending the prefix before the user finishes speaking, to hit the server-side prefix cache and cut first-token latency |
| Action line | One instruction line from the model, e.g. `click 640 420`, `type "hello"`, `done` |
| Image tier | Screenshot long-edge and JPEG quality chosen per step type, to save tokens |

## Use

```rust
let engine = cooskydive::Engine::new(
    vision_cfg,                 // base_url / api_key / wire_model / dialect / session_id
    cooskydive::EngineConfig::default(),
    history_dir,                // archive location
    std::sync::Arc::new(MySink),
    "cooskydive",
)?;
engine.submit_text("open notepad and type hello", "voice")?;
engine.submit_partial_speech("open not", true).await; // speculative step
```

See `crates/cooskydive/examples/minimal.rs` for a compile-checked skeleton.

## How a task runs

```
User input (typed / full utterance / partial utterance)
        │
        ├─ Partial utterance ─→ Speculation layer: instant act (zero LLM) / one probe step / live-note injection / KV prefill warming
        │
        ▼
Capture current frame (tier-scaled + JPEG + byte-dedup)
        │
        ▼
FAST loop: one streaming model call
        │  Action lines are parsed and executed as they generate (click / type / hotkey / open / wait / speak)
        │  Re-capture after every step, then next step (defaults: 36 steps per task, burst 12)
        ▼
Loop stops (done / step cap / cycle detection / empty stop / cancelled / error)
        │
        ▼
Reflection loop: one slow model call, reviewing history and pre/post frames
        ├─ Complete → finish (receipt first, async verification after)
        └─ Incomplete → back into the FAST loop with next_action_plan
```

Key details:

- **Cycle detection**: an action signature is built from verb + coordinates/text/target; repeating the same signature is recognized as spinning in place and escalates to the reflection loop.
- **Cancel vs. error split**: a user interrupt and a provider failure are two different events, no longer merged into one message.
- **Done-first receipt**: the user gets a “done” receipt first, and async verification runs in the background, so nobody waits idle.

## EngineConfig reference (`EngineConfig::default()`)

| Field | Default | Meaning |
|---|---|---|
| `max_steps_per_task` | 36 | Maximum steps for a single task |
| `fast_burst_max_steps` | 12 | Burst step cap; exceeding it escalates to reflection |
| `reflect_mode` | `smart` | Reflection trigger policy (`smart` / `always`) |
| `coord_space` | `pixel` | Coordinate space (`pixel` / `normalized`) |
| `device_target` | `auto` | Target device: `auto` / `windows` / `macos` / `linux` / `android` |
| `post_action_settle_ms` | 250 | Wait after an action for the UI to settle (ms) |
| `watch_max_edge` / `jpeg_quality` | 1470 / 65 | Default frame size |
| `early_action_on_partial` | `true` | Whether a partial utterance may run ahead |
| `allow_slow_bash` | `false` | Whether the reflection loop may use the shell tool (off by default, 30s timeout, audited output) |
| `memory_max_tokens` | 32000 | Memory window budget; compressed to a summary when exceeded |
| `frame_retention_max` | 200 | Cap on archived history frames |

## Standalone application & MCP sidecar

Two thin hosts live next to this crate in the same repository:

- `cooskydive-bin` — standalone app with its own settings file
  (`[llm] [agent] [context] [vad] [asr] [server] [hud]`, mirroring the
  original `config.toml`), a native HUD window (Windows; terminal loop
  elsewhere), segment mic transcription through a sherpa-onnx SenseVoice
  executable, and optional spoken replies. Run `cooskydive --init-config`
  to write defaults. When embedded into a host application, the host
  does **not** read this file — it constructs the core directly with its
  own settings and HUD.
- `cooskydive-mcp` — stdio MCP server exposing `computer_screenshot`,
  `computer_action` and `computer_open` (`computer_delegate` is present
  in the tool list but disabled).

## Platform support

| Platform | Capture | Input | Notes |
|---|---|---|---|
| Windows 10/11 | GDI BitBlt, per-monitor DPI v2, multi-display enumeration | SendInput (virtual-desktop absolute mouse, Unicode typing), UIPI detection | Reference platform |
| macOS | `screencapture` (single display v1) | CoreGraphics CGEvent (mouse/keyboard/scroll/Unicode), `open` for apps/URLs | Needs Accessibility + Screen Recording permission; Retina scale heuristic v1; not yet actually tested on a Mac |
| Android | `adb exec-out screencap` | `adb shell input` tap/swipe/text/keyevent, monkey launch | Set `device_target="android"` + `adb_serial` |
| Linux | — | — | Not yet supported |

## Highlights vs. the Python original

- Same FAST/reflection/speculation algorithms and config defaults, minus:
  split cancel/error event kinds (no more “interrupted by user” for
  provider failures), done-first completion receipts with async
  verification, single-frame FAST turns with adaptive image tiers,
  frame archive retention cap, in-process event delivery (no file polling).
- Multi-display enumeration with virtual-desktop coordinates (the
  original captures only the primary display).
- Token economy: FAST turns carry one frame (previous frame only joins
  the reflection pre/post pair), three image tiers by step type
  (1470/q65 locate, 1120/q55 confirm, 960/q55 input/scroll), action-point
  ROI crops at full edge, and byte-dedup for unchanged frames.

## Known limitations

- Overlay annotations (`pen`/`marker`/`circle`/`ellipse`/`label`/
  `caption`) are parsed and recorded but not rendered yet; in-app canvas
  strokes (`stroke`, plain `circle`/`ellipse`) do execute as real drags.
  The virtual cursor hint sets the real cursor position before clicks on
  Windows instead of drawing a separate pointer.
- No HTTP/WS daemon surface (the original `serve` API), no proactive
  screen-watch, no realtime-voice bridge, and no alternative ASR
  backends (faster-whisper/funASR/Qwen). Standalone mic mode is
  segment-based (energy VAD); streaming partials exist in the embedded
  host path.
- History compaction is a mechanical snippet summary (no summarizer
  model call), and the reflection bash loop is default-off behind
  `allow_slow_bash` with a 30s timeout and audited output.

## Build & test standalone

```sh
cargo test -p cooskydive
cargo run -p cooskydive-bin -- --init-config
cargo run -p cooskydive-bin
```

## License

Apache-2.0. See `crates/cooskydive/LICENSE` and `crates/cooskydive/NOTICE` (derivation from MiniSkydive).

---

# 中文说明（Chinese Guide）

> 本节是上方英文原文的中文导读，条目与代码一一对应；英文原文保持不变，作为权威描述。

## 1. 这是什么

cooskydive 是一个「看图办事」的桌面 GUI 智能体内核：截屏 → 把这一帧画面交给视觉大模型 → 模型流式吐出逐行动作指令 → 立即逐行执行（点击、输入、热键、开应用）→ 再看新的一帧，形成闭环。

任务既可以打字下达，也可以开口说：语音经本地识别转写后进入同一闭环，半句到达即可推测先行，中途补充的口述作为实时备注注入当前任务而不推翻它，唤醒词类口令可零成本即时触发；执行进度与回复支持语音播报。

它由两个节奏不同的环组成：

- **FAST 快环（低思考）**：每一步只发起一次流式模型调用，动作边生成边执行，追求「像人一样快」的手速。
- **反射校验环（慢思考）**：只有当快环停下来（done / 到达步数上限 / 检测到原地打转）时才启动，用一次严格的 JSON 判定回答三个问题——任务完成了吗、还要不要继续、下一步做什么。

整体移植自 MiniSkydive（Apache-2.0，见 `crates/cooskydive/NOTICE`），算法与默认配置保持一致，工程实现改为纯 Rust、与宿主框架彻底解耦。

官网入口：<https://flzs.top/cooskydive>。

## 2. 术语表

| 术语 | 含义 |
|---|---|
| FAST 环 | 单步单次流式调用、边生成边执行的低思考动作循环 |
| 反射（Reflection） | 快环停止后的一次慢速质量校验，输出 `task_completed` / `should_continue` / `next_action_plan` |
| 推测执行（Speculation） | 语音半句到达时，先按「大概要做什么」抢跑一步，省掉等待 |
| 即时动作（Instant Act） | 完全不调模型的零成本动作（如「打住」「清空」这类口头指令） |
| 实时备注（Live Note） | 任务运行中到达的新语音，作为上下文备注注入，而不是推翻正在跑的任务 |
| KV 预热（Prefill Warming） | 用户还没说完就先把前缀发过去，命中服务端前缀缓存，降低首字延迟 |
| 动作行（Action Line） | 模型输出的一行指令，如 `click 640 420`、`type "hello"`、`done` |
| 帧档位（Image Tier） | 按步骤类型选择截屏长边与 JPEG 质量，用来省 token |

## 3. 架构：一个内核，四个注入点

`Engine`（`src/engine.rs`）本身不认识任何宿主，宿主必须注入四样东西：

| 注入项 | trait / 位置 | 职责 |
|---|---|---|
| 截屏 | `CaptureProvider`（`capture.rs`） | 出帧：Windows GDI、macOS `screencapture`、Android `adb screencap` |
| 输入执行 | `InputExecutor`（`executor.rs`） | 动作落地：Windows SendInput、macOS CGEvent（裸 FFI）、Android `adb shell input` |
| 事件出口 | `EngineEventSink` | 把 `user_input` / `step` / `done` / `error` 送到宿主：桌面窗口、MCP 日志或测试断言 |
| 历史目录 | 磁盘路径（`history.rs`） | 落盘 `history.txt`、`events.jsonl`、`frames/`，供反射环节回收上下文 |

模型端点通过 `VisionModelConfig`（`base_url` / `api_key` / `wire_model` / `dialect` / `session_id`）传入。内核**不读宿主配置文件、不打印密钥、不依赖任何 UI 框架**——因此它能在桌面应用、MCP sidecar、单元测试里以完全相同的方式编译和运行。

## 4. 一次任务是怎么跑的

```
用户输入（打字 / 语音整句 / 语音半句）
        │
        ├─ 语音半句 ─→ 推测层：即时动作（零 LLM）/ 一步试探 / 备注注入 / KV 预热
        │
        ▼
     截取当前屏幕帧（按档位缩放 + JPEG 压缩 + 字节去重）
        │
        ▼
  FAST 环：流式一次模型调用
        │  动作行边生成边解析边执行（点击/输入/热键/开应用/等待/说话）
        │  每步后重新截屏，进入下一步（默认单任务上限 36 步，突发 12 步）
        ▼
   环停止（done / 步数上限 / 循环检测 / 空停 / 被取消 / 报错）
        │
        ▼
  反射环：一次慢速模型调用，回顾历史与前后帧
        ├─ 判定完成 → 收尾（先回执、后异步校验）
        └─ 判定未完成 → 带着 next_action_plan 再进 FAST 环
```

关键细节：

- **循环检测**：用「动词 + 坐标/文本/目标」拼出动作签名，重复同一签名会被识别为原地打转并升级到反射环。
- **取消与报错的拆分**：用户主动打断与供应商失败是两种事件，不再混成一句话。
- **完成回执优先**：先给用户「已完成」的回执，再在后台异步校验，避免用户干等。

## 5. 省 token 的四个手段

1. **FAST 步只带一帧**：上一帧仅在反射环节的「执行前/执行后」对照里出现。
2. **三档图像规格**：定位步骤 1470 长边 / q65，确认步骤 1120 / q55，输入与滚动 960 / q55。
3. **动作点 ROI 裁剪**：对需要精确定位的画面区域按原分辨率裁切，而不是放大整张图。
4. **帧字节去重**：画面没变就复用同一份字节，配合历史帧归档上限（默认 200 帧）避免磁盘膨胀。

## 6. 配置项速查（`EngineConfig::default()`）

| 字段 | 默认值 | 说明 |
|---|---|---|
| `max_steps_per_task` | 36 | 单个任务最大步数 |
| `fast_burst_max_steps` | 12 | 突发步数上限，超过即升级反射 |
| `reflect_mode` | `smart` | 反射触发策略（`smart` / `always`） |
| `coord_space` | `pixel` | 坐标空间（`pixel` / `normalized`） |
| `device_target` | `auto` | 目标设备：`auto`/`windows`/`macos`/`linux`/`android` |
| `post_action_settle_ms` | 250 | 动作后等待界面稳定的时间（毫秒） |
| `watch_max_edge` / `jpeg_quality` | 1470 / 65 | 默认帧规格 |
| `early_action_on_partial` | `true` | 半句语音是否允许抢跑 |
| `allow_slow_bash` | `false` | 反射环是否可用 shell 工具（默认关，30s 超时、输出审计） |
| `memory_max_tokens` | 32000 | 记忆窗口预算，超限压缩为摘要 |
| `frame_retention_max` | 200 | 历史帧保留上限 |

## 7. 两个薄宿主

- **`cooskydive-bin`**：独立桌面应用。自带设置文件（`[llm] [agent] [context] [vad] [asr] [server] [hud]`，对应原版 `config.toml`）、原生 HUD 窗口（Windows；其他平台为终端循环）、基于 sherpa-onnx SenseVoice 的分段麦克风转写、可选语音播报。`cooskydive --init-config` 生成默认配置。**被嵌入宿主时，宿主不读这个文件**——宿主直接用自己的设置构造内核。
- **`cooskydive-mcp`**：stdio MCP 服务端，暴露 `computer_screenshot`、`computer_action`、`computer_open` 三个工具（`computer_delegate` 在工具列表中但处于关闭状态）。

## 8. 平台矩阵

| 平台 | 截屏 | 输入 | 备注 |
|---|---|---|---|
| Windows 10/11 | GDI BitBlt、每显示器 DPI v2、多屏枚举 | SendInput（虚拟桌面绝对坐标、Unicode 输入）、UIPI 检测 | **参考平台**，功能最完整 |
| macOS | `screencapture`（v1 仅单屏） | CoreGraphics CGEvent（鼠标/键盘/滚动/Unicode），`open` 打开应用与 URL | 需授予「辅助功能」+「屏幕录制」权限；Retina 缩放为启发式 v1；尚未在真实 Mac 设备上实测 |
| Android | `adb exec-out screencap` | `adb shell input` 点击/滑动/文本/按键，monkey 启动 | 需设 `device_target="android"` 与 `adb_serial` |
| Linux | — | — | 尚未支持 |

## 9. 与 Python 原版的差异

- 保留：FAST / 反射 / 推测的算法与配置默认值。
- 移除：把「取消」和「报错」拆成两个事件种类（供应商失败不再显示为「被用户打断」）。
- 新增：完成回执优先 + 异步校验；FAST 单帧轮次 + 自适应图像档位；历史帧保留上限；进程内事件投递（不再轮询文件）。
- 增强：多显示器枚举与虚拟桌面坐标（原版只截主屏）。
- 精简 token：单帧轮次、三档图像规格、动作点 ROI 原分辨率裁切、未变化帧字节去重。

## 10. 已知限制

- 覆盖层标注（`pen` / `marker` / `circle` / `ellipse` / `label` / `caption`）能解析、能记录，但**尚未渲染**；应用内画布笔画（`stroke`、纯 `circle`/`ellipse`）会作为真实拖动执行。Windows 下的虚拟光标提示会先把真实光标移到目标位置再点击，而不是另画一个指针。
- 没有 HTTP/WS 守护进程接口（原版 `serve` API）、没有主动屏幕监视、没有实时语音桥接、也没有其它 ASR 后端（faster-whisper / funASR / Qwen）。独立模式的麦克风为分段式（能量 VAD）；流式半句只存在于被嵌入宿主的路径里。
- 历史压缩是机械式片段摘要（不调用摘要模型）；反射环节的 bash 工具默认关闭（`allow_slow_bash`），开启后 30s 超时、输出留痕。

## 11. 构建与测试

```sh
cargo test -p cooskydive                        # 单元测试
cargo run -p cooskydive-bin -- --init-config    # 生成默认配置
cargo run -p cooskydive-bin                     # 启动独立应用
```

最小可用示例见 `crates/cooskydive/examples/minimal.rs`（编译期校验的骨架）。

## 12. 许可

Apache-2.0。完整条款见 `crates/cooskydive/LICENSE`；派生关系与上游版权见 `crates/cooskydive/NOTICE`。

---

## CooCoder 说明

CooCoder 编程智能体（CooCoder Desktop）——打开文件夹即进入完整 IDE 的桌面 AI 编程助手。`cooskydive` 是其中的电脑控制内核，已完整应用在 CooCoder Desktop 中，并在语音控制、电脑操控等实际场景里稳定运行：看图办事、边看边执行，让电脑操作像人一样自然。项目主页：<https://flzs.top/coocoder/>

CooCoder AI Coding Agent (CooCoder Desktop) — a desktop AI programming assistant that opens a folder straight into a full IDE. `cooskydive` is its computer-control kernel and is already fully applied in CooCoder Desktop, running stably in real scenarios such as voice control and computer operation: it works by seeing the screen and acting on it, so operating the computer feels as natural as doing it yourself. Project homepage: <https://flzs.top/coocoder/>


### 功能模块

1. **AI Office 组件** — 全功能带 AI 模块的办公套件，不需要安装 Microsoft Office 或 WPS，支持 Word、Excel、PPT、PDF 的 AI 生成与排版。免注册、免会员。
2. **语音控制** — 开口即可操控电脑：语音实时转写为指令，直达 `cooskydive` 电脑控制内核看屏执行；边说边执行（推测执行先行一步），执行进度与结果可语音播报。识别在本地完成，敏感操作仍需确认。
3. **会议转录｜开完会，纪要已经写好**
   - 本机离线引擎实时转写，中、英、日、韩、粤即说即出字，断网照常工作，中英互译同样在本地完成；
   - 说话人自动分离，谁说了什么一目了然；会后一键生成 AI 纪要，概要、要点、决议、行动项直接成稿；
   - 中英双语字幕板可拖动、缩放、置顶，投屏分享不受限；
   - 录音与文稿支持 Markdown / TXT / SRT / PDF / Word / Excel 六种格式导出；
   - 一键回流本地知识库，每次会议都沉淀为可检索资料；
   - 支持导入历史录音，旧音频也能变成文字。
4. **屏幕录制｜录、剪、出片，全程在本地** — 全屏或指定窗口随心录；时间线上分割、修剪、0.25–4 倍变速，五类标注配合光标点击涟漪，让每一步操作都看得清。字幕由 AI 本地生成，也可直接引用会议转录的文字稿。导出 MP4 / GIF，四档画质可选，软字幕随片携带。教程、演示、复盘视频，录完即用。
5. **技能录制｜你会做的，教给 AI 做** — 打开技能录制，像平时一样操作：边做、边讲、边录屏，AI 在旁边学——屏幕操作与口述讲解一并记录，窗口、网址、剪贴板线索同步采集。密码、API Key、私钥、银行卡号等敏感信息，在进入分析之前先由本地完成脱敏。录制结束自动沉淀为一份可编辑、可复用的技能。交给 AI 执行时不依赖固定坐标，界面变了照样能做；还能挂上定时任务，每天自动替你跑一遍。做好的技能可分享到技能市场，别人一键安装即用。
6. **容器管理｜不必另装 Docker，对话即可运维** — 内置轻量容器引擎，开机即用、极速启动。容器、镜像、卷、网络全部 AI 对话式管理——说一句话就能建容器、拉镜像、看日志。项目一键部署进容器，配合内置终端与编程模块，从写代码到跑服务形成闭环。危险操作默认拦截、逐条审批，交由 AI 处理时始终有确认环节。
7. **手机连接与投屏** — 连接手机、iPad 投屏，带 AI 引擎：支持电脑端播放手机声音、操控手机、文件互传、AI 管理文件与照片，打通电脑与手机办公一体化。
8. **本地知识库｜把散落的资料变成随问随答的资产** — PDF、Word、PPT、Excel、CSV、网页导入即在本机建立索引。全文检索与语义检索双路并行，回答带引用编号，点击直达原文；「仅知识库」模式只依据你的资料作答，不做联网补充。在此基础上还能再加工：写综述、做对比、生成新文件，导出 Word / Excel / 笔记，或一键生成思维导图。项目维度与文件夹维度两套体系，个人笔记与成堆文档分开管理。

### Features

1. **AI Office suite** — a full-featured office suite with AI built in; no Microsoft Office or WPS installation required. AI generation and layout for Word, Excel, PPT and PDF. No registration, no membership.
2. **Voice control** — speak to drive the computer: speech is transcribed in real time into commands that go straight to the `cooskydive` computer-control kernel, which acts on what it sees on screen. Executes as you speak (speculative stepping), with progress and results spoken back. Recognition runs locally, and sensitive actions still require confirmation.
3. **Meeting transcription | finished the meeting, the minutes are already written**
   - Real-time transcription by the on-device offline engine in Chinese, English, Japanese, Korean and Cantonese — it works without a network, and Chinese–English translation is done locally too;
   - Automatic speaker diarization, so who said what is clear at a glance; one-click AI minutes with summary, key points, decisions and action items ready to go;
   - A bilingual subtitle board that can be dragged, resized and kept on top, never getting in the way of screen sharing;
   - Recordings and transcripts export to Markdown / TXT / SRT / PDF / Word / Excel;
   - One click sends a meeting back into the local knowledge base, so every meeting becomes searchable material;
   - Import existing recordings — old audio becomes text too.
4. **Screen recording | record, cut, export — all local** — Record the full screen or any window; split and trim on the timeline, 0.25–4x speed changes, five kinds of annotation plus click ripples so every step is easy to follow. Subtitles are generated locally by AI, or taken straight from the meeting transcript. Export MP4 / GIF at four quality levels, soft subtitles carried along. Tutorials, demos and reviews, ready to use right after recording.
5. **Skill recording | teach the AI what you can do** — Open skill recording and just work as usual: doing, explaining and screen-recording at the same time while the AI learns alongside — screen actions and spoken narration are captured together, along with window, URL and clipboard cues. Sensitive information such as passwords, API keys, private keys and bank card numbers is redacted locally before any analysis. When you finish, it settles into an editable, reusable skill. Executed by AI without fixed coordinates, it still works when the UI changes; it can also run on a schedule, every day, automatically. Finished skills can be shared to the skill marketplace for one-click installation.
6. **Container management | no separate Docker install, operate by conversation** — A built-in lightweight container engine, ready on boot and fast to start. Containers, images, volumes and networks are all managed by talking to the AI — one sentence builds a container, pulls an image or shows logs. Deploy a project into a container in one click, and with the built-in terminal and programming module, the loop from writing code to running a service closes. Dangerous operations are blocked by default and approved one by one — AI handling always keeps a confirmation step.
7. **Phone & tablet connection and mirroring** — Connect and mirror phones and iPads with an AI engine on board: play phone audio on the PC, control the phone from the PC, transfer files, and let AI manage files and photos — computer and phone office work in one place.
8. **Local knowledge base | turn scattered material into an ask-anything asset** — PDF, Word, PPT, Excel, CSV and web pages are indexed on this machine as soon as they are imported. Full-text and semantic search run side by side; answers carry citation markers that jump straight to the source; "knowledge base only" mode answers solely from your material, with no web supplementation. From there you can go further: write surveys, make comparisons, generate new files, export Word / Excel / notes, or generate a mind map in one click. Two organizing systems — project-based and folder-based — keep personal notes and document piles apart.

![CooCoder 01](crates/cooskydive/readme/1.png)
![CooCoder 01EN](crates/cooskydive/readme/1EN.png)
![CooCoder 02](crates/cooskydive/readme/2.png)
![CooCoder 03](crates/cooskydive/readme/3.png)
![CooCoder 04](crates/cooskydive/readme/4.png)
![CooCoder 05](crates/cooskydive/readme/5.png)
![CooCoder 06](crates/cooskydive/readme/6.png)
![CooCoder 07](crates/cooskydive/readme/7.png)
![CooCoder 08](crates/cooskydive/readme/8.png)
![CooCoder 09](crates/cooskydive/readme/9.png)
![CooCoder 10](crates/cooskydive/readme/10.png)
![CooCoder 11](crates/cooskydive/readme/11.png)
![CooCoder 12](crates/cooskydive/readme/12.png)
![CooCoder 13](crates/cooskydive/readme/13.png)
![CooCoder 14](crates/cooskydive/readme/14.png)
![CooCoder 15](crates/cooskydive/readme/15.png)
![CooCoder 16](crates/cooskydive/readme/16.png)
![CooCoder 17](crates/cooskydive/readme/17.png)
![CooCoder 18](crates/cooskydive/readme/18.png)
![CooCoder 19](crates/cooskydive/readme/19.png)

### 联系作者 · Contact

如有使用方面需要交流，欢迎扫码添加作者微信，交流 cooskydive 与 CooCoder 的使用与合作。For usage questions, feel free to scan the QR code and add the author on WeChat to connect about cooskydive and CooCoder.

<img src="crates/cooskydive/readme/wechat-qr.jpg" width="300" alt="微信二维码 · WeChat QR code">
