# omnish-daemon 模块

**功能:** 守护进程服务，管理会话、处理客户端请求、集成LLM后端

## 模块概述

omnish-daemon 是omnish系统的核心守护进程，负责：
1. 管理终端会话的生命周期（创建、结束、持久化）
2. 接收并处理来自客户端的I/O数据流
3. 存储命令历史记录和终端输出
4. 集成LLM后端处理用户查询和自动补全请求
5. 提供RPC服务接口供客户端调用
6. 认证和安全（令牌认证、TLS加密）
7. 定时任务管理（会话驱逐、日报、小时摘要、磁盘清理、对话摘要、自动更新）
8. 管理多轮聊天对话（线程存储、恢复、列表、删除，支持工具使用）
9. 补全采样（pending sample 捕获、JSONL 持久化）
10. 插件管理（基于 tool.json 的元数据插件系统，内置工具 + 外部插件，所有工具强制沙箱；ToolRegistry 统一管理工具元数据）
11. 智能体循环（Agent Loop）实现多轮工具调用，支持流式消息、守护进程侧取消、客户端侧工具转发、并行执行和增量状态更新（最多 100 次迭代）
12. 提示词管理（PromptManager 可组合系统提示词片段，支持用户覆盖）
13. 工具结果格式化（FormatterManager 模块，内置 read/edit/default 格式化器注册表 + 外部格式化器子进程支持）
14. 守护进程日志轮转（每日自动轮转到 `~/.omnish/logs/daemon.log`）
15. 自动更新与优雅重启（升级后以退出码 42 退出，由 systemd 用新二进制重启；UpdateCache 管理多平台包缓存，支持客户端版本检查与流式包分发）
16. 配置管理（基于 config_schema.toml 的 TUI 配置菜单，支持 ConfigQuery/ConfigUpdate 消息，变更写回 daemon.toml 或对应用户任务文件）
17. 线程级模型选择（每个聊天线程可独立指定 LLM 后端模型）
18. 线程用量追踪（`/thread stats` 命令，ThreadUsage 存储在 ThreadMeta 中，支持累计/单次用量、缓存命中率、模型切换重置）

守护进程以Unix domain socket方式运行，支持多个客户端同时连接。工作线程数上限为 30（`available_parallelism().min(30)`）。

## 重要数据结构

### `DaemonServer`
守护进程服务器主结构，包含：
- `session_mgr`: `Arc<SessionManager>` - 会话管理器实例
- `llm_backend`: `SharedLlmBackend`（即 `Arc<RwLock<Arc<MultiBackend>>>`）- LLM后端（始终存在，创建失败时回退到 `MultiBackend::from_single(Arc::new(UnavailableBackend))`）
- `task_mgr`: `Arc<Mutex<TaskManager>>` - 定时任务管理器
- `conv_mgr`: `Arc<ConversationManager>` - 对话管理器
- `plugin_mgr`: `Arc<PluginManager>` - 插件管理器
- `pending_agent_loops`: `Arc<Mutex<HashMap<String, AgentLoopState>>>` - 等待客户端工具结果的暂停态智能体循环
- `tool_registry`: `Arc<ToolRegistry>` - 统一工具元数据注册表（display_name、formatter、status_template 等）
- `formatter_mgr`: `Arc<FormatterManager>` - 工具结果格式化管理器（内置格式化器 + 外部格式化器子进程）
- `cancel_flags`: `CancelFlags` - 智能体循环取消标志映射（request_id → AtomicBool），用于守护进程侧 Cancel 支持
- `update_cache`: `Arc<UpdateCache>` - 更新包缓存管理器，用于客户端版本检查和包分发
- `plugin_bundler`: `Arc<PluginBundler>` - 插件包打包器（缓存最新 checksum），供 `PluginSyncCheck` 处理与 `PluginBundleTask` 共享
- `clients_history`: `Arc<ClientsHistory>` - 持久化的客户端连接历史（`$omnish_dir/clients.json`），deploy 菜单的真值源
- `opts`: `Arc<ServerOpts>` - 共享运行时选项（代理、沙箱规则、配置文件路径、活跃配置副本）

**LLM 后端热重载：**
- 启动时 spawn 后台任务订阅 `ConfigSection::Llm`，配置变更时重建 `MultiBackend` 并原子替换 `SharedLlmBackend` 中的值
- 重建失败时保留当前后端并记录 warning 日志
- `handle_message` 在每次请求时通过 `llm_holder.read().unwrap().clone()` 读取当前后端

**`HandlerCtx` 捆绑（#566）：** `handle_message` 把每个 RPC 请求上下文（session 管理器、LLM 后端、tool registry、peer push 通道等共享状态）封装为 `HandlerCtx` 结构体，替代原先一长串独立参数；冗长的 match 分支也抽成独立的 `handle_*` 函数，保留主分发函数的可读性。

**聊天模型名动态获取：**
- 原有的静态 `chat_model_name` 字段已移除
- 现在在 `handle_message` 开头动态计算：`llm.model_name_for_use_case(UseCase::Chat)`
- 若模型名为 "unavailable"，返回 None（不显示 ghost hint）

### `AgentLoopState`
暂停态的智能体循环，等待客户端侧工具执行结果返回后恢复，包含：
- `llm_req`: `LlmRequest` - 累积的 LLM 请求（含完整对话历史）
- `saved_up_to`: `usize` - 已持久化的 extra_messages 索引（每次中间持久化后前进，而非仅在最终保存时更新）
- `pending_tool_calls`: `Vec<ToolCall>` - 当前轮次的所有工具调用
- `completed_results`: `Vec<ToolResult>` - 已完成的工具结果
- `messages`: `Vec<Message>` - 累积的响应消息（ChatToolStatus 等）
- `iteration`: `usize` - 当前迭代次数
- `cm`: `ChatMessage` - 原始聊天消息请求
- `start`: `Instant` - 循环开始时间（用于超时检测）
- `command_query_tool`: `CommandQueryTool` - 命令查询工具实例
- `effective_backend`: `Arc<dyn LlmBackend>` - 本次循环实际使用的后端（保留线程级模型覆盖，防止恢复后退回默认后端）
- `llm_retries`: `u32` - 当前智能体循环中已使用的 LLM 连接重试次数
- `cumulative_usage`: `Usage` - 当前智能体循环中所有 LLM 调用的**累计** token 用量（跨多次迭代累加）
- `last_response_usage`: `Usage` - 最近一次 LLM API 调用的 token 用量（每次调用覆盖更新，用于 `/thread stats` 的 context 显示）
- `last_model`: `String` - 最近一次 LLM 响应的模型名称（通过 `backend.chat_default_name()` 获取配置后端名，避免 multi-backend 时显示 "multi"）
- `cancel_flag`: `Arc<AtomicBool>` - 守护进程侧取消标志，由 `ChatInterrupt` 设置，在每次迭代入口及工具执行间检查
- `generation`: `u64` - 启动时从 `ConversationManager` 捕获的 per-thread 单调 generation token；`is_superseded(cm)` 在每个磁盘写入点与客户端发送点检查，若 token 已过期则静默 bail（中断 + 新消息竞态时旧 loop 不再覆盖新 loop 的 tool_use_id）

### `SessionManager`
会话管理器，负责管理所有活跃会话，包含：
- `base_dir`: `PathBuf` - 会话数据存储的基础目录
- `sessions`: `RwLock<HashMap<String, Arc<Session>>>` - 活跃会话映射表（使用 `RwLock` 替代 `Mutex`，允许多个读取者并行访问，解决锁争用问题）
- `context_config`: `ContextConfig` - 上下文构建配置
- `completion_writer`: `mpsc::Sender<CompletionRecord>` - 补全记录写入通道
- `session_writer`: `mpsc::Sender<SessionUpdateRecord>` - 会话更新记录写入通道
- `history_frozen_until`: `RwLock<Option<u64>>` - 弹性窗口的历史冻结截止点
- `last_completion_context`: `RwLock<String>` - 上一次补全上下文缓存（用于KV cache预热检测）
- `sample_writer`: `mpsc::Sender<CompletionSample>` - 补全采样写入通道
- `last_sample_time`: `Mutex<Option<Instant>>` - 上一次采样时间（全局速率限制）

### `Session`（内部结构）
活跃会话的内部表示，包含：
- `dir`: `PathBuf` - 会话数据存储目录（创建后不可变）
- `meta`: `RwLock<SessionMeta>` - 会话元数据（ID、父会话ID、属性等）
- `commands`: `RwLock<Vec<CommandRecord>>` - 命令记录列表
- `stream_writer`: `Mutex<StreamWriterState>` - 流数据写入器状态
- `last_update`: `Mutex<Option<u64>>` - 上一次 SessionUpdate 的时间戳
- `pending_sample`: `Mutex<Option<PendingSample>>` - 待写入的补全采样
- `current_conn`: `Mutex<Option<u64>>` - 客户端通过 SessionStart 认领该会话时持有的 `conn_id`；`end_session` 后或从磁盘重载尚未重连时为 `None`。`evict_inactive` 跳过 `current_conn` 为 `Some` 的会话，避免驱逐仍有活跃连接的会话（#645）
- `disconnect_pending_since`: `Mutex<Option<Instant>>` - 绑定连接未先发 SessionEnd 就断开时设置；`disconnect_sweep` 任务在其存续超过宽限期后结束该会话，重新注册时清除

### `PluginManager`
元数据驱动的插件管理器，从 `~/.omnish/plugins/` 下各子目录的 `tool.json` 文件加载工具定义，包含：
- `plugins_dir`: `PathBuf` - 插件根目录路径
- `plugins`: `RwLock<Vec<PluginInfo>>` - 已加载的插件信息列表（RwLock 支持运行时热重载）
- `tool_index`: `RwLock<HashMap<String, (usize, usize)>>` - 工具名 → (plugin_index, tool_index) 的快速查找表
- `prompt_cache`: `RwLock<PromptCache>` - 缓存的工具描述覆盖（来自 `tool.override.json`）

**主要特点:**
- **tool.json 驱动**：每个插件子目录必须包含 `tool.json`，定义 `plugin_type`（`"client_tool"` 或 `"daemon_tool"`）和工具列表
- **插件类型分类**（`PluginType` 枚举）：
  - `DaemonTool` - 工具在守护进程内执行（如 `omnish_list_history`、`omnish_get_output`）
  - `ClientTool` - 工具转发到客户端执行（如 `bash`、`read`、`edit`、`write`、`glob`、`grep` 等），客户端启动 `omnish-plugin` 子进程执行
- **工具定义聚合**：通过 `all_tools()` 收集所有插件的工具定义，应用 `tool.override.json` 覆盖后返回
- **状态模板插值**：每个工具可定义 `status_template`（如 `"执行: {command}"`），`tool_status_text()` 将 `{field}` 替换为实际输入参数
- **沙箱标记**：所有工具强制启用沙箱（`sandboxed` 字段已不再允许 opt-out），Landlock 沙箱对所有工具均有效
- **tool.override.json 覆盖**：用户可在插件目录下放置 `tool.override.json` 来替换（`description`）或追加（`append`）工具描述
- **inotify 热重载**：Linux 上通过 inotify 监视 `tool.override.json` 文件变更，自动调用 `reload_overrides()` 更新；非 Linux 平台每 5 秒轮询
- **目录事件自动激活/卸载（#593）**：`FileWatcher` 在 `plugins_dir` 上同时监听 `IN_CREATE`/`IN_DELETE`/`IN_MOVED_FROM`，新增 `PluginManager::rescan()` 调和 on-disk 子目录与内存插件列表，按需添加或移除 `ToolRegistry` 条目；`reload_plugins` 折入 `rescan` 后 daemon.toml 路径与文件系统路径汇聚到单一调和例程，消除两个 watcher 任务间的顺序依赖；`rescan` 在 `read_dir` 失败时早退避免瞬时不可读时大规模卸载已加载插件；为处理 `mkdir 然后 cp` 的两步模式（inotify on plugins_dir 非递归），rescan 为每个插件子目录额外注册 watch
- **内嵌资源自动安装**：守护进程启动时将编译期内嵌的 `tool.json` 写入 `~/.omnish/plugins/builtin/`（每次启动覆盖），`tool.override.json.example` 仅在不存在时写入
- **按需自动安装捆绑插件**：`auto_install_bundled_plugins()` 检测 `daemon.toml` 中 `[tools.<name>]` 配置是否包含 `api_key` 字段，若有则自动将对应捆绑插件（如 `web_search`）写入 `~/.omnish/plugins/` 目录
- **web_fetch 内置插件**：新安装配置默认 `provider = "deepseek"` 使用 DeepSeek Fetch API，也支持 `provider = "jina"` 使用 Jina Reader；始终自动安装。包含可执行脚本 `web_fetch`、外部格式化器 `web_fetch_formatter`，通过 `needs_summarization` 标志触发 LLM 摘要化
- **ToolRegistry 集成**：`register_all()` 方法将所有已加载插件的工具元数据（display_name、formatter 名称、status_template、plugin_type、plugin_name）批量注册到 `ToolRegistry` 中，供智能体循环统一查询
- **多行描述支持**：`tool.json` 和 `tool.override.json` 中的 `description` 字段可以是字符串或字符串数组（以 `\n` 拼接）
- **config_params 声明**：`tool.json` 可声明 `config_params` 数组（每个含 `name`、`label`、`kind`），声明可配置参数供 `/config` 菜单生成。插件的 `config_params` 在 `PluginConfigMeta` 中暴露给配置系统
- **热重载**：`reload_plugins(new_config, registry)` 方法处理插件的动态启用/禁用。ConfigWatcher 订阅 `ConfigSection::Plugins`，配置变更时触发重载。禁用插件时清除其工具并调用 `registry.unregister_by_plugin()`；启用时重新读取 `tool.json` 并注册工具
- **enabled 标志**：每个非 builtin 插件可通过 `[plugins.<name>] enabled = false` 禁用，禁用时工具列表清空

### `PluginInfo`（内部结构）
单个插件的加载信息：
- `dir_name`: `String` - 插件子目录名（如 `builtin`）
- `plugin_type`: `PluginType` - 插件类型
- `tools`: `Vec<ToolEntry>` - 工具条目列表
- `formatter_binary`: `Option<String>` - 外部格式化器二进制路径
- `config_params`: `Vec<ConfigParam>` - 声明的可配置参数列表

### `ToolEntry`（内部结构）
单个工具的定义和元数据：
- `def`: `ToolDef` - 工具定义（名称、描述、JSON Schema）
- `display_name`: `String` - 工具显示名称（可在 `tool.json` 中指定，默认等于工具名）
- `status_template`: `String` - 状态文本模板
- `formatter`: `String` - 格式化器名称（如 `"read"`、`"edit"`、`"default"`）
- `formatter_binary`: `Option<String>` - 外部格式化器二进制路径（来自 `tool.json` 的 `formatter_binary` 字段）
- `sandboxed`: `bool` - 是否启用沙箱
- `summarization_prompt`: `Option<String>` - LLM 摘要化提示词模板（设置后工具结果可通过 LLM 进行后处理摘要）
- `result_images`: `bool` - 工具结果可能携带一张图片（`tool.json` 中 `"result_images": true`，默认 false，#690）。只有声明了的工具，其结果才会被解析为图片

### `ToolRegistry`
统一工具元数据注册表（定义在 `crates/omnish-daemon/src/tool_registry.rs`），在守护进程启动时由 `PluginManager::register_all()` 和 `CommandQueryTool::register()` 填充，此后以 `Arc` 共享只读使用。所有字段均使用 `RwLock` 以支持运行时插件热重载。

**核心字段：**
- `tools`: `HashMap<String, ToolMeta>` - 工具名 → 元数据（display_name、formatter、status_template、custom_status、plugin_type、plugin_name）
- `defs`: `HashMap<String, ToolDef>` - 工具名 → 工具定义（供智能体循环传递给 LLM）
- `descriptions`: `RwLock<HashMap<String, String>>` - 运行时描述覆盖（热重载时更新）
- `override_params`: `RwLock<HashMap<String, HashMap<String, Value>>>` - 运行时参数覆盖

**主要方法：**
- `register(meta)` / `register_def(def)` - 启动时注册工具元数据和定义
- `unregister_by_plugin(plugin_name)` - 移除指定插件的所有工具和定义（热重载禁用插件时使用）
- `display_name(tool_name)` - 返回工具显示名，未注册时回退到工具名
- `formatter_name(tool_name)` - 返回格式化器名称，未注册时回退 `"default"`
- `status_text(tool_name, input)` - 若设置了 `custom_status` 则调用之，否则使用 `status_template` 插值
- `plugin_type(tool_name)` / `plugin_name(tool_name)` - 查询插件类型和插件目录名
- `all_defs()` - 返回所有工具定义（应用运行时描述覆盖后）
- `update_overrides(descriptions, override_params)` - 热重载时原子更新运行时覆盖
- `summarization_prompt(tool_name)` - 返回工具的 LLM 摘要化提示词模板
- `result_images(tool_name)` - 工具是否声明了 `result_images`

**ToolMeta 结构：**
- `name`: `String` - 工具名
- `display_name`: `String` - 工具显示名
- `formatter`: `String` - 格式化器名称
- `status_template`: `String` - 状态文本模板
- `custom_status`: `Option<CustomStatusFn>` - 自定义状态文本函数（`Arc<dyn Fn(&str, &Value) -> String>`）
- `plugin_type`: `Option<PluginType>` - 插件类型（DaemonTool / ClientTool）
- `plugin_name`: `Option<String>` - 所属插件目录名
- `summarization_prompt`: `Option<String>` - LLM 摘要化提示词模板

### `ConversationManager`
多轮聊天对话管理器，负责线程的创建、存储、加载和删除，包含：
- `threads_dir`: `PathBuf` - 线程文件存储目录（`~/.omnish/threads/`）
- `threads`: `Mutex<HashMap<String, Vec<serde_json::Value>>>` - 内存中的线程缓存（thread_id → 原始JSON消息列表）

**主要特点:**
- 每个线程以 UUID 命名，存储为 JSONL 文件（每行一个原始 JSON 消息）
- **原始JSON存储格式**：存储完整的 LLM API 消息格式，包括 tool_use、tool_result 等复杂内容块，更灵活，便于未来扩展
- 启动时从磁盘加载所有线程到内存，后续读取直接走内存缓存
- **启动时孤立 tool_use 消毒**：`sanitize_orphaned_tool_use()` 在启动加载时扫描所有线程，检测缺少匹配 `tool_result` 的 `tool_use` 块（因中断或崩溃导致），自动注入合成错误 `tool_result`（内容为 "tool execution was interrupted"），防止后续 API 调用因孤立 tool_use 被拒绝。运行时不执行消毒（尾部孤立 tool_use 表示工具正在执行中）
- 写入时双写：同步更新内存缓存 + append 到磁盘 JSONL 文件
- **不持久化 `<system-reminder>` 标签**：system-reminder 已移至系统提示词中，用户消息以纯查询文本存储
- 支持按文件修改时间排序列出所有对话
- 支持按索引（0-based）选取线程
- 支持软删除线程（tombstone，保留磁盘文件以便恢复与检索，见 `delete_thread()` / `restore_thread()` / `purge_thread()`）
- **工具使用感知**：能够区分用户输入消息和工具结果消息（content 为字符串 vs 数组）
- **全量对话历史**：`get_all_exchanges()` 提取线程中所有用户-助手交换对，用于 `/resume` 显示完整历史
- **线程元数据**（`ThreadMeta`）：每个线程有对应的 `.meta.json` sidecar 文件，包含：
  - `host`: 会话主机名
  - `cwd`: 会话工作目录
  - `summary`: LLM 生成的线程摘要（由 `thread_summary` 任务生成）；`/resume` 时在对话选择界面中显示摘要
  - `summary_rounds`: 生成摘要时的对话轮次数
  - `summary_at`: `Option<u64>` - 生成摘要的时间（epoch ms），用于定期刷新；旧摘要没有此字段（#700）
  - `title_word`: `Option<String>` - 由 `summary` 二次 LLM 调用（`TITLE_WORD_PROMPT`）压缩得到的单个小写英文单词，通过 `ChatReady.thread_title_word` 推送给客户端用作聊天模式 tmux 窗口标签。`summary` 变化时该字段被失效并在下次 `thread_summary` tick 重新生成
  - `model`: 线程级别的模型覆盖（per-thread model override）
  - `system_reminder`: `Option<String>` - 当前 system-reminder 内容（用于变更检测，判断是否需要更新系统提示词）
  - `usage_last`: `Option<ThreadUsage>` - 最近一次 LLM API 调用的 token 用量（用于 `/thread stats` 的 context 列）
  - `usage_total`: `Option<ThreadUsage>` - 当前模型的累计 token 用量（切换模型时重置）
  - `last_model`: `Option<String>` - 产生 `usage_last`/`usage_total` 的模型名称（用于检测模型切换）
  - `summary_failed_at` / `summary_failed_rounds`: `Option<u64>` / `Option<u32>` - `thread_summary` 在所有候选模型上都失败的时间（epoch ms）与当时的轮次数，用于失败回避；成功后清空（#698）
  - `sandbox_disabled`: `bool`（`#[serde(default)]`）- 线程级沙箱覆盖。为 `true` 时 `ChatToolCall.sandboxed` 强制置 `false`，对应 `/thread sandbox on|off` 命令。通过 `set_sandbox_disabled()` 修改并持久化；`ChatReady.sandbox_disabled` 同步回客户端以支持 resume 路径显示警告
  - `title_override`: `Option<String>` - 用户通过 `/thread rename <name>` 设置的标题覆盖（优先级高于 `title_word`），`effective_title_label()` 返回有效标签；空参数清除恢复自动命名
  - `pending_event`: `Option<String>` - 带外状态变化排队的一次性 `<event>` 标记，在下一条用户消息前拼接后清除，使 LLM 得知变化。`ThreadMeta::queue_event()` 将新标记换行追加到已有标记之后，并先删除与 `event` 完全相同的旧行，使重复切换保持有界且最新状态始终在末尾（sandbox off -> on -> off 得到 `on\noff`）：sandbox 切换（#659）与 resume 时主机切换（#679）共用；`handle_chat_message` 通过 `meta.pending_event.take()` 消费
- **线程用量结构体**（`ThreadUsage`）：存储 token 用量的四维度计数：
  - `input_tokens`: 输入 token 数
  - `output_tokens`: 输出 token 数
  - `cache_read_input_tokens`: 缓存读取的输入 token 数
  - `cache_creation_input_tokens`: 缓存创建的输入 token 数
- **元数据延迟写入**：`ChatStart` 时把会话当前的 host/cwd 存入 `ThreadClaim.pending_meta`（专用结构 `PendingMeta { host, cwd }`，故意收窄以免新增字段被静默丢弃），**不立即写入磁盘**；推迟到第一条 `ChatMessage` 的 `touch_thread` 才落盘。这样可以防止用户取消 `/resume` 选择（即中断 ChatStart 流程）时错误覆盖线程已有的 host/cwd 记录。flush 时用会话**实时** host/cwd（`session_mgr` probe）优先、resume 快照兜底，既避免覆盖 CdToOld 后的真实 cwd（#672），也让 host 切换检测与实际写入值使用同一来源（#679）；probe/snapshot 的空 host 会被过滤，两者都不可用时保留线程原 host，绝不写入 `Some("")`
- **主机切换 `<event>`（#679）**：`touch_thread` 落盘前比较线程原 host 与新 host（都 trim 且非空），不同则 `queue_event` 排入 `<event>host changed from X to Y</event>`，下一条用户消息时由 `handle_chat_message` 告知 LLM 环境已换机
- **线程恢复 UX 增强**：
  - **host/cwd 不匹配提示**：恢复对话时若检测到当前主机或工作目录与线程记录不符，向用户提问是否继续（而非静默继续）
  - **锁感知选择器**：`/resume` 选择界面中，已被其他会话锁定的线程会显示锁定信息，用户仍可选择但会收到提示
  - **摘要展示**：对话选择界面显示每个线程的 `ThreadMeta.summary`（若已生成）
- **`update_meta(tid, |m| ...)` 原子读改写（#587）**：避免 `thread_summary` 任务在 ~1s 异步 LLM 调用期间加载的 ThreadMeta 副本被覆盖时清掉并发写入（如 `/thread sandbox off` 同时修改 `sandbox_disabled`）；helper 在持有 meta 锁的临界区内重新从磁盘加载、应用闭包补丁、写回。`set_sandbox_disabled` / `set_title_override` / `thread_summary` 都通过此 helper，仅修改自身字段而不覆盖并发字段
- **per-thread generation token**：`ConversationManager` 维护一个 `Mutex<HashMap<thread_id, u64>>`，每次 `handle_chat_message` 入口自增；`AgentLoopState` 在启动时捕获当前值。`is_superseded(cm)` 在每次磁盘写入与客户端发送点检查，若 token 已过期则静默返回，避免中断+新消息引发并发 agent loop 时旧 loop 注入与新 loop 的合成 tool_result 重复的 tool_use_id
- **`merge_user_query_into_tail`**：当新 `ChatMessage` 到达且尾部为 user-role 时，将 query 合并到同一条 user 消息（支持 tool_result-only / tool_result+marker+text / 纯 text 三种尾部形状），避免两条连续 user 角色违反 Anthropic 契约；`merge_interrupt_markers` 启动时 sweep 历史文件统一格式
- **conversations 子命令 token**：`conversations` 协议命令支持 `all` / `current_host` / 数字 limit 组合 token；`current_host` 时按线程 `host` 字段过滤，由 `/resume` 默认调用
- **主机名归一化比较（#683）**：macOS `gethostname()` 会在 `X` 与 `X.local` 之间跳变（取决于 mDNS / `scutil HostName` 状态），网络断开重连正是触发跳变的时机；重连时 `rebind_existing` 会用新探测值整体替换会话 attrs，若 `current_host` 过滤做精确字符串比较，就会一条对话都匹配不上，`/resume` 返回 "No conversations yet"（客户端显示为"无可用对话"）。因此所有主机名比较统一走 `omnish_common::host::hosts_match()`（去掉 `.local` 后缀 + 忽略 ASCII 大小写）：`format_conversations_json()` 的 `current_host` 过滤、`host_change_event()` 的切换检测、以及客户端 `check_resume_mismatch()` 都使用同一实现，避免同一台机器被当成两台

### `EventDetector`
事件检测器，用于检测自动触发条件，包含：
- `config`: `AutoTriggerConfig` - 自动触发配置

### `DetectedEvent`
检测到的事件枚举：
- `PatternMatch(String)` - 模式匹配事件（匹配的字符串）
- `NonZeroExit(i32)` - 非零退出码事件（退出码）

### `FileStreamReader`
文件流读取器，实现`StreamReader` trait，用于读取单个会话的流数据。

### `MultiSessionReader`
多会话流读取器，实现`StreamReader` trait，用于跨多个会话读取流数据。

### `FileWatcher`
共享文件监视模块（定义在 `crates/omnish-daemon/src/file_watcher.rs`），为 `ConfigWatcher` 和 `PluginManager` 提供统一的文件变更通知基础设施。

**架构：**
- Linux：使用单个 `inotify` 实例监视所有注册路径。对于文件路径，监视其**父目录**（使用 `IN_CLOSE_WRITE | IN_MOVED_TO` 事件，不含 `IN_CREATE` 以避免编辑器写入临时文件时的虚假重载），以兼容编辑器的 save-and-rename 模式（vim、`sed -i` 等）
- 非 Linux：每 5 秒轮询检查文件修改时间
- `watch(path)` 返回 `tokio::sync::watch::Receiver<()>`，文件变更时触发通知
- 同一 `FileWatcher` 实例可被多个模块共享（`Arc` 包装），避免重复创建 inotify 描述符

### `ConfigWatcher`
配置文件热重载模块（定义在 `crates/omnish-daemon/src/config_watcher.rs`），监视 `daemon.toml` 变更并通过**分节点发布/订阅**机制通知各模块。

**核心结构：**
- `config_path`: `PathBuf` - 监视的配置文件路径
- `current`: `RwLock<DaemonConfig>` - 当前配置副本
- `senders`: `HashMap<ConfigSection, watch::Sender<Arc<DaemonConfig>>>` - 各节点的通知发送方

**`ConfigSection` 枚举：**`Tools`、`Sandbox`、`Context`、`Llm`、`Tasks`、`Plugins`

**`WATCHED_SECTIONS` 常量：**`[Sandbox, Llm, Plugins, Tasks]`

**工作流程：**
1. `ConfigWatcher::new()` 注册 `FileWatcher` 监视，内部 spawn 一个 reload 任务
2. 文件变更时调用 `reload()`：文件读取和 TOML 解析在锁外完成，再短暂获取写锁对比各节点差异
3. `reload()` 遍历 `WATCHED_SECTIONS`，通过 match 分支检测各节点差异，仅发生变更的节点才向订阅者发送通知
4. Sandbox 节点差异检测：对比 sandbox 配置
5. Llm 节点差异检测：对比 `current.llm != new_config.llm || current.proxy != new_config.proxy || current.no_proxy != new_config.no_proxy`
6. Plugins 节点差异检测：对比 `current.plugins != new_config.plugins`
7. Tasks 节点差异检测：对比 `current.tasks != new_config.tasks`
8. 各模块通过 `subscribe(section)` 获取 `watch::Receiver`，在自身 spawn 的任务中等待变更并更新本地状态

**`ConfigSection::from_toml_key()`**（测试辅助函数）：将 TOML 键名映射到 `ConfigSection` 枚举，用于 `test_all_schema_paths_covered_by_config_watcher` 守护测试验证所有 schema 路径都已被 `WATCHED_SECTIONS` 覆盖。

**SandboxRules 热重载集成：**
- `server.rs` 中 `SandboxRules`（`HashMap<String, Vec<PermitRule>>`）存储在 `Arc<RwLock<...>>` 中
- `ConfigWatcher::subscribe(ConfigSection::Sandbox)` 的接收端在后台任务中监听，收到变更后调用 `sandbox_rules::compile_config()` 重新编译规则并原子替换

**LLM 后端热重载集成：**
- `main.rs` 中 spawn 后台任务订阅 `ConfigSection::Llm`
- 收到变更后重建 `MultiBackend`，成功时原子替换 `SharedLlmBackend` 中的值
- 重建失败时保留当前后端并记录 warning 日志，不影响服务

**PluginManager 热重载集成：**
- `main.rs` 中 spawn 后台任务订阅 `ConfigSection::Plugins`
- 收到变更后调用 `PluginManager::reload_plugins(new_config.plugins, &tool_registry)` 处理插件的启用/禁用切换
- 禁用插件时清除工具并调用 `ToolRegistry::unregister_by_plugin()`；启用时重新读取 `tool.json` 并注册

**TaskManager 热重载（#707）**

- `daemon.toml` 和 `tasks/*.toml` 各自触发 `reload_builtins` 和 `reload_agent_files`。监听事件只负责唤醒，拿到 TaskManager 锁后才读取配置。两种来源独立更新。
- `ReconcileReport` 按任务记录新增、更新、移除和失败。无效文件仍占用任务名，目录扫描失败时保留原有调度。修复文件即可再次触发更新。只有成功扫描确认文件消失或显式禁用才撤销该任务。
- 外部编辑失败时保留磁盘上的编辑内容，日志记录错误。上一次有效调度只保存在内存中，重启不会恢复无效文件对应的旧 Job。

### `UpdateCache`（`crates/omnish-daemon/src/update_cache.rs`）
更新包缓存管理器，管理 `~/.omnish/updates/{os}-{arch}/` 目录下的平台安装包，为客户端版本检查和包分发提供支持。

**核心字段：**
- `cache_dir`: `PathBuf` - 缓存根目录（`~/.omnish/updates/`）
- `latest_versions`: `Mutex<HashMap<(String, String), String>>` - 每个平台的最新缓存版本号（由 `scan_updates()` 刷新）
- `known_platforms`: `Mutex<HashSet<(String, String)>>` - 已知的客户端平台集合（由 `UpdateCheck` 消息和部署缺包时的远端探测结果填充）
- `transfer_locks`: `Mutex<HashMap<String, Instant>>` - 每主机传输锁（同一主机 5 分钟冷却期，防止重复下载）
- `startup_time`: `Instant` - 缓存创建时间（守护进程启动时间）

**主要方法：**
- `new(omnish_dir)` - 初始化缓存，立即执行一次 `scan_updates()`。启动时将本机 hostname 写入 `transfer_locks`，使本地客户端在冷却期内不会触发下载
- `past_startup_grace()` - 判断启动宽限期（60 秒）是否已过。宽限期内对 `UpdateCheck` 请求返回"无更新"，给守护进程自身更新周期留出时间
- `check_update(os, arch, current_version)` - 使用缓存的扫描结果检查是否有更新版本
- `check_update_with_checksum(os, arch, current_version)` - 检查更新并返回 `(version, checksum)`。优先匹配守护进程自身版本的包，回退到最高版本
- `cached_package(os, arch)` - 查找某平台的缓存包，多版本时返回最高 semver 版本
- `register_platform(os, arch)` - 记录客户端平台（供自动更新任务下载时使用）
- `scan_updates()` - 扫描 `updates/` 目录刷新每平台最新版本。守护进程启动后每 60 秒定期执行
- `cache_package(os, arch, version, source)` - 将包文件复制到缓存目录，保留最近 N 个版本
- `fetch_for_deploy(os, arch, source, proxy)` - 客户端首次部署缺包时按需获取对应平台的安装包。GitHub 和本地目录共用自动更新的缓存，先写入独立临时文件，校验 gzip 后原子替换
- `download_from_local_dir(source_dir, os, arch)` - 从本地目录扫描最高版本包并复制到缓存
- `download_from_github(api_url, platforms, client)` - 从 GitHub Releases API 下载多平台包到缓存。解析 `tag_name` 提取版本号，匹配 `omnish-{version}-{os}-{arch}.tar.gz` 格式的 asset
- `try_acquire_transfer(hostname)` - 尝试获取主机传输锁（5 分钟冷却期），返回是否可以继续

**版本比较：**
- 使用 `omnish_common::update::compare_versions()` 进行 semver 比较，支持 `git describe` 格式（如 `0.8.4-71-gdf067f6`）
- 版本号规范化：`normalize_version()` 将 `0.8.4-71-gdf067f6` 转换为 `0.8.4.71`（去掉 git hash 后缀）

### `PluginBundler`（`crates/omnish-daemon/src/plugin_bundle.rs`）
插件包打包器，对 `~/.omnish/plugins/` 调用 `omnish_common::plugin_bundle::build_bundle` 生成 tarball，供客户端镜像同步消费。守护进程内为带缓存的状态封装层（实际打包逻辑在 omnish-common，daemon 与客户端共享）。

**核心字段：**
- `plugins_dir`: `PathBuf` - 待打包目录
- `current`: `RwLock<Option<Bundle>>` - 最新一次打包结果缓存
- `rebuild_lock`: `Mutex<()>` - 序列化 `rebuild()` 调用，避免并行打包
- `last_rebuild_ms`: `AtomicU64` - 上次 rebuild 时间戳，500ms 合并窗口去重 bursty 调用

**主要方法：**
- `rebuild()` - 异步 rebuild 单一入口（被 `PluginBundleTask`、startup、`PluginSyncCheck` handler 共同调用）；持有 `rebuild_lock` 后若 `last_rebuild_ms` 不到 500ms 则直接返回缓存
- `snapshot()` - 读取当前缓存的 Bundle
- `checksum()` - 返回当前 SHA-256（缺失时返回空串）

**设计目的：**
- 单一 rebuild 入口避免 scheduled task 与 handler 并发互相覆盖
- 500ms 合并窗口合并 bursty 客户端 poll，避免重复打包
- 客户端 checksum 与 daemon 缓存不一致时，`PluginSyncCheck` handler 在回答前先 rebuild，消除 5 分钟陈旧缓存导致客户端镜像下载倒退本地编辑的竞态（#588 hardening）

### `ClientsHistory`（`crates/omnish-daemon/src/clients_history.rs`）
持久化的客户端连接历史，使 `config -> general -> clients` deploy 菜单在守护进程重启或主机被驱逐后仍能显示曾连接过的目标。

**核心字段：**
- `path`: `PathBuf` - 持久化文件路径（`$omnish_dir/clients.json`）
- `entries`: `RwLock<HashMap<(String, String), ClientHistoryEntry>>` - 按 `(deploy_addr, hostname)` 键控；每条记录 `first_seen` / `last_seen`

**主要方法：**
- `load_existing(path)` - 启动加载并执行 90 天剪枝（删除超过 90 天未见的条目），原子写回
- `touch(deploy_addr, hostname)` - 每次 `SessionManager::register()` 调用，更新 `last_seen` 或插入新条目
- `forget_addr(deploy_addr)` - 根据 deploy_addr 删除所有同地址条目（per-host Forget button 触发，路径仅编码 deploy_addr 实现一键忘记）
- `prune_older_than(days)` - 剪枝 N 天前 last_seen 的条目

**list_clients 集成：**
- `SessionManager::list_clients()` 以 `ClientsHistory` 持久条目为真值源，覆盖以内存中非 ended 会话的 `is_active=true` 标志
- 守护进程重启或会话目录 48h 清理不再清空 deploy 菜单

### `SandboxRules`（`crates/omnish-daemon/src/sandbox_rules.rs`）
沙箱许可规则模块，支持为特定工具配置**白名单规则**，允许特定命令参数绕过 Landlock 沙箱限制。

**规则格式：**`<param_field> <operator> <value>`

**支持的操作符：**
- `starts_with` - 字段值以 value 开头
- `contains` - 字段值包含 value
- `equals` - 字段值等于 value
- `matches` - 字段值匹配正则表达式 value

**示例配置（`daemon.toml`）：**
```toml
[sandbox.plugins.bash]
permit_rules = [
  "command starts_with glab",
  "command contains docker",
]
```

**工作原理：**
- `compile_config()` 在守护进程启动和配置热重载时解析并预编译所有规则（正则表达式提前编译为 `Regex` 对象）
- `check_bypass(rules, input)` 对工具调用输入进行 OR 逻辑匹配，命中任一规则则返回该规则字符串（供日志记录），未命中返回 `None`
- 命中白名单规则的工具调用将不应用 Landlock 沙箱（由 `ChatToolCall` 消息的 `sandboxed` 字段控制）

## 插件系统

### 架构概述

插件系统采用 **元数据 + 子进程** 的分离架构：
- **守护进程（PluginManager）**：只负责加载 `tool.json` 定义、管理工具元数据、路由工具调用
- **执行层**：
  - `DaemonTool`（如 `command_query`）直接在守护进程内执行
  - `ClientTool`（如 `bash`、`read`、`edit`、`grep`、`glob`、`write`）由客户端启动 `omnish-plugin` 子进程执行

### 内置工具（builtin 插件）

内置工具定义在 `crates/omnish-plugin/assets/tool.json` 中，编译期内嵌到二进制文件，启动时写入 `~/.omnish/plugins/builtin/tool.json`。所有内置工具的 `plugin_type` 为 `"client_tool"`，由客户端侧的 `omnish-plugin` 可执行文件执行。

#### bash 工具
执行 shell 命令，支持可选超时（默认 120 秒，最大 600 秒）。
- 输入参数：`command`（必需）、`description`、`shell`、`cwd`、`timeout`
- 沙箱：启用（Landlock 限制写入范围）
- 输出截断：超过 30000 字符时截断

#### read 工具
读取文件内容，返回带行号的文本。
- 输入参数：`file_path`（必需，绝对路径）、`offset`（起始行号）、`limit`（行数，默认 2000）
- 超长行自动截断（2000 字符）
- 沙箱：启用

#### read_image 工具（#690）
查看图片文件，让模型真正"看到"图片内容。
- 输入参数：`file_path`（必需，绝对路径）
- 按文件头魔数识别 png / jpeg / gif / webp，其他文件返回错误并提示改用 `read`；超过 50 MB 的文件直接拒绝
- 尺寸处理：长边 ≤ 1568px 且文件 ≤ 3.75MB（base64 后 ≤ 5MB）时原样发送；否则用 `image` 库解码（只启用这 4 种格式，设置解码内存上限）并缩放到长边 1568px；原图是 PNG（多为截图，无损编码让文字保持清晰，压缩率也常优于 JPEG）或有透明通道时编码为 PNG，否则（或 PNG 仍超限）编码为 JPEG 并按 85/70/55/40 逐级降低质量；动图 GIF 取第一帧
- 输出：按 `omnish_common::tool_image` 的标记格式返回图片和说明行，例如 `Image: /tmp/shot.png (1568x980, resized from 3136x1960, jpeg, 412 KB)`
- `tool.json` 中声明 `"result_images": true`；`read` 的描述里加了一句"图片文件请用 read_image"
- 沙箱：启用

#### edit 工具
精确字符串替换编辑文件。
- 输入参数：`file_path`（必需）、`old_string`（必需）、`new_string`（必需）、`replace_all`
- `old_string` 必须在文件中唯一匹配（除非 `replace_all`）
- 沙箱：启用

#### write 工具
创建或覆盖写入文件。
- 输入参数：`file_path`（必需）、`content`（必需）
- 沙箱：启用

#### glob 工具
快速文件模式匹配，按修改时间排序返回。
- 输入参数：`pattern`（必需，如 `"**/*.rs"`）、`path`
- 沙箱：启用

#### grep 工具
基于 ripgrep 的内容搜索（原生 Rust 实现，不依赖外部 `rg` 命令）。
- 输入参数：`pattern`（必需，正则表达式）、`path`、`glob`、`type`、`output_mode`、`multiline`、`-i`、`-n`、`-A`、`-B`、`-C`/`context`、`head_limit`、`offset`
- 三种输出模式：`files_with_matches`（默认）、`content`、`count`
- 支持多行匹配（`multiline: true`）
- 沙箱：启用

### CommandQueryTool

守护进程内置的 `DaemonTool`，用于查询命令历史和获取完整命令输出，定义在 `crates/omnish-daemon/src/tools/command_query.rs`。

**工具定义（拆分为两个独立工具）:**

- **`omnish_list_history`**
  - 功能：列出最近 N 条命令（默认 20），包含序号、命令行、退出码、相对时间
  - 输入参数：`count`（可选，整数）；`grep`（可选，字符串，#609）按子串过滤命令行后再取最近 N 条
  - 说明：最近 5 条命令已包含在 `<system-reminder>` 中，只有需要更多历史时才调用此工具

- **`omnish_get_output`**
  - 功能：获取指定序号命令的完整输出（自动跳过回显行，限制 500 行 / 50KB）
  - 输入参数：`seq`（必需，整数，从 `omnish_list_history` 或 `<system-reminder>` 获取）

**实现细节:**
- 构造时传入所有会话的 `commands` 和 `stream_reader`
- 输出自动截断并显示总行数，防止响应过大
- 提供 `build_system_reminder()` 生成 `<system-reminder>` 标签内容
- 提供 `status_text()` 生成中文状态文本（`omnish_list_history` → "查询命令历史..."，`omnish_get_output` → "获取命令输出 [seq]..."）

### 外部插件

外部插件放置在 `~/.omnish/plugins/<name>/` 目录下，包含 `tool.json` 文件。工具执行由客户端启动的 `omnish-plugin` 子进程处理。

**Landlock 沙箱（Linux）：**
- 沙箱通过 `omnish_plugin::apply_sandbox()` 在 `pre_exec`（fork 后、exec 前）应用
- 读取权限：全文件系统
- 写入权限：仅限 `data_dir`、`/tmp`、`/dev/null`、以及可选的当前工作目录
- 所有工具均应用沙箱（无 opt-out），非 Linux 平台为 no-op

### PROMPT.md 支持

插件目录下可放置 `PROMPT.md` 文件，提供额外的系统提示词片段，由 `PromptManager` 加载合并到聊天系统提示词中。

### tool.json 文件格式

```json
{
  "plugin_type": "client_tool",
  "formatter_binary": "/path/to/my_formatter",
  "tools": [
    {
      "name": "bash",
      "display_name": "Bash",
      "description": "Run commands",
      "description": ["Line 1", "Line 2"],
      "input_schema": { "type": "object", "properties": {...}, "required": [...] },
      "status_template": "执行: {command}",
      "formatter": "default",
      "sandboxed": true
    }
  ]
}
```

### tool.override.json 文件格式

```json
{
  "tools": {
    "bash": {
      "description": "替换整个描述"
    },
    "read": {
      "append": "追加到原始描述末尾"
    }
  }
}
```

`description` 优先于 `append`；两者均支持字符串或字符串数组。

## 工具格式化模块

### FormatterManager（`crates/omnish-daemon/src/formatter_mgr.rs`）

`FormatterManager` 替代了旧的 `formatter.rs` 静态查找模式，提供统一的格式化器注册表，支持内置格式化器和外部格式化器子进程。

格式化器接口和内置实现定义在 `crates/omnish-plugin/src/formatter.rs`（供 omnish-plugin 和 omnish-daemon 共用）。

#### 核心结构

**`FormatInput`**（定义在 `omnish-plugin`）：
- `tool_name`: `String` - 工具名称
- `params`: `serde_json::Value` - 工具输入参数
- `output`: `String` - 工具执行输出（格式化器仅在工具完成后调用）
- `is_error`: `bool` - 是否为错误结果

**`FormatOutput`**（定义在 `omnish-plugin`）：
- `result_compact`: `Vec<String>` - 精简结果（适合折叠显示）
- `result_full`: `Vec<String>` - 完整结果（适合展开显示）

**`ToolFormatter` trait**（定义在 `omnish-plugin`）：
```rust
pub trait ToolFormatter: Send + Sync {
    fn format(&self, input: &FormatInput) -> FormatOutput;
}
```

**`FormatterManager`** - 格式化器注册表：
- `builtins`: `HashMap<String, Box<dyn ToolFormatter>>` - 内置格式化器（`"default"`、`"read"`、`"edit"`/`"write"`）
- `externals`: `HashMap<String, ExternalFormatter>` - 外部格式化器（每个为一个长驻子进程）

#### 内置格式化器

**`DefaultFormatter`**（`"default"`，适用于 bash、grep、glob 等）：
- `result_compact`：输出前 5 行（超出时追加 `"(+N more lines)"` 提示）
- `result_full`：超过 50 行时截断为头 20 行 + 尾 20 行（中间插入 `"... (N lines omitted) ..."` 分隔）

**`ReadFormatter`**（`"read"`）：
- 成功时 `result_compact`：`"Read N lines"`
- 成功时 `result_full`：行数 ≤ 10 时显示带行号的 `cat -n` 格式内容；行数 > 10 时显示行数摘要
- 错误时：同 DefaultFormatter

**`EditFormatter`**（`"edit"` / `"write"`）：
- 成功时 `result_compact`：编辑摘要（如 `"Edited 1 line"`、`"Added 2 lines, removed 3 lines"`）+ 最多 50 行带颜色行号的 diff
- 成功时 `result_full`：编辑摘要 + 全部带颜色行号的 diff（仅显示变更行，不再包含完整旧/新内容）
- diff 格式：ANSI 颜色（红色 `-` 删除行、绿色 `+` 新增行、暗色上下文行），行号右对齐
- `replace_all` 多处替换时追加 `"... and N more places"` 提示
- 错误时：输出全文 + `old_string` 内容（辅助调试）

#### 外部格式化器子进程

当插件的 `tool.json` 包含 `formatter_binary` 字段时，守护进程在启动时通过 `register_external()` 启动一个长驻格式化器子进程。子进程通过 stdin/stdout 进行 newline-delimited JSON 通信：

**请求格式（一行 JSON）：**
```json
{"formatter": "格式化器名", "tool_name": "工具名", "params": {...}, "output": "原始输出", "is_error": false}
```

**响应格式（一行 JSON）：**
```json
{"summary": "可选摘要行", "compact": ["精简输出行"], "full": ["完整输出行"]}
```

- `ExternalFormatter` 内部使用 `mpsc` 队列序列化请求（保证顺序）
- 每次格式化调用超时 5 秒，超时返回 `"Formatter timeout"`
- `register_external()` 返回 `Result` 以便失败快速暴露（测试可感知）；`spawn()` 遇到 `ETXTBSY`（刚写入脚本的 close/execve 内核竞态）时最多重试 3 次
- 子进程启动失败时记录警告并跳过（不影响其他格式化器）

#### 格式化器选择顺序

`FormatterManager::format(formatter_name, input)` 的查找顺序：
1. `externals` 中查找 `formatter_name` - 优先使用外部格式化器
2. `builtins` 中查找 `formatter_name` - 匹配内置格式化器
3. 回退到 `"default"` 内置格式化器

格式化器名称来自 `ToolRegistry::formatter_name(tool_name)`，由各插件的 `tool.json` 中 `formatter` 字段指定（默认 `"default"`）。

#### 使用场景

格式化器仅在工具**完成后**调用（工具调用前的 Running 状态由 `ToolRegistry::status_text()` 生成，不经过 FormatterManager）：
- **DaemonTool 完成**：直接在 `run_agent_loop()` 内调用 `FormatterManager::format()` 生成格式化结果
- **ClientTool 完成**：`handle_tool_result()` 收到 `ChatToolResult` 后调用，生成增量 `ChatToolStatus` 更新

## 提示词管理

### PromptManager

`PromptManager`（定义在 `crates/omnish-llm/src/prompt.rs`）管理可组合的系统提示词片段，用于构建聊天的系统提示词。

**核心概念：**
- 系统提示词由多个**命名片段**（fragments）组成，按插入顺序拼接
- 基础片段来自编译期内嵌的 `chat.json`（存储在 `~/.omnish/prompts/chat.json`）
- 用户可通过 `~/.omnish/prompts/chat.override.json` 覆盖或追加片段

**片段合并规则（`merge()`）：**
- 覆盖文件中 `name` 匹配的片段替换基础内容
- 不匹配的片段追加到末尾

**内嵌资源：**
- `CHAT_PROMPT_JSON` - 编译期内嵌的聊天提示词 JSON
- `CHAT_OVERRIDE_EXAMPLE` - 覆盖文件的示例模板

**启动时行为：**
- `chat.json` 每次启动覆盖写入 `~/.omnish/prompts/`
- `chat.override.json.example` 仅在不存在时写入

### system-reminder

system-reminder 内容附加到**系统提示词**（而非用户消息）中，包含丰富的环境上下文：

```
format!("{}\n\n{}", system_prompt, reminder)
```

用户消息只包含纯查询文本，不再附加 system-reminder 标签。`ThreadMeta.system_reminder` 字段用于变更检测，当 system-reminder 内容发生变化时更新系统提示词。

```
<system-reminder>
WORKING DIR: /home/user/project

Is directory a git repo: Yes

Platform: linux

OS Version: Linux 6.8.0-86-generic

HOSTNAME: workstation

Today's date: 2026-03-15
</system-reminder>
```

注：聊天模式下不包含最近命令列表；补全上下文中仍通过 `include_commands: true` 包含最近命令。

**生成逻辑（`CommandQueryTool::build_system_reminder()`）：**
- 当前时间（含时区）和日期（已移除 `TIME` 字段，只保留 `Today's date`）
- 工作目录（优先使用会话探测的实时 `shell_cwd`，回退到最后命令记录的 cwd）
- Git 仓库检测
- 平台和操作系统版本（**来自客户端会话属性** `platform`/`os_version`，而非守护进程自身环境；客户端通过 `SessionUpdate` 上报探测结果）
- 主机名（优先客户端会话属性 `hostname`，回退守护进程自身 `gethostname()`；每轮告知模型当前主机，即使一次性 `<event>` 被 `/compact` 摘要掉也不会丢失主机上下文，#679）
- 最近命令列表（可通过 `include_commands` 参数控制；聊天模式下不包含最近命令--仅在补全上下文中包含）

## 工具使用与智能体循环

### 工具使用（Tool-Use）集成

守护进程通过 `PluginManager` 为 LLM 提供工具使用能力，允许 LLM 在聊天过程中调用工具获取额外信息。

**工具定义:**
- 工具定义（`ToolDef`）包含工具名、描述和 JSON Schema 输入规范
- `omnish_list_history` 和 `omnish_get_output` 工具的定义由 `CommandQueryTool::definitions()` 生成
- 所有其他工具定义通过 `plugin_mgr.all_tools()` 收集（应用 `tool.override.json` 覆盖后）
- 两者合并后传递给 LLM

**工具调用流程（双路分发）：**
1. LLM 在响应中返回 `tool_use` 内容块（包含工具名、ID 和输入参数）
2. 守护进程检查工具的 `PluginType`：
   - **DaemonTool**（如 `command_query`）：直接在守护进程内执行
   - **ClientTool**（如 `bash`、`read`、`edit`）：通过 `ChatToolCall` 消息转发到客户端
3. 客户端执行完毕后通过 `ChatToolResult` 消息返回结果
4. 所有工具结果收集完毕后，构建 `tool_result` 内容块发送回 LLM

**并行工具执行：**
- 当 LLM 一次返回多个 `tool_use` 块时：
  - DaemonTool 立即执行
  - 所有 ClientTool 同时通过 `ChatToolCall` 消息转发给客户端
  - 客户端并行执行后逐个返回 `ChatToolResult`
  - 守护进程等待所有结果到齐后才恢复智能体循环

**流式消息（Streaming）：**
- 智能体循环的所有消息通过 `mpsc::Sender<Vec<Message>>` **增量推送**给客户端，而不是等待循环结束后一次性返回
- LLM 的文本块（如 "I'll run this command"）通过 `ChatToolStatus` 实时转发给客户端显示（经 `unwrap_thinking_tags()` 剥离 `<thinking>` 标签后仅保留内容）
- 每个工具调用在**调用前**发送一条 `ChatToolStatus`（`Running` 状态，含 `param_desc`）
- 每个工具调用在**完成后**再发送一条 `ChatToolStatus`（`Success`/`Error` 状态，含 `result_compact`/`result_full`）
- `ChatToolStatus` 结构化字段：`tool_call_id`、`status_icon`（`StatusIcon` 枚举）、`display_name`、`param_desc`、`result_compact`（`Vec<String>`）、`result_full`（`Vec<String>`）
- 并行工具执行时，每个工具完成后**立即**发送增量状态更新（不等待其他工具完成），由 `handle_tool_result()` 在累积结果的同时同步返回

### 智能体循环（Agent Loop）

聊天处理实现了智能体循环模式，允许 LLM 进行多轮工具调用直到获得足够信息回答用户问题。

**循环机制:**
- 最多迭代 1000 次（`MAX_AGENT_ITERATIONS`，#699，从 100 提升）：自动压缩后上下文不再限制长任务，100 次曾打断一轮 94 个调用互不相同的正常工作；上限只作为失控循环的最后保险
- **重复调用保护**（`ToolRoundTracker`，#699）：循环顶部比较最后一轮的工具调用（名称、参数）及其结果（内容、is_error），不含调用 id；连续 5 轮（`MAX_IDENTICAL_TOOL_ROUNDS`）完全相同就结束本轮并显示提示，用户发消息即可继续。结果也参与比较，轮询输出一变化就不算重复；按消息数判断是否有新一轮，空回复重试和连接重试不计入。参数每次都不同的循环拦不住，只能靠 Ctrl-C 或迭代上限
- 每次迭代：调用 LLM → 检查是否有工具调用 → 执行工具 → 将结果反馈给 LLM
- **使用线程级后端**：循环始终通过 `state.effective_backend` 调用 LLM，在客户端工具返回后恢复循环时也使用同一后端（修复了恢复后退回默认后端的 bug）
- **Thinking 块保留**：当 LLM 响应中包含 `ContentBlock::Thinking` 块时，assistant 消息以内容数组形式存储（thinking + text + tool_use），确保 thinking 上下文在多轮工具调用中正确传递
- **用量追踪（Usage Tracking）**：
  - 每次 LLM API 调用后，`state.last_response_usage` 被覆盖为本次调用的 token 用量，`state.cumulative_usage` 累加本次用量
  - `cumulative_usage` 记录智能体循环中**所有** API 调用的总和（多次迭代累加），用于更新线程的 `usage_total`
  - `last_response_usage` 仅记录最后一次 API 调用的用量，用于更新线程的 `usage_last`（`/thread stats` 的 context 列显示此值）
  - 模型名通过 `backend.chat_default_name()` 获取（返回配置的后端名而非 "multi"），空时回退到 `backend.name()`
  - 在循环正常结束、取消中断、API 错误、迭代耗尽等所有退出路径上均调用 `update_thread_usage()` 持久化用量
- **API 错误处理（Error Handling）**：
  - 连接级错误（connection reset/timeout/broken pipe）自动重试最多 2 次，每次间隔 5 秒递增退避
  - 非连接错误或重试耗尽后，向用户显示截断的错误信息（最多 200 字符，按字符边界截断）
  - 错误时向对话线程追加 `<event>api error</event>` 标记消息（类似取消路径的 `<event>user interrupted</event>`），使 LLM 在后续对话中知道上一轮因错误中断
  - **对话保留**：API 错误时已有的对话消息（包括工具调用和结果）正常持久化到线程，用户可通过发送新消息继续对话
  - 用量数据在错误退出时也会调用 `update_thread_usage()` 保存
- 循环终止条件：
  - LLM 返回文本响应（无 `tool_use` 块）
  - 达到最大迭代次数
  - 遇到错误（API 错误处理后退出）
  - 用户取消（`cancel_flag`）

**客户端侧工具转发（暂停/恢复机制）：**
- 当 LLM 请求的工具包含 `ClientTool` 时，循环暂停：
  1. **持久化已累积的消息**：暂停前调用 `persist_unsaved(&mut state, conv_mgr, &[])` 保存到当前为止的消息，确保即使客户端断开或守护进程重启，进度也不丢失
  2. 将当前 `AgentLoopState` 存入 `pending_agent_loops` 映射（以 `request_id` 为 key）
  3. 返回 `ChatToolCall` 消息给客户端
  4. 客户端执行后返回 `ChatToolResult`
  5. `handle_tool_result()` 累积结果，当所有工具完成后从映射中取出 state 恢复循环
- 后台定时器每 30 秒清理超过 30 分钟的过期暂停态

**`persist_unsaved()` 辅助函数：**
- 替代了原先 5+ 处手动消息持久化代码
- 签名：`fn persist_unsaved(state: &mut AgentLoopState, conv_mgr: &ConversationManager, suffix: &[serde_json::Value])`
- 将未保存的消息（从 `saved_up_to` 到 `extra_messages` 末尾）加上 suffix 追加到对话线程
- 持久化后更新 `saved_up_to` 索引
- 在以下场景中使用：取消中断、用户中断、超时、API 错误、正常完成、客户端工具暂停前

**守护进程侧 Cancel（流式执行中断）：**
- 用户按 Ctrl-C 时，客户端发送 `ChatInterrupt`
- 若智能体循环正在守护进程内**主动执行**（非等待客户端工具结果），守护进程通过 `cancel_flags` 中对应 `request_id` 的 `AtomicBool` 标志通知循环中止
  - 每次迭代入口检查取消标志
  - DaemonTool 执行期间每个工具完成后也检查取消标志
- 若循环已暂停等待客户端工具结果，守护进程从 `pending_agent_loops` 中取出暂停态
- 已完成的工具结果正常存储，未完成的标记为 `"user interrupted"` 错误
- **中断耗时（#682）**：`interrupt marker` 会带上从"开始执行"到中断的耗时，如 `[Request interrupted by user for tool use after 1m20s]`。起始点由 `AgentLoopState` 记录：等待 LLM 时取本次 `backend.complete` 开始时间（`llm_call_started`），等待工具结果时取最早未完成工具的开始时间（`tool_started`，多个取最早），都未知则回退到 loop 开始时间。标记同时写入未完成 `tool_result` 的内容和合并消息的 text block；`is_interrupt_marker()` 按前缀匹配，因此带/不带耗时的标记都能被 `merge_user_query_into_tail` 去重、被 `reconstruct_history` 跳过
- 所有消息（包括部分结果）持久化到对话线程
- **`ChatInterrupt` 用量记录**：暂停态被取出时，调用 `update_thread_usage()` 将已累积的用量保存到 `ThreadMeta`，确保中断的对话用量不丢失

**消息流格式:**
```
System: {{system_prompt}} + system-reminder
User: {{query}}
Assistant: [text] + [tool_use blocks]
  → ChatToolStatus (LLM 文本) + ChatToolStatus (工具状态) + ChatToolCall (客户端工具)
  → 等待 ChatToolResult...
User: [tool_result blocks]
Assistant: [text] + [tool_use blocks]
  → ...
Assistant: {{final response}}
```

**存储格式:**
- 所有消息（包括工具调用和结果）以原始 JSON 格式存储到对话线程
- 用户消息以纯查询文本存储（system-reminder 已移至系统提示词，不再出现在用户消息中）
- 工具结果消息的 `content` 是数组（不是字符串），`ConversationManager` 能正确区分
- 支持增量持久化：通过 `persist_unsaved()` 在循环中间点保存进度

**ChatToolCall 消息结构：**
- `request_id` / `thread_id` - 关联到智能体循环
- `tool_name` - 工具名
- `tool_call_id` - LLM 分配的工具调用 ID
- `input` - 工具输入参数（JSON 字符串，bincode 兼容）
- `plugin_name` - 插件目录名（如 `"builtin"`）
- `sandboxed` - 是否应用 Landlock 沙箱

**ChatToolResult 消息结构：**
- `request_id` / `thread_id` - 关联到智能体循环
- `tool_call_id` - 对应的工具调用 ID
- `content` - 工具执行结果文本
- `is_error` - 是否为错误结果
- `needs_summarization` - 是否需要 LLM 摘要化（由插件在响应中设置）

### LLM 工具结果摘要化

当工具结果包含 `needs_summarization = true` 且非错误时，守护进程使用 LLM 对结果内容进行后处理摘要，减少传递给主对话的 token 数量。

**流程：**
1. 插件子进程返回 `{"needs_summarization": true}` 标志
2. `handle_tool_result()` 检测到标志后，从 `ToolRegistry` 查找该工具的 `summarization_prompt` 模板
3. 调用 `summarize_tool_result()` 使用 `UseCase::Summarize` 后端进行摘要
4. 摘要结果中的内容按 `max_content_chars`（来自后端配置）截断，防止超出上下文窗口
5. 摘要成功时替换原始 `content`，失败时保留原始内容

**`merge_tool_params()` 函数：**
- 将插件的 `config_params`（来自 `[plugins.<name>]` 配置）浅合并到工具调用的 `input` JSON 对象中
- 源键覆盖目标键（如 `api_key` 从配置注入到工具输入）
- 在 DaemonTool 和 ClientTool 的执行路径中均调用

### Thinking 模式

聊天请求启用 thinking 模式（`enable_thinking: Some(true)`），允许 LLM 在回答前进行深度推理。补全请求则禁用 thinking 模式（`enable_thinking: Some(false)`）以减少延迟。

**Thinking 块保留（多轮工具调用）：**
- LLM 响应的 `ContentBlock` 枚举包含 `Thinking { thinking: String, signature: Option<String> }` 变体
- `content_block_to_json()` 在序列化 Thinking 块时保留 `signature` 字段（Anthropic extended thinking 的签名标识），确保多轮工具调用时 thinking 上下文在后续请求中可被 Anthropic API 正确验证
- `content_block_to_json()` 在序列化 ToolUse 块时保留 `ToolCall.extra` 中的供应商特定字段（如 Gemini 的 `thought_signature`），确保工具调用转发时这些字段不丢失
- `run_agent_loop()` 在构建 assistant 消息时，若响应中含有 `Thinking` 块，以完整内容数组（thinking + text + tool_use）而非纯字符串序列化，确保 thinking 上下文在后续工具结果循环中正确传递给 LLM
- 最终响应（非工具调用轮次）同样保留 thinking 块存入对话历史

### 聊天上下文增强

**system-reminder 注入:**
- system-reminder 内容（由 `CommandQueryTool::build_system_reminder(5, session_attrs, false)` 生成）附加到**系统提示词**中：`format!("{}\n\n{}", system_prompt, reminder)`
- 聊天模式下 `include_commands` 参数为 `false`，不包含最近命令（最近命令仅在补全上下文中包含）
- 用户消息只包含纯查询文本（不再附加 `<system-reminder>` 标签）
- 包含时间、工作目录、Git 仓库状态、平台信息
- 减少简单环境查询的工具调用次数，提升响应速度

## 对话管理

### ConversationManager

`ConversationManager` 管理多轮聊天线程的完整生命周期。线程以 JSONL 文件存储在 `~/.omnish/threads/` 目录下，每个文件以 UUID 命名。

#### 关键函数

##### `ConversationManager::new()`
创建对话管理器并从磁盘加载已有线程到内存。

**参数:**
- `threads_dir`: `PathBuf` - 线程文件存储目录

**返回:** `ConversationManager` 实例

##### `ConversationManager::create_thread()`
创建新对话线程，返回其 UUID。在磁盘创建空 JSONL 文件，并在内存插入空向量。

**返回:** `String`（线程 UUID）

##### `ConversationManager::get_latest_thread()`
按文件修改时间获取最近的线程 ID。

**返回:** `Option<String>`

##### `ConversationManager::list_conversations()`
列出所有对话，按修改时间降序排列。返回 `(thread_id, last_modified, exchange_count, last_question)` 元组列表。

**返回:** `Vec<(String, SystemTime, u32, String)>`

##### `ConversationManager::get_thread_by_index()`
按索引（0-based，按修改时间排序）获取线程 ID。

**参数:**
- `index`: `usize` - 0-based 索引

**返回:** `Option<String>`

##### `ConversationManager::delete_thread()` (#684)
**软删除**线程：从内存 map 移除，并在 meta 上打 `deleted_at` 时间戳（epoch ms），**保留** JSONL、meta 与 precompact 快照。

**为什么"从内存移除"就等于隐藏**：`list_conversations()` / `get_thread_by_index()` / `load_raw_messages()` / `thread_exists()` / `list_thread_ids()` / `collect_recent_conversations_md()` 全部只读内存 map，所以线程一旦不在内存里，列表、resume、daily notes 等路径自动都看不到它，无需逐个加过滤。

**两个需要显式加护栏的地方**（它们绕过内存 map 直接扫目录）：
- `ConversationManager::new()` 启动加载：读 sidecar meta，`is_deleted()` 为真则跳过（日志会报跳过数量）
- `get_latest_thread()`：扫目录取最新 jsonl，需跳过带 tombstone 的线程

**附带收益**：meta 不再被删除，从根上消除了"僵尸 meta"竞态：删除后迟到的 `update_meta()`（进行中那一轮的 usage 写入、后台 `thread_summary` 任务）不会再用 `ThreadMeta::default()` 重建出 host/cwd 为 null 的 meta 文件。

**参数:**
- `thread_id`: `&str` - 要删除的线程 ID

**返回:** `bool`（线程此前是否存活并已被打上 tombstone；对已删除线程返回 false）

##### `ConversationManager::restore_thread()` (#684)
撤销软删除：清除 `deleted_at`，把 JSONL 重新加载进内存（复用与启动同一套 `load_thread_file()` 规范化逻辑，保证 sanitize / legacy marker 合并一致）。线程不存在或本就未删除时返回 `false`。

##### `ConversationManager::list_deleted_conversations()` (#684)
列出软删除线程，按删除时间倒序，返回 `(thread_id, deleted_at_ms, exchange_count, last_question)`。

tombstone 线程刻意不在内存中，因此该函数**按需从磁盘读取**，这是低频显式操作（`/thread deleted`），现读可接受。

##### `ConversationManager::purge_thread()` (#684)
硬删除：真正移除 JSONL、meta 与 precompact 快照。与 `delete_thread()` 不同，它**不要求线程存活**，因此可以清理已 tombstone 的线程（这类线程不在内存 map 里，`delete_thread()` 碰不到）。

目前未接入自动清理任务（thread 数据总量有限，暂不做 purge 保留期）。

##### 工具结果中的图片 (#690)
工具（如 `read_image`）通过 `omnish_common::tool_image` 的标记格式在 `content` 中返回图片，协议和客户端都不需要改。

- **解析范围**：`parse_tool_image()` 只对 `ToolRegistry::result_images()` 为 true 的工具、且结果不是错误时解析；声明了但解析失败的结果按普通文本存储并记 warn 日志
- **存储**：`tool_result_json(r, tool_name, registry)` 统一构造存储用的 tool_result 块，图片结果的 `content` 为 Anthropic 格式的 `[{text: 说明}, {image: base64}]`，其余仍是字符串。正常完成、中断持久化、agent loop 取消、daemon 工具完成这 4 处都改用它，工具名经 `call_name()` 从对应的 tool call 查出
- **显示与摘要**：`handle_tool_result` 与 daemon 工具的实时状态都只把说明行（`image_description()`）交给格式化器，界面不会出现 base64；图片结果跳过 `needs_summarization` 的 LLM 摘要
- **历史**：`reconstruct_history()` 通过 `tool_result_text()` 读取 tool_result 内容，数组形式取其文字块拼接（图片显示为说明行）
- **发送**：图片块在后端层处理（见 omnish-llm：`supports_vision` 为 false 时替换为占位文字；Anthropic 原样发送；OpenAI-compat 转为 `image_url`）
- **压缩**：`/compact mini` 不处理图片；完整压缩的 transcript 只取文字块，图片以说明行的形式保留"看过这张图"的信息，重放请求会带上图片
- **兼容**：工具定义由 daemon 内嵌提供，旧 daemon 不会向模型提供 `read_image`；新 daemon 配旧客户端时，旧插件返回 `Unknown tool: read_image` 错误

##### `ConversationManager::compact_thread()` (#641, `/compact mini`)
截断线程历史中体积庞大的 `tool_result` 块，并删除旧轮次的 thinking 块，缩减 LLM 上下文。**非破坏式**：存储（内存与 JSONL）始终保留原文，处理只作用于发给 LLM 的请求副本。

**行为:**
- 命令只记录一个边界 `ThreadMeta::mini_compact_upto`（整个线程中的绝对消息下标）：取活动窗口（最后一条完整压缩摘要之后，见下文 #687）中受保护窗口的起点，即最近 `PROTECTED_ROUNDS` 轮（从尾部数的真实用户输入）之前的位置；边界只前移不后退，经 `update_meta` 原子写入
- `apply_mini_compact_view(tid, &mut window)`：组装 LLM 请求时，对活动窗口副本中绝对下标小于边界的消息调用 `compact::apply_mini_compact()`。规则同前：仅截断超过 `MIN_LINES`（30 行）的 `tool_result` 文本，保留 head + 标记 + tail；标记同时作为幂等标志。截断是确定性的，边界不变时每轮请求前缀完全相同，不影响 prompt cache；再次执行 mini 使边界前移时会有一次未命中
- 调用点：聊天路径在持久化（`replace_messages` / `append_messages`）**之后**、包装成 `TaggedMessage` 之前应用，agent loop 只追加 `saved_up_to` 之后的新消息，所以截断视图不会写回存储；完整压缩的重放请求和 transcript 回退也用同一视图，保证与聊天请求前缀一致。`/resume` 历史显示读原文
- **旧轮次 thinking**：边界之前 assistant 消息里的 thinking 块整块删除（`drop_thinking`）。轮次 = 从一条真实用户输入（带文字的 user 消息，含中断后合并的提问和合并了提问的 compact 摘要）到下一条真实用户输入之前；当前轮次和受保护的最近 `PROTECTED_ROUNDS` 轮永不处理，所以碰不到协议对当前 tool-use 循环必须原样回传 thinking 的要求。依据：DeepSeek 文档要求带 tools 时回传所有历史 reasoning，但在其 Anthropic 兼容接口上实测（前 3 轮 30 个 thinking 块），清空文本与整块删除都被接受，输入 token 完全相同（105,322 -> 72,014），服务端把空 thinking 块视同不存在；Anthropic 文档允许省略之前轮次的 thinking，而改动带签名的块不被允许，因此选整块删除。只含 thinking 的消息保留一个清空文本的块，避免消息为空；再次应用时识别这种块，保持幂等
- 返回 `CompactStats`：新覆盖的 tool_result 块数及其截断前后字符数、删除的 thinking 块数及字符数，以及请求视图整体前后字符数（`is_noop()` 判断无改动）；返回 `Ok(None)` 表示新边界不会再改变任何内容
- 已知限制：边界是只追加列表中的绝对下标，少数会删除消息的历史清理（`sanitize_orphaned_tool_use`、旧格式 `merge_interrupt_markers`）可能让它偏移一两条，只影响哪条旧工具结果被截断
- 旧版本（销毁式）留下的 `precompact/{tid}.{unix_ts}.jsonl` 快照仍保留；软删除保留它们，`purge_thread()` 才会清理

##### 完整上下文压缩 (#687, `/compact`)
用 LLM 把活动窗口总结成一条摘要消息，之后的上下文从这条消息开始构建。**只追加、不删除**，旧 log 完整保留在同一个 JSONL 里，因此不需要 precompact 快照。

**存储格式:** 追加一条 user 消息 `{"role":"user","content":[{"type":"text","text":"<header>\n\n<summary>"}],"_compact":true}`。`_compact` 沿用下划线内部字段约定，在 LLM backend 边界被 `strip_internal_fields` 剥离。content[0] 是摘要本身；由于它是 user 角色的尾部消息，下一条用户查询会经 `merge_user_query_into_tail` 以文本块形式合并进来（不能追加合成的 assistant 确认消息：无 thinking 块的 assistant 会被 DeepSeek 拒绝，见 05f38ae）。

**边界规则（`compact` 模块纯函数）:**
- `compact_boundary(msgs)`：最后一条 `_compact` 消息的下标，没有则为 0
- `load_raw_messages()` 返回 `msgs[boundary..]`（活动窗口）；`replace_messages()` 只替换活动窗口，保留边界之前的前缀，所以聊天路径 load -> 修改 -> replace 的往返不会丢失旧 log
- `is_user_input()`：`_compact` 消息只有在合并了用户查询后才算一轮；`extract_text()` / `extract_text_in_window()` 跳过摘要块，因此轮数统计、`/resume` 列表、thread 标题、daily/hourly 摘要都看不到摘要文本
- `reconstruct_history()` 把摘要块渲染成 `/compact` 输入（自动压缩为 `/compact (auto)`） + `response` 条目（客户端按 markdown 渲染，与普通最终回复一致）+ 分隔线；`/context chat` 以 `[Compact summary]` 显示摘要

**流程（`server.rs::full_compact_thread`）:**
1. `snapshot_for_compact()` 在同一把锁下取活动窗口和消息总数；`has_content_to_compact()` 为假（空窗口或只有上一条摘要）时返回 "nothing to compact"
2. **主路径：复用 KV cache 的重放请求**（`build_compact_turn_request`，做法同 Claude Code 的 /compact）。请求与上一次聊天轮次逐字节一致，只在末尾多一条指令，因此 Anthropic / DeepSeek 等按前缀匹配的缓存可以命中：
   - 同一模型（线程的 `meta.model` 覆盖或默认 Chat 后端）、同一 tools 列表（`build_chat_setup`）、`enable_thinking: true`（Anthropic 上切换 thinking 会让 messages 层缓存失效）
   - system prompt 由 `compose_chat_system_prompt()` 拼接（聊天路径共用），reminder 和项目指令取自 `ThreadMeta.system_reminder` / `ThreadMeta.project_instructions`，即上一轮实际发送的内容，不重新生成（reminder 含日期，跨天重建会导致前缀失效）。`project_instructions` 由聊天路径在每轮保存；旧线程没有记录时 reminder 现场重建，可能命中不了
   - messages：活动窗口的副本，做与聊天相同的清理（`sanitize_orphaned_tool_use` / `merge_interrupt_markers`），`append_compact_instruction()` 追加 `COMPACT_TURN_PROMPT`（尾部是 user 时按聊天路径合并进去）。指令外包 `<system-compaction>` 标签（`COMPACT_INSTRUCTION_TAG`）：合并进 tool_result 尾部时它与用户中断的形式完全相同，不加区分时模型会把未执行的步骤记成“用户中断”（#691），cache 断点沿用 `mark_chat_message_hints`
   - 必须带 tools 才能保持前缀一致，所以提示词明确要求不要调用工具；响应含 tool_use 或无文本（`compact_summary_from_response`）视为失败
3. **回退路径：transcript 请求**（`build_compact_transcript_request`）。主路径任何失败（如线程已贴近上下文窗口上限、模型调用了工具）都会回退。`build_transcript()` 把窗口渲染成纯文本（用户/助手文本、工具调用与结果按上限截断、丢弃 thinking），超出预算（backend `max_content_chars`，默认 300k 字符）时从最旧处丢弃，但始终保留开头的上一条摘要。无 system prompt、无 tools、关闭 thinking，与聊天请求不共享前缀，但因截断了工具 I/O 体积更小
4. 两条路径都附加语言指令；提示词见 omnish-llm template 的 `COMPACT_TURN_PROMPT` / `COMPACT_PROMPT`（共用 `compact_requirements!` 小节要求），可用 `/template compact` 查看
5. `append_compact_summary(tid, expected_len, msg)`：若期间线程消息数变化则拒绝（摘要会把新消息藏出上下文），否则追加
6. 命令输出（`format_full_compact`）：上下文字符数变化、摘要调用的输入 token 与其中缓存命中数（口径同 `/thread stats`：input + cache read + cache write），走回退路径时附上原因
7. 与 mini 相同的保护：有挂起的 client tool 循环时拒绝，执行前 `bump_generation`
8. 摘要追加后清空 `ThreadMeta::usage_last`：它度量的是刚被替换的上下文，留着会让自动压缩按旧用量再次触发

`full_compact_thread(tid, session_id, ctx, backend, trigger, replay)` 由 `/compact` 命令和自动压缩共用。`CompactTrigger` 区分 `Command` / `AutoBeforeTurn` / `AutoMidTurn`；`replay`（`CompactReplay`：system prompt + tools）为 None 时按上文从 thread meta 重建，agent loop 则直接传入自身请求里的值。命令路径的后端由 `thread_backend()` 解析（线程的 model 覆盖，否则 chat use case）。

##### 自动压缩 (#691)
上下文接近模型窗口时自动做一次完整压缩，开关为 `[llm] auto_compact`（默认 true），阈值为 `[llm] auto_compact_percent`（默认 90，`/config` 中限定 80-95；手改 daemon.toml 不受此限，0 同样表示关闭），均热加载生效（`auto_compact_percent()` 在开关关闭时返回 0），窗口取线程所用后端的 `context_window()`，未配置则不自动压缩。

**用量估算（`compact` 模块纯函数）:**
- `estimate_context_tokens(last_usage, msgs)`：上一次 LLM 调用报告的总 token（input + cache read + cache write + output，见 `usage_tokens()`）已覆盖到最后一条 assistant 消息为止，只对其后的消息做估算；没有用量时估算全部消息
- `estimate_message_tokens()`：字符串的 UTF-8 字节数 / 4（英文约等于 token 数，中文约 0.75 token/字），跳过 `_` 内部字段；图片块按 `IMAGE_TOKEN_ESTIMATE`（1600）计，不按 base64 长度计
- `auto_compact_due(used, messages, context_window, percent)`：`used` 达到阈值，且消息本身（全部消息的估算值）至少占阈值的一半。其余部分是摘要无法缩小的 system prompt 和 tools，没有第二个条件时，以它们为主的上下文会在每次 LLM 调用前都被压缩

**触发点 1：轮前（`auto_compact_before_turn`）。** `handle_chat_message` 解析出后端后、为本轮改写 thread meta 之前执行，因此重放请求用的是填充缓存的那一轮的 system prompt。估算 = meta 中的 `usage_last` + 其后的消息 + 新问题。有挂起的 client tool 循环时跳过。压缩后照常载入窗口，用户问题按现有逻辑合并进 `_compact` 摘要消息。

**触发点 2：轮中（`auto_compact_mid_turn`）。** agent loop 每次调用 LLM 前检查，仅当本循环已有响应（`last_response_usage` 非零）时生效，估算 = 该用量 + 其后追加的工具结果。走到这里时上一次响应的所有 tool call 都已执行完、结果已追加，所以不存在未执行的调用。触发后：
1. `persist_unsaved` 先落盘未保存的消息（被新消息取代的循环不写）
2. 以 `AutoMidTurn` 压缩，摘要后追加 `COMPACT_CONTINUE_HINT`，重放请求直接用循环自身的 system prompt 与 tools
3. 用新窗口（套用 mini 视图）重建 `extra_messages`，更新 `saved_up_to`，清零 `last_response_usage`，继续循环；压缩后若循环已被取代则直接返回
4. 失败时设置 `auto_compact_failed`，本循环不再尝试

**通用行为:**
- `run_auto_compact` 通过 `send_chat_note()`（`tool_name` 为空的 `ChatToolStatus`，客户端按 LLM 中间文本显示）先发 `Context at N% of X tokens, compacting...`，完成后发 `Context compacted: A -> B chars (-P%)`，失败时发 `Auto compaction failed: <原因>` 并按未压缩的上下文继续
- 自动压缩的摘要消息额外带 `_compact_auto: true`（`COMPACT_AUTO_FIELD`，`is_auto_compact_message()`），`reconstruct_history()` 显示为 `/compact (auto)`
- 协议与客户端均无改动

##### `ConversationManager::append_messages()`
追加原始 JSON 消息到线程。双写到内存缓存和磁盘 JSONL 文件。

**参数:**
- `thread_id`: `&str` - 线程 ID
- `messages`: `&[serde_json::Value]` - 原始 JSON 消息数组

**用途:** 用于存储完整的 LLM 交互（包括 tool_use 和 tool_result 消息）

**消息时间戳（#680）:** 追加时为每条缺少 `_ts` 的消息写入 epoch 毫秒时间戳；已有 `_ts` 会保留。`replace_messages()` 刻意**不**补写时间戳（重写通常混有历史消息，统一打当前时间会让历史消息泄漏进按时间窗过滤的摘要）。合并到尾部（`merge_user_query_into_tail`）时**不**改消息级 `_ts`，而是给新增的 query / interrupt marker **块**单独写入 `now`（原文本块继承消息级 `_ts`），窗口过滤（`extract_text_in_window`）按块判定，因此旧文本留在原日期、新 query 归属当天。`_ts` 仅用于存储与窗口过滤，在 LLM backend 边界统一剥离（含 content 块，见 omnish-llm `strip_internal_fields`）。已知限制：assistant/tool 消息在落盘时才打时间，跨午夜的一轮（23:58 提问、00:03 回答）回答会算到次日，两天的摘要各拿半轮；接受该行为，未在 `AgentLoopState` 记录轮次开始时间。

##### `ConversationManager::collect_recent_conversations_md(since)`
收集 `since` 之后有更新的线程，格式化为 markdown。每个线程为 `## Thread: {title}` 段，含 User/Assistant 文本（过滤 tool_use/tool_result）。

**窗口过滤（#680）:** 线程级用文件 mtime 预筛，消息级只保留 `_ts >= since` 的条目，因此长期线程只贡献本时间窗内的轮次，而不会把数天前的完整历史带进当天的 hourly/daily 摘要；无 `_ts` 的旧消息视为窗口外。

##### `ConversationManager::load_raw_messages()`
加载线程活动窗口的原始 JSON 消息（用于 LLM 上下文）：从最后一条完整压缩摘要（#687）开始，未压缩过则为全部消息。

**参数:**
- `thread_id`: `&str` - 线程 ID

**返回:** `Vec<serde_json::Value>`

**用途:** 直接传递给 LLM API，保留完整的消息结构（包括工具使用）

##### `ConversationManager::get_all_exchanges()`
获取线程中所有用户-助手交换对，按时间顺序返回。

**参数:**
- `thread_id`: `&str` - 线程 ID

**返回:** `Vec<(String, String)>` - 每对为 `(user_text, assistant_text)`

**特性:**
- 自动区分用户输入消息和工具结果消息（content 为字符串 vs 数组）
- 多轮工具调用场景中，多个 assistant 消息的文本拼接为一条
- 用于 `/resume` 命令显示完整对话历史

##### `ConversationManager::is_user_input()` 和 `extract_text()`
内部辅助方法，用于处理原始 JSON 消息：

**`is_user_input(msg)`:**
- 检查消息是否为用户输入消息（`role == "user"` 且 `content` 为字符串）
- 工具结果消息的 `content` 是数组，不算用户输入

**`extract_text(msg)`:**
- 从消息中提取显示文本
- 支持字符串内容和数组内容（提取所有 `type: "text"` 块）
- `extract_text_public()` 为公开访问版本（用于 `server.rs` 的显示处理）

### 聊天消息流程

```
客户端发送 ChatStart → 守护进程创建/恢复线程 → 返回 ChatReady（含线程ID）
客户端发送 ChatMessage → 守护进程进入智能体循环:
  1. 构建 ChatSetup（工具列表 + 系统提示词）
  2. 附加 system-reminder（时间/cwd/最近5条命令）到系统提示词
  3. 加载对话历史
  4. 调用 LLM（传递工具定义，启用 thinking 模式）
  5. 检查 tool_use 块:
     - DaemonTool: 直接执行
     - ClientTool: 持久化已累积消息，发送 ChatToolCall，暂停循环等待结果
  6. 收到所有 ChatToolResult 后恢复循环
  7. 循环直到获得最终文本响应（最多 100 次迭代）
  8. 存储所有消息 → 返回 ChatResponse
客户端发送 ChatToolResult → 守护进程累积结果 → 全部完成时恢复智能体循环
客户端发送 ChatInterrupt → 守护进程存储部分结果 → 清理暂停态 → 返回 Ack
```

**ChatMessage 处理细节:**
- 每条消息都构建 `ChatSetup`（通过 `build_chat_setup()` 共享函数）
- `ChatSetup` 包含 `CommandQueryTool`、合并的工具列表、系统提示词
- 系统提示词通过 `PromptManager` 加载：基础 `chat.json`（编译期内嵌，启动时写入 `~/.omnish/plugins/builtin/tool.json`）+ 用户 `chat.override.json`
- system-reminder 包含实时 `shell_cwd`（从会话探测获取），附加到系统提示词而非用户消息
- **项目指令 (`<project_instructions>`，#637)**：客户端在每条 `ChatMessage.project_instructions` 中携带 CWD 的 CLAUDE.md 预格式化块（含 `@path` import 展开）。守护进程不再自行读盘，改为按线程缓存：`set_project_instructions()` 存入、`get_project_instructions()` 取出附加到系统提示词的单个 text block（保持单一 `cache_control` 单元，不增加缓存碎片），`ChatEnd` 时 `clear_project_instructions()` 清理
- **线程级模型选择**：`ChatMessage.model` 字段指定模型名时，保存到 `ThreadMeta.model`，后续对话从元数据中读取并通过 `backend.get_backend_by_name()` 解析为具体后端
- 所有消息（包括工具调用）以原始 JSON 格式存储，用户消息只包含纯查询文本（不再附加 `<system-reminder>`）
- thinking 块以完整 `ContentBlock::Thinking` 数组存储到对话历史，供后续轮次使用
- **用户消息立即持久化**：`handle_chat_message()` 进入智能体循环前**立即**将用户消息写入线程。由于每条 RPC 消息在独立 `spawn` 任务中处理，`ChatEnd` 可能与智能体循环并发到达，若不立刻持久化则 `/resume` 会看到空线程并返回 "Conversation not found"
- **加载时消毒**：`load_thread()` 每次加载线程都会调用 `sanitize_orphaned_tool_use()`，防止 `ChatInterrupt` 与 `ChatMessage` 竞争时遗留孤立 `tool_use` 块导致 API 400 错误
- **早退路径消毒**：智能体循环内所有早期返回路径（客户端断开、超时、API 错误）通过 `persist_unsaved_sanitized()` 保存进度，对尾部孤立 `tool_use` 注入 "user interrupted" `tool_result` 后落盘，保证磁盘上对话状态始终对 API 有效
- **中断后保留 thinking 契约**：`ChatInterrupt` 不再写合成 `<event>user interrupted</event>` assistant marker（在 extended-thinking 模式下，DeepSeek Anthropic-compat 端点会拒绝缺 thinking 块的合成 assistant 消息）。改为仅持久化 `user[tool_result*]` 快照；下一条 `ChatMessage` 到达时通过 `merge_user_query_into_tail` 把 interrupt marker 与新 query 作为两个 text block 追加到同一条 user 消息（参考 Claude Code 格式）。`reconstruct_history` 渲染合并消息时把 marker 跳过；`handle_chat_interrupt` 的 "loop already finished" 分支变为 no-op
- **per-thread generation 失效检查**：`handle_chat_interrupt` 与 `handle_tool_result` 在 state generation 过期时短路返回，延迟到达的 tool_result 不再唤醒已废弃的 loop

## 配置管理（/config 菜单）

### ConfigSchema（`crates/omnish-daemon/src/config_schema.rs`）

配置模式解析器和配置项构建器，基于编译期内嵌的 `config_schema.toml` 定义，将活跃的 `DaemonConfig` 转换为结构化的 `ConfigItem` 列表供客户端 TUI 菜单渲染，并支持将配置变更写回 `daemon.toml`。

**模式定义（`config_schema.toml`）：**
编译期通过 `include_str!()` 内嵌，每个条目包含：
- `path` - 点分隔的菜单层级路径（如 `"proxy.http_proxy"`、`"llm.use_cases.chat"`）
- `label` - 菜单显示名称
- `kind` - 配置项类型：`text`（文本输入）、`select`（下拉选择）、`toggle`（布尔开关）、`submenu`（子菜单）、`dynamic`（运行时动态展开占位符）
- `toml_key` - 实际 `daemon.toml` 中的键路径（叶子项）
- `options_from` - （select 类型）运行时从 TOML 表的键名动态生成选项（如 `"llm.backends"` 自动列出已配置的后端名）
- `options` - （select 类型）静态选项列表
- `handler` - （submenu 类型）Rust 处理函数名，用于分组变更的批量处理（如 `"add_backend"`）
- `source` - （dynamic 类型）标识在此位置展开哪类动态内容，已知值：`"plugins"`
- `default` - `toml_key` 缺失时显示的值；handler 表单内的 toggle 也以它为初始值（未设置则为关），例如新增后端表单的 "Accept images" 默认开
- `int_range` - （text 类型）`[min, max]`：值必须是该范围内的整数（允许首尾空白），写入为 TOML 整数而非字符串；不合法时 `apply_config_changes` 返回 `<label>: must be an integer from <min> to <max>`，不写入，客户端显示 "Failed to save" 并回滚（#692）

**当前模式覆盖的配置项：**
- 代理设置：`proxy`（HTTP 代理）、`no_proxy`
- LLM use case 路由：`completion`、`analysis`、`chat`、`task` 后端选择（选项从已配置后端动态生成；支持点分隔的后端名如 `provider.model`）。`task` 选项首项为 `Follow global default`，未配置 `llm.use_cases.task` 时选中它，切回该项会删除该键，不写死当前默认后端名称
- 新增 LLM 后端：`add_backend` 子菜单，首项为 Provider 预设选择器（选项从 `omnish_llm::presets::chat_providers()` 动态生成，"custom" 置顶），选中预设后通过 `ConfigItem.prefills` 自动填充 name、backend_type、model、base_url、context_window；提交时 `provider` 字段被跳过不写入 TOML，纯 `api_key` 输入自动转换为 `api_key_cmd = "echo {key}"`
- LLM > Auto compact 子菜单（#692）：`Enabled`（toggle，`llm.auto_compact`，默认 true）与 `Threshold (%)`（text，`llm.auto_compact_percent`，默认 90，`int_range = [80, 95]`）
- 动态项：已存在的后端自动生成编辑条目（`llm.backends.<name>.backend_type/model/api_key_cmd/base_url/use_proxy/context_window/supports_vision`，`supports_vision` 显示为 "Accept images" toggle，未配置时为开）和 Delete 按钮（`llm.backends.<name>._delete`），后端按名称排序以确保 UI 顺序一致。每个后端注册为 `edit_backend` handler 子菜单
- 每个后端新增 `use_proxy`（Toggle 类型）和 `context_window`（TextInput 类型）配置项；`supports_vision`（"Accept images"，Toggle）在编辑与新增表单中均可设置，`handle_edit_backend` / `handle_add_backend` 写为布尔值（#692）。新增表单只提交改动过的项，保持默认开时不写入，即缺省 true
- **插件配置项**（`build_plugin_items()` 函数，由 `dynamic` kind + `source = "plugins"` 触发）：遍历 `PluginManager::config_meta()` 为每个非 builtin 插件生成：
  - `plugins.<name>.enabled`（Toggle）- 插件启用/禁用开关
  - `plugins.<name>.<param>`（TextInput）- 插件声明的 `config_params` 参数（如 `api_key`）
- **沙箱配置**（`config_schema.toml` 中 `sandbox` submenu）：
  - `sandbox._config` - 客户端侧占位符（`_client:sandbox_config`），展开为 enabled/backend 配置项，变更写入 `client.toml`
  - `sandbox._availability` - 客户端侧占位符（`_client:sandbox_availability`），展开为彩色可用性状态行
  - `sandbox._rules` - 客户端侧占位符（`_client:sandbox_rules`），展开为全局+本地合并的规则列表和 "Add permit rule" 表单；守护进程在此之前注入 `sandbox.__rules_json` Data 项（`build_rules_json()` 序列化当前全局规则）
  - `build_tool_params_item()` - 注入 `sandbox.__tool_params_json` Data 项，包含所有客户端工具的 input_schema 参数名，供规则表单的 Param name Select picker 使用
- **Clients 子菜单**（`General > Clients`，仅 TCP-listen 模式下启用）：
  - 列出守护进程已知的客户端（由 `list_clients()` 从 SessionManager 查询，返回 `(deploy_addr, hostname, active)` 三元组；按 `(client_addr, hostname)` 去重）
  - 每个客户端以 `<deploy_addr> [<hostname>]` 作为菜单项标签，进入后是 `client <host>` Label + Deploy 提交按钮
  - `Add client` 表单接受 `host` 或 `user@host`（由 `parse_target()` 解析），缺省用户由 ssh_config 或 `$USER` 解析
  - schema 条目以 `._submit` 结尾标记为表单提交按钮，`MenuItem::Submenu.submit_label` 把 Done 改名为 Deploy；handler 分发时将 `._submit` 后缀映射回 schema path
  - 结果通过 `NoticePush` 消息推送到客户端 UI（Info/Error 级别）

**核心函数：**

**`build_config_items(config)`** - 从活跃配置构建配置项列表
- 解析模式定义，将 `DaemonConfig` 序列化为 `toml::Value` 树
- 遍历模式条目，通过 `resolve_value()` 沿点分隔路径提取当前值
- select 类型通过 `resolve_options()` 动态获取 TOML 表键名作为选项
- handler 子菜单下的叶子项不填充当前值（由 handler 统一处理）
- Provider 预设选择器（`llm.backends.__new__.provider`）特殊处理：从 `omnish_llm::presets` 构建选项和 prefills 数据
- 返回 `(Vec<ConfigItem>, Vec<ConfigHandlerInfo>)`

**`apply_config_changes(config_path, changes)`** - 将配置变更写入 `daemon.toml`
- 将变更按是否属于某个 handler 分组（schema 中的 handler + `resolve_dynamic_handler()` 动态解析）
- 普通变更：根据 kind 调用 `set_toml_value_nested()` 或 `set_toml_value_nested_bool()` 直接写入；路径以 `.use_proxy` 结尾或 `plugins.<name>.enabled` 格式时自动推断为 "toggle" 类型
- 普通变更的路径必须是 schema 项或 `plugins.<name>.<key>`（`is_plugin_param_path()`，插件开关与参数），否则整批返回 `unknown config path: <path>`、不写入。此前未知路径被当作原始 TOML 键写入：#544 开发期间客户端 path_map 查找失败，把中文菜单显示名发了过来，daemon.toml 因此多出 `["通用"] "语言" = "English"`
- handler 变更：分组后调用对应处理函数：
  - `handle_add_backend` - 将新后端的各字段写入 `llm.backends.<name>.*`，纯 `api_key` 自动转换为 `api_key_cmd = "echo {key}"`
  - `handle_edit_backend` - 修改已有后端字段；编辑 `api_key_cmd` 时若用户填入的是裸密钥（非命令）会自动 wrap 为 `echo {key}`；检测 `._delete` 按钮变更时调用 `remove_toml_table()` 删除整个后端表
  - 配置保存后通过 `omnish_llm::check_backends()` 逐个尝试初始化后端，将失败项（如 `api_key_cmd` 误填字面密钥）以 `NoticePush` 反馈给用户，避免 `MultiBackend::new` 静默丢弃损坏后端后其从 `/model` 消失而无提示
  - `handle_add_global_rule` - 从表单字段（plugin/field/operator/value）组装规则字符串，追加到 `sandbox.plugins.<plugin>.permit_rules` 数组
  - `handle_edit_global_rule` - 按 plugin 和 index 修改或删除（`._delete`）已有全局规则

**`resolve_dynamic_handler(path)`** - 为动态生成的配置项路径解析 handler 名称
- `llm.backends.<name>.<field>`（非 `__new__`）→ `"edit_backend"`
- `sandbox.rules.__add__.<field>` → `"add_global_rule"`
- `sandbox.rules.__edit__.<plugin>.<idx>.<field>` → `"edit_global_rule:<plugin>:<idx>"`

### 定时任务菜单

`server/task_menu.rs` 在 `ConfigQuery` 中构建两组菜单。已停用的任务也会显示。无效的用户任务文件只显示文件名和错误，保留上一次有效调度的规则见 #707。

- `tasks.built_in_tasks.<name>` 展示内置任务的状态和 cron 表达式。启停写入 `daemon.toml` 中的 `tasks.<name>.enabled`。自动更新开关也可从通用菜单修改。内置任务沿用各自的模型路由，不提供主机和模型选择。
- `tasks.user_tasks.<name>` 读取 `~/.omnish/tasks/<name>.toml`。启停和模型选择即时保存。模型选项来自已成功初始化的后端，空值清除任务级覆盖，按 `llm.use_cases.task`、`llm.default` 的顺序继承。
- 目标主机选项合并已配置的目标与在线 agent。选项路径使用目标字符串的 UTF-8 字节十六进制编码，用户或主机名中的点不会改变菜单层级。提交时按当前文件和在线列表核对选项，只更新变更的选择，拒绝无目标或新增主机已离线的修改。
- 用户任务每次提交只涉及一个文件。先取得同名操作锁，再由 `TaskManager::save_agent` 读取最新内容、校验、暂存并发布。任务运行或会话维护期间拒绝编辑。修改主机和模型时保留会话和 Job UUID。

### ConfigQuery/ConfigUpdate 消息处理

**`ConfigQuery`** - 客户端请求配置菜单数据
- 从 `ServerOpts.daemon_config` 读取当前配置
- 调用 `build_config_items()` 生成配置项列表和 handler 信息
- 注入 `build_tool_params_item()` 到 items 末尾（工具参数元数据，供客户端沙箱规则表单使用）
- 返回 `ConfigResponse { items, handlers }`

**`ConfigUpdate { changes }`** - 客户端提交配置变更
- 用户任务由 `task_menu::save` 单独保存。其余设置由 `apply_config_changes()` 写入 `daemon.toml`，成功后重新加载到 `ServerOpts.daemon_config`
- 返回 `ConfigUpdateResult { ok, error }`

### 客户端更新检查与包分发

**`UpdateCheck { os, arch, current_version, hostname }`** - 客户端检查更新
- 将客户端平台注册到 `UpdateCache.known_platforms`（供自动更新任务下载对应平台包）
- 启动宽限期（60 秒）内返回"无更新"，给守护进程自身更新周期留出时间
- 宽限期后调用 `check_update_with_checksum()` 检查是否有更新，优先匹配守护进程版本的包
- 返回 `UpdateInfo { latest_version, checksum, available }`

**`UpdateRequest { os, arch, version, hostname }`** - 客户端请求下载更新包
- 通过 `try_acquire_transfer()` 获取主机传输锁（5 分钟冷却期）
- 从缓存中查找匹配版本的包文件
- 以 64KB 分块流式传输 `UpdateChunk` 消息（含序号、总大小、SHA-256 校验和）
- 版本不匹配或包不存在时返回错误

### Deploy 子系统（`deploy.rs` + `deploy.sh`）

`General > Clients` 菜单触发的 one-shot SSH 部署：
- 守护进程 spawn `~/.omnish/deploy.sh`，目标以 `host` 或 `user@host` 形式传入，并将 `OMNISH_DAEMON_ADDR` 设为监听地址转发给客户端
- 完整安装或升级时，`install.sh` 将 GitHub 或 `--dir` 提供的原始压缩包保存在 `$OMNISH_HOME/updates/<os>-<arch>/`。仅安装客户端或从已解压目录安装时跳过此步骤
- `deploy.sh` 通过 SSH 执行 `uname` 探测目标平台，优先使用与 daemon 同版本的包，其次使用该平台的最新可用缓存。脚本校验 gzip 后通过 scp 分发，并在远端执行 `install.sh --client-only --upgrade`
- 缓存目录缺失、为空或没有有效包时，脚本在修改远端前返回 `no_package <target> <os>-<arch>`。菜单部署会按 `tasks.auto_update.check_url` 补包并重试一次，即使定时更新已关闭也可使用。直接运行脚本只查询缓存
- 正式版本使用 GitHub Releases 的 `latest` 地址时按 daemon 对应的版本标签取包。开发版本和自定义 HTTP 接口沿用配置地址。本地目录优先选择同版本包，找不到时选最新版本，不回退到公网。更新源为空或获取失败时返回目标平台和失败原因
- **原子替换**：`atomic_install` 辅助函数通过 `cp -p` 到 sibling tmp + `mv -f` 替换正在运行的 `omnish`/`omnish-plugin`，避免直接覆盖触发 ETXTBSY
- **首次部署生成 client.toml**：仅在远端没有 `~/.omnish/client.toml` 时，由远端侧枚举候选地址（`hostname -I` 或 `ip addr` 回退；带 FQDN）写入，并将守护进程使用的 ssh target 作为 `client_addr`
- **失败传播**：`warn()` 写 stderr 以被守护进程捕获；任一目标 ssh-mkdir 或 scp 失败时脚本以 exit 1 结束，守护进程据此推送 Error 级别 `NoticePush`
- **结果反馈**：成功/失败/`no_package` 状态映射为 `DeployOutcome`，统一通过 `NoticePush` 消息推送到触发菜单的客户端
- **定向通知**：`spawn_deploy` 携带 `kind`（`"add_client"` 或 `"deploy_client"`），`NoticePush` 仅在初始者注册了同 kind 期望时显示，避免单一客户端触发的部署广播打扰所有连接的客户端
- **持久化历史**：`ClientsHistory.touch()` 在每次 `register()` 路径调用，deploy 菜单从持久条目读取（叠加内存活跃状态），守护进程重启或 48h 会话目录清理后菜单仍记忆所有曾连接的主机；每个目标自带 destructive `Forget` 按钮，路径仅编码 `deploy_addr` 实现一键忘记同地址下所有 hostname

### Plugin Install 子系统（`plugin_install.rs`）

`Plugins` 菜单顶部 `Install plugin` 表单触发的异步安装：
- 用户输入 URL（http/https）或本地 `tar.gz` 路径并提交，守护进程异步下载、校验、合并到 `~/.omnish/plugins/<name>/`
- **包契约**：恰好一个顶级目录（点文件忽略），该目录必须含 `tool.json`；10 MiB 压缩大小上限
- **合并语义**：rsync 式--archive 中的文件覆盖目的端，但目的端独有文件（如用户编辑的 `tool.override.json`）保留
- 结果通过 `NoticePush` 反馈（同样按 `kind="install_plugin"` 定向给发起者）
- 注意：phase 1 守护进程尚不会自动 hot-discover 新安装的插件（已由 #593 在后续 commit 实现），见 PluginManager 目录事件自动激活段落

### ConfigSideEffects

`apply_config_changes` 返回值，承载 TOML 写入之外的副作用任务列表，由 server 主循环在写入成功后扇出执行：
- `deploy_targets`: `Vec<DeployTarget>` - `(handler_name, target)` 用于 deploy/add_client 触发的 `spawn_deploy`
- `plugin_installs`: `Vec<PluginInstallTarget>` - 用于 plugin 安装任务的 URL 或本地路径
- `client_forgets`: `Vec<String>` - 用于从 `ClientsHistory` 清除条目的 `deploy_addr` 列表

## 补全采样

补全采样机制用于收集 LLM 补全建议与用户实际行为的对比数据，持久化到 JSONL 文件供离线分析。

### 采样流程

1. **捕获 pending sample**: 每次 `handle_completion_request()` 返回 LLM 建议后，将上下文、提示词、建议列表等保存为 `PendingSample` 到对应会话的 `pending_sample` 字段
2. **更新 accepted 标志**: 当 `CompletionSummary` 消息到达时，更新 pending sample 的 `accepted` 字段
3. **写入采样**: 当下一条命令到达（`receive_command`）时，检查 pending sample 并决定是否写入：
   - 补全未被接受（`!accepted`）
   - 下一条命令非空
   - 距补全请求的经过时间不超过 15 秒（`SAMPLE_MAX_ELAPSED_SECS`）
   - 建议与实际命令的编辑距离相似度低于阈值（0.3）
   - 全局速率限制：每 5 分钟最多一条采样（`SAMPLE_RATE_LIMIT_SECS`）
4. **会话结束 flush**: 会话结束时，未写入的 pending sample 不带 `next_command` 直接 flush

### 采样数据

采样通过 `mpsc` 通道发送到后台写入线程，写入 `~/.omnish/logs/samples/` 目录下的 JSONL 文件。每条 `CompletionSample` 包含：
- 时间戳、会话 ID、上下文、提示词
- LLM 返回的建议列表
- 用户输入、工作目录
- 延迟（ms）、是否接受
- 下一条实际命令、编辑距离相似度

## 任务管理

### TaskManager

`TaskManager` 是一个集中式的定时任务管理器，用于管理守护进程中的所有定时任务。它基于 `tokio-cron-scheduler` 库实现，提供了统一的任务注册、启动、列表、禁用和增量热重载等功能。

**ScheduledTask trait:**
统一的定时任务接口，所有内置任务均实现此 trait：
- `name() -> &str` - 人类可读的任务名称（作为 TaskManager 的 key）
- `schedule() -> &str` - cron 表达式
- `enabled() -> bool` - 是否启用（从 ConfigMap 读取，硬编码默认值）
- `create_job(&TaskContext, JobGate) -> Result<Job>` - 使用共享上下文构建 Job，通过 `gate.wrap` 限制回调只执行当前生效的 UUID。
- `agent_config()` - 用户任务提供执行配置。定时执行拿到同名任务锁后读取一次快照，本次执行始终使用同一份配置。

**TaskContext 共享上下文：**
- `session_mgr`: `Arc<SessionManager>` - 会话管理器
- `conv_mgr`: `Arc<ConversationManager>` - 对话管理器
- `llm_backend`: `SharedLlmBackend` - LLM 后端
- `daemon`: `Arc<DaemonContext>` - 守护进程级上下文（omnish_dir、restart_signal、update_cache）
- `daemon_config`: `Arc<RwLock<DaemonConfig>>` - 活跃配置副本

**DaemonContext 结构：**
- `omnish_dir`: `PathBuf` - omnish 基础目录
- `restart_signal`: `Arc<Notify>` - 重启信号
- `update_cache`: `Arc<UpdateCache>` - 更新缓存
- `push_registry`: `PushRegistry` - 与定时任务共享的客户端推送通道注册表，供任务（如 `thread_summary`）通过 `broadcast_server_push`（`push.rs`）向所有已连接客户端广播 `ServerPush`

**ConfigMap 配置：**
每个任务通过 `ConfigMap`（即 `HashMap<String, toml::Value>` 的包装）获取配置，使用 `get_string(key, default)` / `get_bool(key, default)` 等方法读取，具有硬编码默认值。`create_all_tasks(config: &TasksConfig)` 工厂函数从 `TasksConfig`（`HashMap<String, ConfigMap>`）中按任务名提取对应的 ConfigMap 创建全部任务实例（house_keeping、hourly_summary、daily_notes、auto_update、thread_summary、plugin_bundle、writer_idle、disconnect_sweep）。`disconnect_sweep` 为系统级维护任务，默认值硬编码、不写入 daemon.toml，故 `inject_task_defaults` 不注入其默认值。

**结构说明:**
- `scheduler`: `JobScheduler` - 底层的 cron 任务调度器
- `tasks`: `HashMap<String, TaskEntry>` - 已注册任务的映射表，key为任务名称，value为任务信息
- `TaskEntry` 包含：
  - `uuid`: 任务在调度器中的唯一标识符
  - `cron`: cron 表达式字符串
  - `enabled`: 任务启用/禁用状态

**主要特点:**
- 支持 cron 表达式定义任务执行计划
- 使用本地时区进行时间计算（通过设置 `TZ` 环境变量）
- 支持运行时任务列表查询和禁用
- 任务注册后自动添加到调度器并记录日志
- **增量热重载**：`reload(tasks, ctx)` 方法对比每个任务的 schedule 和 enabled 状态，仅移除/重建发生变化的任务，未变化的任务保持原有调度位置（保留 next trigger time）。ConfigWatcher 订阅 `ConfigSection::Tasks` 触发重载

### 内置定时任务

守护进程注册了以下内置定时任务：

#### 1. `house_keeping` - 会话保留维护任务（#613）
**执行周期:** 每小时 (`0 * * * *`)
**功能:** 合并原 `eviction` 与 `disk_cleanup` 两个独立任务，以单一保留期同时驱逐不活跃的内存会话（`evict_inactive`）和清理过期会话目录（`cleanup_expired_dirs`）
**相关配置:**
```toml
[tasks.house_keeping]
period = "2 weeks"  # 保留期 select，可选 1 day/2 days/1 week/2 weeks/1 month/3 months/6 months
```
- `period_to_hours()` 将用户可见的 period 字符串映射为小时数（未知值回退 2 weeks）；3 months/6 months 为新增的长保留选项（#605/#331a01b）
**实现:** 通过 `HouseKeepingTask` 实现 `ScheduledTask` trait

#### 2. `hourly_summary` - 定期总结任务
**执行周期:** 每4小时 (默认 `0 0 */4 * * *`)
**功能:** 生成过去数小时内的命令执行摘要，保存到 `~/.omnish/notes/hourly/YYYY-MM-DD/HH.md`
**内容:** 输出包含三个部分：`## 命令记录`（命令表格）、`## 会话记录`（对话内容）、`## 工作总结`（LLM 生成的摘要）
**特点:**
- 使用 `SharedLlmBackend`（通过 `llm_holder.read().unwrap().get_backend(UseCase::Analysis)` 获取后端）
- 使用 `max_content_chars()` 控制上下文大小
- 支持上下文大小限制和内容精简
- 如果没有命令或上下文为空会自动跳过
- LLM 响应经 `strip_thinking_block()` 去除 `<thinking>` 标签（#527）
- **i18n**：提示词为英文基底，通过 `template::append_language_instruction()` 根据 `daemon_config.client.language` 注入语言指令（支持 en/zh/zh-tw/ja/ko/fr/es/ar）；Markdown 标题、表头等生成内容也按语言本地化
- **提示词聚焦（#523）**：prompt 以项目与目标进展为主线，而非逐条罗列命令/对话
- **对话按时间窗过滤（#680）**：收集对话时通过消息 `_ts` 仅保留回看窗口内的轮次（长期线程不再带入完整历史），因此聚合出的 daily notes 只包含当天的对话
- **回看窗口按实际触发时间（#680 review）**：窗口起点由 `hourly_summary::run_window_start(schedule, now)` 用 croner（与调度器同库，`Cron::new(..).with_seconds_required().parse()`，本地时区）计算：`last_fire_at_or_before(now)` 取本次触发，再取其上一次触发作为窗口起点，因此 `8,12,20`、`*/5`、周内 `1-5`、`9-17` 等不均匀 schedule 都能精确覆盖上次运行以来的区间（不再用固定间隔推导）。找不到触发（约 32 天内无）时回退 4 小时。调度用本地时区 `Job::new_async_tz(.., Local, ..)`，与 `daily_notes` 对齐
- **午夜截断**：窗口起点会 clamp 到目标文件所属日期的本地 00:00（00:xx 那次写前一天 `24.md`，故取前一天），保证单日 hourly 不跨天。若 schedule 没有 00:xx 触发（如 `8,12,20`），当天最后一段（20-24 点）不会进入任何 daily note，任务创建时 `tracing::warn!` 提示
- **`/context hourly` 预览**：用 `preview_window_start(schedule, now)`，起点为最近一次触发，展示下一次运行将覆盖区间的已过去部分
- **午夜特殊处理**：在 00:xx 执行时，保存为前一天的 `24.md`（而非 `00.md`），使得在 00:10 运行的 daily_notes 任务可以包含这最后一份摘要

**相关配置:**
```toml
[context.hourly_summary]
head_lines = 50         # 命令输出头部行数
tail_lines = 100        # 命令输出尾部行数
max_line_width = 128    # 每行最大字符数
```
**实现:** 通过 `HourlySummaryTask` 实现 `ScheduledTask` trait

#### 3. `daily_notes` - 日报生成任务
**执行周期:** 每天 00:10 (默认 `0 10 0 * * *`)
**功能:** 生成过去24小时的工作总结，保存到 `~/.omnish/notes/YYYY-MM-DD.md`
**特点:**
- 完全依赖小时摘要（不再收集原始命令和对话数据）
- 小时摘要已按消息 `_ts` 过滤对话时间窗（#680），因此日报中的对话天然限定为当天进行的对话
- 使用 `SharedLlmBackend`（通过 `llm_holder.read().unwrap().get_backend(UseCase::Analysis)` 获取后端）
- 若当天无小时摘要或无可用 LLM 后端，自动跳过
- LLM 响应经 `strip_thinking_block()` 去除 `<thinking>` 标签（#527）
- **i18n**：prompt 英文基底 + `append_language_instruction()` 注入语言；标题（如 "工作日报" / "Daily Notes"）按 `client.language` 本地化
- **提示词聚焦（#523）**：以项目/目标为主线汇总各时段 hourly summary
- 输出格式简化为：`# {date} {localized title}\n\n{llm_summary}\n`
**相关配置:**
```toml
[tasks.daily_notes]
enabled = false           # 默认不启用
schedule = "0 10 0 * * *" # 每天 00:10 生成
```
**实现:** 通过 `DailyNotesTask` 实现 `ScheduledTask` trait


#### 5. `thread_summary` - 对话摘要任务
**执行周期:** 每分钟 (`* * * * *`)
**功能:** 扫描所有对话线程，为有新对话轮次的线程生成或更新摘要以及 `title_word`，存储到线程的 `.meta.json` sidecar 文件中（`ThreadMeta.summary` / `ThreadMeta.title_word` 字段）
**特点:**
- 只对有内容（`rounds > 0`）且摘要已过期（新增轮次超过阈值）的线程生成摘要
- 调用 LLM 后端生成简短摘要文本，使用 `SharedLlmBackend` 和各后端的 `max_content_chars()`；LLM 响应经 `strip_thinking_block()` 去除 `<thinking>` 标签（#527）
- **模型选择与回退（#698）**：`candidate_backends()` 按顺序给出候选：线程上一次成功 LLM 调用的后端（`last_model`，其消息与该模型兼容，如 thinking signature），该后端已不在配置中时用线程选定的 `model`，再依次是 chat 与 summarize 后端，同名只试一次。`complete_with_fallback()` 逐个尝试，出错或回复不可用（如 title_word 不是英文单词）就换下一个
- **定期刷新（#700）**：已有摘要的线程，轮次数比 `summary_rounds` 多至少 10 轮（`REFRESH_MIN_NEW_ROUNDS`）且距 `summary_at` 至少 7 天（`REFRESH_MIN_AGE_MS`）时重新生成摘要和 `title_word`，内容取最后一次完整压缩之后的最后 20 轮（`REFRESH_EXCHANGES`），压缩后还没有新对话则跳过。没有 `summary_at` 的旧摘要视为已满 7 天。任务没有防重入，每次运行最多刷新 1 个线程，避免积压的线程让一次运行超过下一个 tick 而被重复总结；首次摘要不受此限制。刷新失败时保留旧摘要并走失败回避
- **失败回避（#698）**：summary 或 title_word 在所有候选上都失败时记录 `summary_failed_at` 与 `summary_failed_rounds`；此后只有满 24 小时（`RETRY_AFTER_MS`）且线程轮次数大于失败时的轮次数才重试，否则保持无摘要状态，避免每次 tick 重复请求失败的模型
- `summary` 变化时用第二次 LLM 调用（`TITLE_WORD_PROMPT`）推导出单个小写英文单词 `title_word`，用作聊天模式的 tmux 窗口标签（通过 `ChatReady.thread_title_word` 推送给客户端）。既有线程无需重跑 summary，本任务下次 tick 会补全 `title_word`
- 派生出新 `title_word` 时通过 `broadcast_server_push`（`push.rs`）向所有已连接客户端广播 `ServerPush { kind: "thread_title_update" }`，使正处于该线程聊天中的客户端无需等待 resume 即可更新 tmux 标签
- 无 LLM 后端时自动跳过
**实现:** 通过 `ThreadSummaryTask` 实现 `ScheduledTask` trait

#### 6. `auto_update` - 自动更新任务
**执行周期:** 可配置（默认不启用），使用本地时区调度（通过 `Job::new_async_tz(schedule, chrono::Local, ...)` 创建）
**功能:** 自动从 GitHub 或本地目录下载并安装新版本，完成后优雅重启守护进程
**机制（三阶段）:**
- **Phase 0（下载包）**：从 `check_url` 下载安装包到 `~/.omnish/updates/` 缓存目录
  - 下载范围包括守护进程自身平台 + 所有已知客户端平台（由 `UpdateCheck` 消息收集）
  - `check_url` 为 HTTP/HTTPS 时使用 GitHub Releases API（`download_from_github()`），支持代理配置
  - `check_url` 为本地路径时扫描本地目录（`download_from_local_dir()`）
  - 下载完成后调用 `scan_updates()` 刷新版本缓存
- **Phase 1（安装）**：从缓存中提取守护进程自身平台的包，运行 `install.sh --upgrade` 升级二进制
  - 跳过条件：无缓存包，或缓存版本不高于当前运行版本
  - 使用 `omnish_common::update::extract_and_run_installer()` 解压并执行安装脚本
- **Phase 2（分发）**：运行 `~/.omnish/deploy.sh` 将新版本分发到配置的客户端机器
- 升级成功后通知 `restart_signal`（`Arc<Notify>`），主循环检测到信号后以退出码 42（`EXIT_RESTART`）退出
- systemd 的 `Restart=on-failure` 配置使其自动用新二进制重启
- SIGUSR1 信号也可触发同样的 42 退出码重启流程
**相关配置:**
```toml
[tasks.auto_update]
enabled = true
schedule = "0 0 3 * * *"   # 每天凌晨3点检查
check_url = "https://github.com/..."  # 可选，GitHub Releases API 或本地目录路径
clients = ["user@host1", "user@host2"]  # 要分发的客户端机器列表
```
**实现:** 通过 `AutoUpdateTask` 实现 `ScheduledTask` trait（`crates/omnish-daemon/src/auto_update.rs`），依赖 `UpdateCache` 进行包缓存管理

#### 7. `plugin_bundle` - 插件包定期重打（#588）

**执行周期：** 默认 `*/5 * * * *`（每 5 分钟）
**功能：** 对 `~/.omnish/plugins/` 重新打包并刷新 `PluginBundler` 缓存的 checksum，供客户端镜像同步消费
**机制：**
- 转化为正式 `ScheduledTask`（替代 ad-hoc `tokio::spawn` 轮询循环），加入与 eviction/auto_update/thread_summary 等同一生命周期管理
- 重建闭包对比新 checksum 与捕获的 `Mutex<Option<String>>` prev_checksum，仅在实际变化时记录 info 日志
- cron 最小粒度 1 分钟，与该任务设计的检测延迟预算匹配
- 启动时仍保留一次 `rebuild()` 调用以确保首次客户端 poll 时就有可用 bundle
- 用户可在 `daemon.toml` 中调优或禁用：
  ```toml
  [tasks.plugin_bundle]
  enabled = true
  schedule = '*/5 * * * *'
  ```
**实现：** 通过 `PluginBundleTask` 实现 `ScheduledTask` trait（`crates/omnish-daemon/src/plugin_bundle_task.rs`），通过 `DaemonContext.plugin_bundler` 访问 `PluginBundler`；与 `PluginSyncCheck` handler 共享同一 `rebuild()` 入口（mutex 串行化 + 500ms 合并窗口）消除 scheduled vs handler 间的陈旧缓存竞态

#### 8. `writer_idle` - 空闲 writer 回收任务（#614）
**功能：** 周期性关闭空闲的 `stream.bin` writer 释放 fd，作为既未收到 `SessionEnd` 也未收到连接关闭信号（客户端崩溃等）时的安全网。与 `SessionManager` 的 lazy-open writer 配套：writer 在首条 I/O 数据到达时按需打开
**实现：** 通过 `WriterIdleTask` 实现 `ScheduledTask` trait（`crates/omnish-daemon/src/writer_idle.rs`）

#### 9. `disconnect_sweep` - 断连会话清理任务
**执行周期：** 每 10 分钟（硬编码，不写入 daemon.toml）
**功能：** 与 transport 的 `on_disconnect` 回调配套：连接断开但未先发 `SessionEnd` 时，会话被标记为 pending-end；本任务定期结束宽限期（默认 1 小时，`DEFAULT_GRACE_MINUTES`）已过的会话。宽限期覆盖短暂网络抖动、守护进程自更新重启、笔记本休眠等；宽限期内重新注册会取消计时器，避免误判
**实现：** 通过 `DisconnectSweepTask` 实现 `ScheduledTask` trait（`crates/omnish-daemon/src/disconnect_sweep.rs`）

### TaskManager 关键函数说明

#### `TaskManager::new()`
创建新的任务管理器实例。

**返回:** `Result<Self>`

**用途:** 初始化 TaskManager，创建内部的 JobScheduler

**注意:** 使用本地时区进行cron调度（通过`chrono::Local`）

#### 主动保存与切换

`/tasks` 的修改命令先取得同名任务操作锁，再取得 TaskManager 锁。现有 `/config` 的内置任务设置也通过 TaskManager 锁串行写入。两者都在同目录的临时文件中暂存配置。

1. 校验配置。`save_changes` 先为需要重新调度的任务准备 Job，注册期间旧 UUID 仍然有效。只修改用户任务的 targets、prompt 或 timeout 时复用原 Job。
2. 提交前再次比较文件内容，发现外部编辑则放弃本次写入。创建、注册或持久化失败时向调用方返回错误，旧调度继续生效。
3. 文件替换成功后同步发布有效 UUID 和执行配置。已开始的执行不受影响。停用或删除会撤销有效 UUID，过期回调无法再启动任务。
4. 失效或未提交的 Job 由 `cleanup_retired` 清理。热更新和每 30 秒的定时清理都会重试未成功移除的 UUID。

#### `TaskManager::register()`
注册一个新的定时任务。

**参数:**
- `name`: `&str` - 任务名称
- `cron`: `&str` - cron 表达式 (格式: "second minute hour day month day_of_week")
- `job`: `Job` - 使用 `tokio_cron_scheduler::Job::new_async()` 创建的异步任务

**返回:** `Result<()>`

**用途:** 将定时任务添加到调度器，记录日志

#### `TaskManager::start()`
启动任务调度器，开始执行所有已注册的定时任务。

**返回:** `Result<()>`

**用途:** 在守护进程启动时调用，开始执行定时任务

#### `TaskManager::list()`
获取所有已注册任务的列表。

**返回:** `Vec<(String, String, bool)>`（任务名、cron表达式、启用状态）

**用途:** 查询当前注册的所有任务

#### `TaskManager::disable()`
在运行时禁用一个已注册的任务。

**参数:**
- `name`: `&str` - 要禁用的任务名称

**返回:** `Result<()>`

**用途:** 在调度器内部禁用已注册的任务。

#### `TaskManager::format_list()`
格式化任务列表为可读的字符串（用于显示给用户）。

**返回:** `String`

**用途:** 在 `/debug daemon` 中显示调度器已注册的任务，包括内置维护任务。

`/tasks` 仅列出和管理 `~/.omnish/tasks/<name>.toml` 定义的用户任务，包括已禁用的任务。手输命令和 `omnish_command` 均拒绝使用内置任务名。普通删除后仍可使用 `/tasks logs <name>` 查询保留的日志。

### 创建 Job 的模式

omnish 中所有定时任务都实现 `ScheduledTask` trait，在 `create_job()` 中使用 `tokio_cron_scheduler::Job::new_async()` 创建异步任务：

```rust
pub struct MyTask {
    config: ConfigMap,
    schedule: String,
}

impl MyTask {
    pub fn new(config: ConfigMap) -> Self {
        let schedule = config.get_string("schedule", "0 0 * * * *");
        Self { config, schedule }
    }
}

impl ScheduledTask for MyTask {
    fn name(&self) -> &'static str { "my_task" }
    fn schedule(&self) -> &str { &self.schedule }
    fn enabled(&self) -> bool { self.config.get_bool("enabled", true) }

    fn create_job(&self, ctx: &TaskContext, gate: JobGate) -> Result<Job> {
        let mgr = ctx.session_mgr.clone();
        Ok(Job::new_async(self.schedule(), gate.wrap(move |_uuid, _lock| {
            let mgr = mgr.clone();
            Box::pin(async move {
                if let Err(e) = perform_task(&mgr).await {
                    tracing::warn!("task failed: {}", e);
                }
            })
        }))?)
    }
}
```

**关键点:**
1. 使用 `Box::pin()` 包装异步块，符合 `tokio_cron_scheduler` 的接口要求
2. 在闭包中克隆必要的参数（Arc<T> 支持廉价克隆）
3. 使用 `tracing::warn!()` 记录任务执行错误，但不让错误中断任务调度器
4. cron 表达式采用标准 Unix cron 格式：`秒 分 时 日 月 周几`
5. 每个任务通过 `ConfigMap` 获取配置（`get_string()`/`get_bool()` 带硬编码默认值）

### 配置示例

在 `~/.omnish/daemon.toml` 中配置所有定时任务：

```toml
[tasks.eviction]
session_evict_hours = 48

[tasks.hourly_summary]
schedule = "0 0 */4 * * *"
enabled = true

[tasks.daily_notes]
enabled = false
schedule = "0 10 0 * * *"

[tasks.disk_cleanup]
schedule = "0 0 */6 * * *"

[tasks.auto_update]
enabled = true
schedule = "0 0 3 * * *"
clients = ["user@host1"]
check_url = "https://github.com/..."

[plugins.web_search]
enabled = true
provider = "deepseek"
api_key = "..."

[plugins.web_fetch]
enabled = true
provider = "deepseek"
api_key = "..."

[context.hourly_summary]
head_lines = 50
tail_lines = 100
max_line_width = 128
```

## 关键函数说明

### `PluginManager::load()`
从指定目录加载所有插件。每个包含 `tool.json` 的子目录被视为一个插件。

**参数:**
- `plugins_dir`: `&Path` - 插件根目录

**返回:** `PluginManager` 实例

**用途:** 初始化插件管理器，解析所有 `tool.json` 文件，构建工具索引，加载 `tool.override.json` 覆盖

### `PluginManager::reload_overrides()`
重新读取所有 `tool.override.json` 文件并更新提示词缓存。

**用途:** 由 inotify 监视器或轮询定时器在检测到文件变更时调用

### `PluginManager::all_tools()`
收集所有插件提供的工具定义（应用描述覆盖后）。

**返回:** `Vec<ToolDef>` - 所有工具定义的聚合列表

**用途:** 在聊天请求中传递给 LLM，告知可用工具

### `PluginManager::tool_status_text()`
根据工具名和输入参数生成状态文本。

**参数:**
- `tool_name`: `&str` - 工具名称
- `input`: `&serde_json::Value` - 工具输入参数

**返回:** `String` - 插值后的状态文本

**用途:** 生成 `ChatToolStatus` 消息的显示文本

### `PluginManager::tool_plugin_type()`
查询工具的插件类型。

**返回:** `Option<PluginType>` - `DaemonTool` 或 `ClientTool`

**用途:** 智能体循环中决定工具在守护进程内执行还是转发到客户端

### `PluginManager::tool_sandboxed()`
查询工具是否应启用沙箱。

**返回:** `Option<bool>`

**用途:** 构建 `ChatToolCall` 消息时传递给客户端

### `PluginManager::watch_overrides()`
监视 `tool.override.json` 文件变更并自动热重载。

**实现:**
- Linux：使用 `nix::sys::inotify` 监视 `IN_CREATE | IN_CLOSE_WRITE | IN_MOVED_TO` 事件
- 非 Linux：每 5 秒轮询检查文件修改时间

### `DaemonServer::new()`
创建新的守护进程服务器实例。

**参数:**
- `session_mgr`: `Arc<SessionManager>` - 会话管理器
- `llm_backend`: `SharedLlmBackend` - LLM后端（`Arc<RwLock<Arc<MultiBackend>>>`）
- `task_mgr`: `Arc<Mutex<TaskManager>>` - 定时任务管理器
- `conv_mgr`: `Arc<ConversationManager>` - 对话管理器
- `plugin_mgr`: `Arc<PluginManager>` - 插件管理器

**返回:** `DaemonServer` 实例

**用途:** 初始化守护进程服务器。`chat_model_name` 不再作为参数传入，而是在 `handle_message` 中动态计算

### `DaemonServer::run()`
启动守护进程服务器并开始监听客户端连接。

**参数:**
- `addr`: `&str` - 监听地址（Unix socket路径）
- `auth_token`: `String` - 认证令牌
- `tls_acceptor`: `Option<TlsAcceptor>` - 可选 TLS 接受器

**返回:** `Result<()>`

**用途:** 启动RPC服务器并处理客户端请求。同时启动后台任务定期清理超过 30 分钟的过期 `pending_agent_loops` 条目

### `SessionManager::new()`
创建新的会话管理器。

**参数:**
- `omnish_dir`: `PathBuf` - omnish 数据根目录
- `context_config`: `ContextConfig` - 上下文构建配置

**返回:** `SessionManager` 实例

**用途:** 初始化会话管理器，创建必要的目录结构，启动后台写入线程（completions、session updates、samples）

### `SessionManager::load_existing()`
从磁盘加载已存在的会话数据。

**参数:** 无

**返回:** `Result<usize>`（加载的会话数量）

**用途:** 守护进程启动时恢复之前的会话状态。加载完成后释放写锁，再调用 `cleanup_expired_dirs()` 清理过期目录（避免死锁）

### `SessionManager::register()`
注册新会话或更新现有会话。

**参数:**
- `session_id`: `&str` - 会话ID
- `parent_session_id`: `Option<String>` - 父会话ID（可选）
- `attrs`: `HashMap<String, String>` - 会话属性

**返回:** `Result<()>`

**用途:** 客户端连接时注册会话，支持幂等操作（重新连接时更新属性）

### `SessionManager::write_io()`
写入I/O数据到会话流。

**参数:**
- `session_id`: `&str` - 会话ID
- `timestamp_ms`: `u64` - 时间戳（毫秒）
- `direction`: `u8` - 方向（0=输入，1=输出）
- `data`: `&[u8]` - I/O数据

**返回:** `Result<()>`

**用途:** 记录终端输入输出数据

### `SessionManager::receive_command()`
接收并存储命令完成记录。

**参数:**
- `session_id`: `&str` - 会话ID
- `record`: `CommandRecord` - 命令记录

**返回:** `Result<()>`

**用途:** 客户端发送命令完成通知时，填充流偏移量并保存命令记录。同时检查并 flush 该会话的 pending sample（补全采样）

### `SessionManager::end_session()`
结束指定会话。

**参数:**
- `session_id`: `&str` - 会话ID

**返回:** `Result<()>`

**用途:** 客户端断开连接时标记会话结束时间，并 flush 未写入的 pending sample

### `SessionManager::get_session_context()`
获取单个会话的上下文信息。

**参数:**
- `session_id`: `&str` - 会话ID

**返回:** `Result<String>`（格式化后的上下文字符串）

**用途:** 为LLM查询构建当前会话的上下文

### `SessionManager::get_all_sessions_context()`
获取所有会话的上下文信息。

**参数:**
- `current_session_id`: `&str` - 当前会话ID（用于格式化）

**返回:** `Result<String>`（格式化后的上下文字符串）

**用途:** 为LLM查询构建跨会话的完整上下文

### `SessionManager::build_completion_context()`
构建补全专用上下文，优化 KV cache 命中率。

**参数:**
- `current_session_id`: `&str` - 当前会话ID
- `max_context_chars`: `Option<usize>` - 最大上下文字符数

**返回:** `Result<String>`

**用途:** 使用弹性窗口和 `CompletionFormatter` 构建前缀稳定的补全上下文。使用会话属性中的 `shell_cwd`（实时工作目录）作为 `<current_path>` 标签值，而非上一条命令记录的 cwd

**KV cache 分块：** 配合 `CompletionFormatter::format_sections(warmup_cutoff_ts)`，守护进程追踪 `recent_frozen_until`（惰性初始化，避免新命令到达时扫入 `stable_prefix` 而导致缓存失效），仅在 warmup 阶段通过 `check_and_warmup_sections()` 推进截止时间戳。返回的 `stable_prefix` / `remainder` 送入 `TaggedMessage.cache_pos`，将 Anthropic 的 `cache_control` 断点钉在 `stable_prefix`。

**`<cwd_history>` 块（#610）：** 当 `completion.cwd_history_limit > 0` 时，从当前 cwd 下的命令中取最近 N 条（可按用户输入前缀过滤，不去重以保留命令序列），经 `format_cwd_history()` 渲染为 `<cwd_history>` 块，置于 `remainder` 之后并独占未缓存内容块，以保护 `stable_prefix` 的缓存命中。warmup 路径传 `None` 不发该块。`/context` 自动完成预览中也展示 `<cwd_history>`（a823a1e）。

### `SessionManager::store_pending_sample()`
存储一个 pending 补全采样。

**参数:**
- `sample`: `PendingSample` - 待采样数据

**用途:** 在 `handle_completion_request()` 获得 LLM 建议后调用

### `SessionManager::update_pending_sample_accepted()`
更新 pending sample 的 accepted 标志。

**参数:**
- `session_id`: `&str` - 会话ID
- `accepted`: `bool` - 补全是否被用户接受

**用途:** 当 `CompletionSummary` 消息到达时调用

### `EventDetector::new()`
创建新的事件检测器。

**参数:**
- `config`: `AutoTriggerConfig` - 自动触发配置

**返回:** `EventDetector` 实例

**用途:** 初始化事件检测器

### `EventDetector::check_output()`
检查输出数据是否匹配触发条件。

**参数:**
- `data`: `&[u8]` - 输出数据

**返回:** `Vec<DetectedEvent>`（检测到的事件列表）

**用途:** 检测stderr输出中的模式匹配事件

### `handle_message()`
处理来自客户端的消息。LLM 后端始终存在（不再使用 `Option` 包装），所有相关函数直接接收 `&Arc<MultiBackend>` 参数。

**参数:**
- `msg`: `Message` - 协议消息
- `mgr`: `Arc<SessionManager>` - 会话管理器
- `llm`: `&Arc<MultiBackend>` - LLM后端（始终存在）
- `task_mgr`: `&Arc<Mutex<TaskManager>>` - 任务管理器
- `conv_mgr`: `&Arc<ConversationManager>` - 对话管理器
- `plugin_mgr`: `&Arc<PluginManager>` - 插件管理器
- `pending_loops`: `&Arc<Mutex<HashMap<String, AgentLoopState>>>` - 暂停态循环映射

**返回:** `Vec<Message>`（响应消息列表，支持多消息流式响应）

**用途:** 分发处理不同类型的客户端消息，包括：
- `SessionStart/SessionEnd/SessionUpdate` - 会话生命周期
- `IoData` - I/O 数据记录
- `CommandComplete` - 命令完成 + KV cache 预热
- `Request` - LLM 查询或内部命令
- `CompletionRequest/CompletionSummary` - 补全请求和结果汇总
- `ChatStart/ChatMessage/ChatInterrupt` - 多轮聊天（支持工具使用）
- `ChatToolResult` - 客户端侧工具执行结果
- `ConfigQuery/ConfigUpdate` - 配置菜单查询和变更提交
- `UpdateCheck/UpdateRequest` - 客户端版本检查和更新包下载

**注意:** 返回值从单个 `Message` 改为 `Vec<Message>`，以支持智能体循环中的流式状态消息

### `handle_chat_message()`
处理聊天消息请求，初始化智能体循环。

**参数:**
- `cm`: `ChatMessage` - 聊天消息请求
- `mgr`: `&SessionManager` - 会话管理器
- `llm`: `&Arc<MultiBackend>` - LLM后端（始终存在）
- `conv_mgr`: `&Arc<ConversationManager>` - 对话管理器
- `plugin_mgr`: `&Arc<PluginManager>` - 插件管理器
- `pending_loops`: `&Arc<Mutex<HashMap<String, AgentLoopState>>>` - 暂停态循环映射

**返回:** `Vec<Message>` - 包含 ChatToolStatus、ChatToolCall 和/或 ChatResponse 的消息列表

**用途:** 构建初始 `AgentLoopState` 并调用 `run_agent_loop()`

### `run_agent_loop()`
智能体循环核心逻辑，被 `handle_chat_message()`（初始启动）和 `handle_tool_result()`（恢复）共同调用。

**流程:**
1. 每次迭代入口检查 `cancel_flag`，被设置时存储部分消息并调用 `update_thread_usage()` 退出
2. 使用 `state.effective_backend` 调用 LLM（保留线程级模型覆盖，避免恢复后退回默认后端）
3. 成功时更新用量：`state.last_response_usage` 覆盖为本次响应用量，`state.cumulative_usage` 累加；记录 `state.last_model`（通过 `chat_default_name()` 获取配置后端名）
4. 保留完整 assistant 消息块（包括 `ContentBlock::Thinking` 及其 `signature`），以正确顺序序列化为 JSON（thinking → text → tool_use）
5. 检查响应中的 `tool_use` 块
6. 区分 DaemonTool 和 ClientTool：
   - DaemonTool 直接执行，执行前后各发送一条 `ChatToolStatus`
   - 有 ClientTool 时暂停循环，调用 `persist_unsaved()` 保存进度，将 state 存入 `pending_agent_loops`，返回 `ChatToolCall` 消息；暂停前调用 `update_thread_usage()`
7. 全部为 DaemonTool 时继续循环
8. 无工具调用时存储消息、调用 `update_thread_usage()` 并返回最终响应（含 thinking 块时以内容数组存储，否则以纯字符串存储）；最终文本经 `thinking_to_markdown()` 将 `<thinking>` 块转换为 `# Thinking` markdown 区段
9. API 错误时：截断错误消息（最多 200 字符）、追加 `<event>api error</event>` 标记、持久化对话、保存用量后退出
10. 达到最大迭代次数时存储消息、保存用量并返回错误提示

### `handle_tool_result()`
处理客户端返回的工具执行结果，恢复暂停的智能体循环。

**参数:**
- `tr`: `ChatToolResult` - 工具执行结果

**流程:**
1. 从 `pending_agent_loops` 中查找对应的暂停态
2. 检查超时（30 分钟），超时时持久化已完成的工具结果和 "timed out" 标记后返回错误
3. 累积结果到 `completed_results`
4. **立即**通过 Formatter 格式化当前工具结果，生成增量 `ChatToolStatus` 更新消息（并行执行场景下每个工具完成时立即通知客户端，不等待其他工具）
5. 若仍有工具未完成，直接返回增量状态消息，继续等待
6. 所有工具完成后调用 `run_agent_loop()` 恢复循环，将增量消息前置于后续消息列表

### `update_thread_usage()`
将智能体循环的 token 用量持久化到线程元数据。在智能体循环的所有退出路径（正常完成、取消中断、API 错误、迭代耗尽）上调用。

**参数:**
- `conv_mgr`: `&ConversationManager` - 对话管理器
- `thread_id`: `&str` - 线程 ID
- `last_response`: `&Usage` - 最近一次 API 调用的 token 用量（存入 `ThreadMeta.usage_last`）
- `cumulative`: `&Usage` - 本次智能体循环的累计 token 用量（累加到 `ThreadMeta.usage_total`）
- `model`: `&str` - 配置后端名称（空字符串时跳过更新）

**模型切换重置机制:**
- 若 `model` 与 `ThreadMeta.last_model` 一致，`cumulative` 累加到已有的 `usage_total` 上
- 若 `model` 不同（切换了模型），`usage_total` 重置为本次 `cumulative`（从零开始计数）

### `format_thread_stats()`
聚合线程 token 用量统计，供 `__cmd:conversations stats`（`/thread stats`）命令使用。

**行为:**
- 若当前会话有活跃线程（通过 `ActiveThreads` 查找），只显示该线程的统计
- 否则显示所有线程的统计列表

**显示格式（每个线程）:**
- 标题行：相对时间、对话轮次数、线程摘要
- 用量行：model（配置后端名）、context（最近一次调用的 input+cache+output tokens）、total（累计 tokens）、cache 命中率

**缓存命中率公式:** `cache_read_input_tokens / (input_tokens + cache_read_input_tokens + cache_creation_input_tokens) * 100%`

**token 格式化:** `format_tokens()` 辅助函数将数值转换为 K/M 后缀（如 `1.5K`、`2.3M`）

### Thinking 标签处理（#527, #516）

三个函数处理 LLM 响应中 `<thinking>`/`<think>` 标签（仅匹配文本起始位置，避免误匹配）：
- `strip_thinking_block(text)` - 移除 thinking 块，仅保留 closing tag 之后的文本。用于 hourly_summary、daily_notes、thread_summary 等摘要任务
- `unwrap_thinking_tags(text)` - 剥离标签但保留 thinking 内容。用于智能体循环中间的 ChatToolStatus 文本转发
- `thinking_to_markdown(text)` - 将 thinking 块转换为 `# Thinking` / `# Response` markdown 区段。用于最终 ChatResponse

### `build_chat_setup()`
构建聊天所需的共享状态（工具列表和系统提示词），被 `handle_chat_message()` 和 `/template chat` 共同使用。

**返回:** `ChatSetup { command_query_tool, tools, system_prompt }`

### `handle_llm_request()`
处理LLM查询请求。

**参数:**
- `req`: `&Request` - 查询请求
- `mgr`: `&SessionManager` - 会话管理器
- `backend`: `&Arc<MultiBackend>` - LLM后端

**返回:** `Result<LlmResponse>`

**用途:** 构建上下文并调用LLM后端处理用户查询

### `handle_completion_request()`
处理自动补全请求。

**参数:**
- `req`: `&CompletionRequest` - 补全请求
- `mgr`: `&SessionManager` - 会话管理器
- `backend`: `&Arc<MultiBackend>` - LLM后端

**返回:** `Result<Vec<CompletionSuggestion>>`

**用途:** 为shell命令提供智能补全建议。处理完成后：
- 截断建议中的 `&&`（当用户输入不含 `&&` 时）
- 存储 pending sample 用于补全采样
- 禁用 thinking 模式（`enable_thinking: Some(false)`）

### `resolve_chat_context()`
为聊天请求构建上下文。

**参数:**
- `req`: `&Request` - 请求
- `mgr`: `&SessionManager` - 会话管理器
- `max_context_chars`: `Option<usize>` - 最大上下文字符数

**返回:** `Result<String>`

**用途:** 仅包含最近带输出的命令（不含完整历史），根据 `RequestScope` 支持单会话、所有会话或指定会话列表

### 全局代理支持

守护进程支持通过 `daemon.toml` 配置出站请求的 HTTP/HTTPS 代理：

```toml
proxy = "http://proxy.example.com:8080"
no_proxy = "localhost,127.0.0.1"
```

代理设置从 `DaemonConfig`（`opts.daemon_config`）中直接读取，在执行 DaemonTool 子进程时注入为环境变量（`HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY` 及小写变体）。LLM 后端 HTTP 客户端同样尊重这些环境变量（通过 `reqwest` 的代理支持）。

### UseCase路由

守护进程根据请求类型自动选择合适的LLM后端：
- **Chat**: 用户主动发起的聊天查询（`:` 前缀触发）
- **Completion**: 自动补全请求
- **Analysis**: 自动触发的错误分析
- **Task**: 用户 agent 定时任务执行（主 agent loop 与任务 session 压缩）

通过`LlmConfig.use_cases`映射配置不同use case使用不同后端，未配置时回退到全局默认后端。`task` use case 未配置时直接回退到 `llm.default`，不回退到 `chat`。

任务模型优先级：任务文件 `~/.omnish/tasks/<name>.toml` 的 `model` > `llm.use_cases.task` > `llm.default`。显式任务级 `model` 指向不存在的后端时，该次运行失败并写入 `status=error`、`stop_reason=model_error` 的运行日志；`llm.use_cases.task` 指向不可用后端时，构建 `MultiBackend` 会记录 warning 并回退到全局默认后端。

### KV Cache预热

守护进程支持在补全上下文前缀变化时主动预热LLM的KV cache：
- 检测补全上下文前缀（指令+历史命令部分）是否变化
- 前缀变化时发送预热请求（空输入），使LLM服务器预先缓存前缀对应的KV
- 后续补全请求仅变化末尾的用户输入行，实现高KV cache命中率
- 使用`prefix_match_ratio`日志监控命中率

### `parse_completion_suggestions()`
解析LLM返回的补全建议JSON。

**参数:**
- `content`: `&str` - LLM响应内容

**返回:** `Result<Vec<CompletionSuggestion>>`

**用途:** 从LLM响应中提取结构化的补全建议

## 使用示例

### 启动守护进程
```bash
# 使用默认配置启动
omnishd

# 指定socket路径
OMNISH_SOCKET=/tmp/my-omnish.sock omnishd

# 查看日志输出
RUST_LOG=debug omnishd
```

### 配置文件示例 (daemon.toml)
```toml
listen_addr = "~/.omnish/omnish.sock"

[llm]
default = "claude"

[llm.backends.claude]
backend_type = "anthropic"
model = "claude-3-haiku-20240307"
api_key_cmd = "pass show api/anthropic"
max_content_chars = 200000

[llm.auto_trigger]
on_nonzero_exit = true
on_stderr_patterns = ["error:", "fatal:", "not found"]
cooldown_seconds = 10

[llm.use_cases]
completion = "claude-haiku"
chat = "claude-sonnet"
task = "claude-sonnet"

[tasks.eviction]
session_evict_hours = 48

[tasks.daily_notes]
enabled = false
schedule = "0 10 0 * * *"

[tasks.disk_cleanup]
schedule = "0 0 */6 * * *"

[context.completion]
max_commands = 50
max_chars = 8000
```

### 程序化使用示例
```rust
use omnish_daemon::session_mgr::SessionManager;
use std::sync::Arc;
use std::path::PathBuf;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // 创建会话管理器
    let store_dir = PathBuf::from("~/.omnish");
    let session_mgr = Arc::new(SessionManager::new(store_dir, Default::default()));

    // 加载现有会话
    let count = session_mgr.load_existing().await?;
    println!("Loaded {} existing sessions", count);

    // 注册新会话
    session_mgr.register(
        "session-123",
        None,
        std::collections::HashMap::new(),
    ).await?;

    // 写入I/O数据
    session_mgr.write_io(
        "session-123",
        1000,
        0,  // 0 = 输入
        b"ls -la\n",
    ).await?;

    Ok(())
}
```

### 消息处理流程
```
客户端连接 → 发送SessionStart → 守护进程注册会话
客户端输入 → 发送IoData(Input) → 守护进程记录到流文件
命令执行 → 发送CommandComplete → 守护进程保存命令记录 + flush pending sample + 触发KV cache预热
用户查询 → 发送Request → 守护进程调用LLM后端 → 返回Response
自动补全 → 发送CompletionRequest → 守护进程生成建议 + 存储pending sample → 返回CompletionResponse
补全结果 → 发送CompletionSummary → 守护进程更新pending sample的accepted标志
聊天开始 → 发送ChatStart → 守护进程创建/恢复线程 → 返回ChatReady
聊天消息 → 发送ChatMessage → 守护进程进入智能体循环:
  1. 构建 ChatSetup（CommandQueryTool + 插件工具 + 系统提示词）
  2. 附加 system-reminder（时间/cwd/Git/平台/最近5条命令）到系统提示词
  3. 加载对话历史 + 工具定义
  4. 调用 LLM（启用 thinking，传递工具定义）
  5. DaemonTool 直接执行 / ClientTool 持久化进度后转发 ChatToolCall
  6. 等待 ChatToolResult（所有工具完成后恢复循环）
  7. 循环直到获得最终文本响应（最多 100 次迭代）
  8. 存储所有消息 → 返回 ChatResponse
工具结果 → 发送ChatToolResult → 守护进程累积结果 → 全部完成时恢复智能体循环
聊天中断 → 发送ChatInterrupt → 守护进程存储部分结果 + 保存用量 + 清理暂停态
客户端断开 → 发送SessionEnd → 守护进程标记会话结束 + flush pending sample
配置查询 → 发送ConfigQuery → 守护进程构建配置项列表 → 返回ConfigResponse
配置变更 → 发送ConfigUpdate → 守护进程写入daemon.toml + 重载配置 → 返回ConfigUpdateResult
版本检查 → 发送UpdateCheck → 守护进程检查UpdateCache → 返回UpdateInfo
更新下载 → 发送UpdateRequest → 守护进程流式传输UpdateChunk（64KB分块）
```

## 依赖关系

### 内部依赖
- `omnish-common`: 配置加载
- `omnish-protocol`: 消息协议定义（含 `ChatToolCall`/`ChatToolResult` 消息类型）
- `omnish-transport`: RPC传输层
- `omnish-store`: 会话和命令存储、补全采样存储
- `omnish-context`: 上下文构建
- `omnish-llm`: LLM后端集成、PromptManager、工具定义
- `omnish-plugin`: 工具实现（bash/read/read_image/edit/write/glob/grep）、Landlock 沙箱

### 外部依赖
- `tokio`: 异步运行时
- `anyhow`: 错误处理
- `tracing`: 结构化日志
- `serde`: 序列化/反序列化
- `chrono`: 时间处理
- `tokio-cron-scheduler`: 定时任务调度
- `uuid`: 对话线程ID生成
- `nix`: inotify 文件监视（Linux）
- `landlock`: 文件系统沙箱（通过 `omnish-plugin`，Linux）

## 数据持久化

### 会话目录结构
```
~/.omnish/
├── sessions/
│   ├── 2026-02-24T10-30-00Z_session-abc123/
│   │   ├── meta.json          # 会话元数据
│   │   ├── commands.json      # 命令记录
│   │   └── stream.bin         # 二进制I/O流数据
│   └── 2026-02-24T11-15-00Z_session-def456/
│       ├── meta.json
│       ├── commands.json
│       └── stream.bin
├── threads/
│   ├── a1b2c3d4-...-uuid1.jsonl        # 对话线程（每行一个原始 JSON 消息）
│   ├── a1b2c3d4-...-uuid1.meta.json    # 线程元数据（host/cwd/summary/model）
│   └── e5f6g7h8-...-uuid2.jsonl
├── plugins/
│   ├── builtin/
│   │   ├── tool.json               # 内置工具定义（每次启动覆盖）
│   │   ├── tool.override.json      # 用户自定义工具描述覆盖（可选）
│   │   └── tool.override.json.example
│   └── <external_plugin>/
│       ├── tool.json               # 外部插件工具定义
│       └── tool.override.json      # 外部插件描述覆盖（可选）
├── prompts/
│   ├── chat.json                   # 聊天系统提示词（每次启动覆盖）
│   ├── chat.override.json          # 用户自定义聊天提示词覆盖（可选）
│   └── chat.override.json.example
├── logs/
│   ├── completions/           # 补全记录（JSONL）
│   ├── sessions/              # 会话更新记录（JSONL）
│   ├── samples/               # 补全采样数据（JSONL）
│   └── daemon.log.YYYY-MM-DD  # 每日轮转的守护进程日志
├── updates/
│   ├── linux-x86_64/
│   │   └── omnish-0.9.0-linux-x86_64.tar.gz   # 缓存的更新包
│   └── macos-aarch64/
│       └── omnish-0.9.0-macos-aarch64.tar.gz
└── notes/
    ├── 2026-02-24.md          # 日报
    └── hourly/
        └── 2026-02-24/
            └── 14.md          # 14点摘要
```

### 文件格式说明
- `meta.json`: JSON格式的会话元数据（ID、时间戳、属性等）
- `commands.json`: JSON数组格式的命令记录
- `stream.bin`: 二进制格式的I/O流数据，包含时间戳、方向和原始字节
- `*.jsonl`（threads/）: 每行一个原始 JSON 消息，保留完整的 LLM API 格式（包括 tool_use、tool_result、thinking 等复杂内容块）。用户消息以纯查询文本存储（system-reminder 已移至系统提示词）。
- `*.meta.json`（threads/）: 线程元数据（ThreadMeta），含 host/cwd/summary/summary_rounds/model/system_reminder/usage_last/usage_total/last_model 字段。
- `*.jsonl`（logs/samples/）: 每行一个 `CompletionSample` JSON对象
- `tool.json`: 插件工具定义文件，包含 `plugin_type` 和工具列表
- `tool.override.json`: 用户自定义工具描述覆盖
- `chat.json`: 聊天系统提示词片段数组
- `chat.override.json`: 用户自定义聊天提示词覆盖

## LLM 调用池（`llm_pool`，#685）

守护进程所有 LLM 请求统一经 `llm_pool` 发出，不再直接调用 `backend.complete()`。

- **动机**：像 `/resume ?` 这种会扇出的功能（把大线程集拆成多个请求），若不加约束会同时打出任意多个请求，既容易触发服务商限流，成本也随语料规模线性增长。
- **上限**：`MAX_CONCURRENT_LLM_CALLS = 16`，由进程级信号量实现，因此并发上限是**守护进程的属性**而非某个功能的属性；调用方只描述要发什么，不决定能同时跑几个。
- **API**：
  - `complete(backend, req)` - `backend.complete()` 的直接替代，保持调用方原有的错误处理与超时策略，只增加排队
  - `complete_one(backend, req, timeout)` - 带超时，返回 `LlmOutcome`（`Ok` / `Failed` / `TimedOut`）
  - `complete_within(backend, req, timeout)` - 带超时，**排队时间也计入**，超时返回 `timed out after Ns` 错误。用于结果过时即无用的请求，超时会丢弃请求（中断 HTTP 调用并释放 permit）
  - `complete_all(backend, requests, timeout)` - 批量并发，**按请求顺序**返回结果，便于把结果与请求对应
- **超时与排队分离**：`complete_one` / `complete_all` 的 permit 在超时计时**之前**获取，因此 `timeout` 只约束调用本身，不会把排队时间算到请求头上。
- **补全与 KV 预热的短超时**：补全用 `complete_within(.., COMPLETION_TIMEOUT = 10s)`，补全的 KV cache 预热用 `KV_WARMUP_TIMEOUT = 30s`。起因：上游（DeepSeek 经 litellm）排队约 900 秒时，补全请求每个占 permit 10 到 15 分钟，仅补全就占满 16 个 permit，所有聊天、thread_summary、compact 都排在后面无法进行。补全结果几秒后即过时，超时放弃没有损失
- **已接入的调用点**：chat 智能体循环、补全、`handle_llm_request`、工具结果摘要、KV cache 预热、thread_summary、hourly_summary、daily_notes、`/resume ?` 搜索。

## 并发与锁设计

### RwLock 分层
守护进程使用 `tokio::sync::RwLock` 替代 `Mutex` 管理会话状态，允许多个客户端并行读取会话数据：

- `sessions: RwLock<HashMap<...>>` - 顶层会话映射表，大多数操作仅需读锁
- `Session.meta: RwLock<SessionMeta>` - 会话元数据，读多写少
- `Session.commands: RwLock<Vec<CommandRecord>>` - 命令列表，读多写少
- `Session.stream_writer: Mutex<StreamWriterState>` - 流写入器，独占写入
- `Session.pending_sample: Mutex<Option<PendingSample>>` - 采样状态，短暂持有
- `PluginManager.prompt_cache: std::sync::RwLock<PromptCache>` - 工具描述缓存，读多写少
- `pending_agent_loops: tokio::sync::Mutex<HashMap<...>>` - 暂停态循环映射，短暂持有
- `sandbox_rules: Arc<RwLock<HashMap<String, Vec<PermitRule>>>>` - 沙箱许可规则，热重载时原子替换

### 锁争用修复
- `evict_inactive()`: 两阶段操作 - 先在读锁下扫描候选者，再切换为写锁移除，避免长时间持有写锁
- `cleanup_expired_dirs()`: 先在短暂读锁下快照已加载的会话ID，释放后再进行磁盘I/O，避免读锁持有期间执行文件系统操作导致其他客户端阻塞
- `load_existing()`: 加载完成后显式 `drop(sessions)` 释放写锁，再调用 `cleanup_expired_dirs()`，避免死锁

## 错误处理

守护进程采用以下错误处理策略：
1. **会话级别错误**: 单个会话的错误不会影响其他会话
2. **LLM后端错误**: LLM后端不可用时，查询返回错误信息但不崩溃
3. **存储错误**: 文件系统错误会记录警告但尝试继续运行
4. **网络错误**: 客户端连接错误自动恢复，不影响服务
5. **插件加载错误**: 格式错误的 `tool.json` 跳过并记录警告，不影响其他插件
6. **工具名冲突**: 重复的工具名跳过并记录警告

## 性能考虑

1. **内存使用**: 活跃会话数据常驻内存，历史会话按需加载
2. **并发控制**: 使用`tokio::sync::RwLock`保护会话状态，允许并发读取
3. **I/O优化**: 流数据使用二进制格式，批量写入
4. **上下文构建**: 按需构建上下文，避免不必要的计算
5. **对话缓存**: 对话线程启动时全量加载到内存，后续读取零磁盘I/O
6. **日志抑制**: 过滤 rustls 的 debug 日志（`rustls=off` 指令），防止日志洪泛
7. **工作线程**: 上限 30 个 tokio 工作线程（`available_parallelism().min(30)`）
8. **工具索引**: `PluginManager` 使用 `HashMap<String, (usize, usize)>` 实现 O(1) 工具查找

## 内部命令

守护进程支持`__cmd:`前缀的内部命令请求，所有命令响应以 JSON 格式返回（包含 `"display"` 字段用于终端展示，部分命令附加结构化数据字段）：

- `__cmd:context [template]` - 获取LLM上下文（支持`completion`、`chat`、`daily-notes`、`hourly-notes`等模板名）
- `__cmd:context chat` - 显示当前的 system-reminder（时间/cwd/命令等环境信息）
- `__cmd:context chat:<thread_id>` - 获取指定聊天线程的对话上下文 + system-reminder
- `__cmd:template [name]` - 查看实际的 LLM 提示词模板（通过 `build_chat_setup()` 构建，显示实际的工具定义和插件工具）
  - 支持参数：`chat`、`auto-complete`、`daily-notes`、`hourly-notes`
  - 聊天模板包含实际注册的工具定义（来自 `PluginManager`）
- `__cmd:sessions` - 列出所有活跃会话
- `__cmd:session` - 显示当前会话调试信息
- `__cmd:daemon` - 显示守护进程版本号及当前定时任务列表（等同于 `/debug daemon`）
- `__cmd:conversations` / `__cmd:conversations N` - 列出聊天对话，默认仅返回 20 条最近线程并在截断时给出总数提示，支持 `__cmd:conversations N` 显式请求更多；含 `thread_ids` 数组，按修改时间降序排列，显示相对时间（如 "12s ago"、"1h ago"）、交换次数、最后问题
- `__cmd:conversations search <description>` - `/resume ?` 的 LLM 语义搜索：把所有线程的 id、标题（`ThreadMeta.summary`）与用户提问（每条最多 3 行、每行 200 字符）送给 LLM 判断相关性，返回 LLM 排序的匹配线程。请求超过 `RESUME_SEARCH_MAX_REQUEST_CHARS`（50k 字符）时拆成多个 `<threads>` 请求（`build_search_chunks`）。该上限是**软限制**：整条线程不拆分，累加到超出预算才开新块，因此单条线程始终完整出现在同一个请求里（单条线程本身超预算时，该块允许溢出，由后端 `max_content_chars` 兜底）。不拆线程是为了让每个请求都基于完整视图打分，否则同一线程会被两个请求各按半份内容打分，合并时无从判断该信任哪个，经 `llm_pool` **并发**调用 LLM（全局上限 16），合并去重后按 LLM 返回的**相关性分数**全局排序；用户描述先截断到 500 字符（`RESUME_SEARCH_MAX_DESCRIPTION_CHARS`，它会被复制进每个请求）；每个请求独立 45s 超时，日志记录线程数、请求数与每请求字符/字节数（#685）
- **跨块相关性排序（#685）**：拆分后每个请求只看得到自己那批线程，若直接按请求顺序拼接，结果实际是「按新旧分桶、桶内才按相关性」，而非全局相关性。因此 prompt 要求为每条返回 `score`（0.0-1.0）并明确**按绝对刻度、独立于同批其它线程**打分（给出 1.0/0.7/0.4/0.2 锚点），合并后按分数**稳定排序**：分数相同时保留原顺序（块顺序即时间倒序，块内为 LLM 自身排序）。`score` 缺失或无法解析时回落到 `RESUME_SEARCH_DEFAULT_SCORE`（0.5，居中，既不置顶也不沉底）；该字段用 `serde_json::Value` 接收再强制转换，容忍模型把数字写成字符串（严格类型会导致整个数组解析失败、该块的匹配全部丢失）
- `__cmd:resume` - 恢复最近的对话（等同于 `__cmd:resume 1`），返回结构化历史（`history` 数组含 `user_input`、`llm_text`、`tool_status`、`response`、`separator` 类型条目）及 `thread_id`
- `__cmd:resume N` - 按索引恢复指定对话（1-based），返回结构化历史及 `thread_id`
- `__cmd:resume_tid <thread_id>` - 按线程 ID 恢复对话（跨删除操作稳定），返回结构化历史
- `__cmd:conversations stats` - 显示线程 token 用量统计（`/thread stats`）：当前活跃线程仅显示自身，无活跃线程时显示全部。每个线程显示模型名、context tokens（最近一次调用）、total tokens（累计）、cache 命中率、`sandbox: off`（若该线程已通过 `/thread sandbox off` 关闭沙箱）
- `__cmd:thread sandbox[ on|off]:<thread_id>` - 切换线程级沙箱覆盖，无参数返回当前状态；写入 `ThreadMeta.sandbox_disabled` 并持久化
- `__cmd:conversations del <thread_id>` - 按线程 ID 删除对话，返回 `deleted_thread_id`
- `__cmd:models [thread_id]` - 列出所有可用后端（含 `name`、`model`、`selected` 字段），可选传入线程 ID 以显示该线程的当前模型选择
- `__cmd:tasks [disable <name>]` - 查看或管理定时任务
- `__cmd:debug commands [N]` - 显示最近 N 条（默认 30）shell 命令历史（完整格式，含参数）
- `__cmd:debug command <seq>` - 显示指定序号命令的完整详情和输出（通过 `CommandQueryTool::get_command_detail(seq)` 获取）
- `__cmd:compact full:<tid>` (#687) - 完整上下文压缩（`full_compact_thread`），返回活动窗口压缩前后字符数及缩减百分比
- `__cmd:compact:<tid>` (#641) - mini 压缩（非破坏式，只记录边界）：截断当前线程发给 LLM 的历史中体积庞大的 `tool_result` 块（`ConversationManager::compact_thread`），返回压缩前后**整体**消息字符数及缩减百分比（`format_count` 统一格式化），而非仅被改动的块；无活跃线程或无可压缩内容时给出相应提示。该载荷格式早于 #687，保持 mini 语义，旧客户端行为不变

这些命令由客户端的`/`命令转发，通过`handle_builtin_command()`函数处理。

## 更新历史

### 2026-04-09（12个commit自b663b65起）

**守护进程到客户端配置推送 (#490):**
- 新增 `ConfigClient` 消息和 `PushRegistry` 推送机制，守护进程主动将客户端配置（命令前缀、补全开关、ghost 超时等）推送到所有连接的客户端
- 配置变更时通过 `ConfigWatcher` 检测并广播更新

**ConfigMap 默认值层 (#490):**
- `ConfigMap` 新增 `defaults` 层，任务默认值通过 `inject_task_defaults()` 注入而非硬编码在访问方法中
- 各任务（eviction、hourly_summary、daily_notes、disk_cleanup、auto_update、thread_summary）的默认值统一管理

**代理配置重构:**
- `proxy`/`no_proxy` 从顶层字段迁移到 `[proxy]` 配置节（`ProxyConfig` 结构）
- 向后兼容：旧版顶层 `proxy = "..."` 和 `no_proxy = "..."` 格式自动迁移

**定时任务改进:**
- 支持标准 Linux 5 字段 cron 格式（分 时 日 月 周），自动转换为 6 字段格式（补全秒字段）(#493)
- auto_update 任务默认 `check_url` 设为 GitHub releases API

**其他改进:**
- `/test disconnect` 命令：daemon 延迟断开连接用于测试客户端断线恢复 (#495)
- Menu widget 支持 Label 非交互式项目类型
- 配置 UI 中 backend_type 值统一为 `openai-compat`（连字符）(#499)

### 2026-03-30

**SharedLlmBackend 与热重载：**
- `DaemonServer.llm_backend` 从 `Option<Arc<dyn LlmBackend>>` 改为 `SharedLlmBackend`（`Arc<RwLock<Arc<MultiBackend>>>`），LLM 后端始终存在，创建失败时回退到 `UnavailableBackend`
- 新增 LLM 后端热重载：后台任务订阅 `ConfigSection::Llm`，配置变更时重建 MultiBackend 并原子替换；失败时保留当前后端
- 所有 `if let Some(ref backend) = llm` / `llm.is_some()` 模式替换为直接使用 `&Arc<MultiBackend>`
- `handle_message` 每次请求通过 `llm_holder.read().unwrap().clone()` 获取当前后端

**动态 chat_model_name：**
- 移除 `DaemonServer` 的静态 `chat_model_name` 字段
- 在 `handle_message` 中动态计算：`llm.model_name_for_use_case(UseCase::Chat)`，"unavailable" 时返回 None

**system-reminder 移至系统提示词：**
- system-reminder 不再附加到用户消息，改为附加到系统提示词：`format!("{}\n\n{}", system_prompt, reminder)`
- 用户消息只包含纯查询文本
- `ThreadMeta` 新增 `system_reminder: Option<String>` 字段用于变更检测

**persist_unsaved() 辅助函数：**
- 新增 `persist_unsaved()` 函数替代 5+ 处手动消息持久化代码
- `AgentLoopState.prior_len` 重命名为 `saved_up_to`，语义为已持久化的消息索引，每次中间持久化后前进

**超时与暂停前持久化：**
- 超时时持久化已完成的工具结果和 "timed out" 标记，更新错误消息提示用户进度已保存
- 客户端工具暂停前调用 `persist_unsaved()` 保存累积消息，防止断连或重启导致数据丢失

**日报简化：**
- `generate_daily_note` 完全依赖小时摘要，不再收集原始命令和对话数据
- 输出格式简化为 `# {date} 工作日报\n\n{llm_summary}\n`

**小时摘要改进：**
- 输出新增三个分节：`## 命令记录`、`## 会话记录`、`## 工作总结`

**SharedLlmBackend 全面使用：**
- `daily_notes.rs`、`hourly_summary.rs`、`thread_summary.rs` 均使用 `SharedLlmBackend` 和 `max_content_chars()` 替代旧的 `max_content_chars_for_use_case`

**ConfigWatcher 增强：**
- 新增 `WATCHED_SECTIONS` 常量（`[Sandbox, Llm]`），`reload()` 遍历该列表进行差异检测
- Llm 节点差异检测：对比 `llm`、`proxy`、`no_proxy` 字段
- 新增 `ConfigSection::from_toml_key()` 测试辅助函数

**配置菜单增强：**
- 后端按名称排序确保 UI 一致
- 每个后端新增 `use_proxy`（Toggle）和 `context_window`（TextInput）配置项
- `handle_add_backend` 自动将纯 `api_key` 输入转换为 `api_key_cmd = "echo {key}"`
- `apply_config_changes` 对 `.use_proxy` 结尾的路径自动推断为 toggle 类型

### 2026-04-02

**ScheduledTask trait 与 TaskManager 热重载：**
- 新增 `ScheduledTask` trait（`name()`/`schedule()`/`enabled()`/`create_job()`），所有 6 个内置任务（eviction/hourly_summary/daily_notes/disk_cleanup/thread_summary/auto_update）均实现此 trait
- 任务配置使用 `ConfigMap`（`HashMap<String, toml::Value>` 包装）带硬编码默认值
- `create_all_tasks(config: &TasksConfig)` 工厂函数从配置创建全部任务实例
- `TaskManager::reload()` 增量更新：仅移除/重建 schedule 或 enabled 变化的任务，未变化的保持调度位置
- ConfigWatcher 新增 `ConfigSection::Tasks` 订阅触发热重载
- `TaskContext`/`DaemonContext` 结构封装共享上下文

**PluginManager 热重载：**
- ConfigWatcher 新增 `ConfigSection::Plugins` 订阅
- `reload_plugins(new_config, registry)` 处理插件动态启用/禁用
- 新增 `config_params` 字段：插件在 `tool.json` 中声明可配置参数（`ConfigParam`），通过 `PluginConfigMeta` 暴露给配置系统
- 新增 `enabled` 标志：每个非 builtin 插件可通过 `[plugins.<name>] enabled = false` 禁用
- 所有集合（plugins/tool_index）改为 `RwLock` 以支持运行时重载

**ToolRegistry 热重载：**
- 新增 `unregister_by_plugin(plugin_name)` 方法，移除指定插件的所有工具/定义/覆盖
- 插件禁用/启用时由 `PluginManager::reload_plugins()` 调用

**ConfigWatcher 增强：**
- `WATCHED_SECTIONS` 扩展为 `[Sandbox, Llm, Plugins, Tasks]`
- 新增 Plugins/Tasks 节点差异检测
- FileWatcher inotify 事件移除 `IN_CREATE`，仅保留 `IN_CLOSE_WRITE | IN_MOVED_TO`，防止编辑器写入临时文件时触发虚假重载

**ConfigSchema 增强：**
- 动态生成插件配置项：`plugins.<name>.enabled`（Toggle）+ `plugins.<name>.<param>`（TextInput）
- 支持点分隔的后端名（如 `provider.model`）
- `apply_config_changes` 对 `plugins.<name>.enabled` 路径自动推断为 toggle 类型

**LLM 工具结果摘要化：**
- 插件子进程返回 `needs_summarization: true` 时，守护进程使用 `UseCase::Summarize` 后端对结果进行 LLM 摘要
- `ToolMeta`/`ToolEntry` 新增 `summarization_prompt` 字段
- `summarize_tool_result()` 函数：按 `max_content_chars` 截断后调用 LLM
- `merge_tool_params()` 函数：将插件 config_params 浅合并到工具调用 input

**web_search / web_fetch 内置插件：**
- `web_search` 支持 `provider = "deepseek"` 和 `provider = "brave"`；`web_fetch` 支持 `provider = "deepseek"` 和 `provider = "jina"`
- 新安装由 setup 流程显式写入 `provider = "deepseek"`；旧配置缺少 `provider` 时保持兼容：`web_search` 默认 Brave，`web_fetch` 默认 Jina
- 安装向导和 `/config` 对 provider 做去空白、转小写和支持值校验；主动切换服务时清除旧的 `api_key` 和自定义 `base_url`，旧配置补齐原默认 provider 时保留已有配置
- 插件 setup 向导按所选服务显示对应密钥提示，`secret` 参数使用无回显输入并在确认信息中脱敏；通过 `omnish-daemon --plugin-config-read/write` 以 `toml_edit` 语义按键读写插件段，保留其他字段/类型/注释并在校验通过后原子替换；读取返回配置内容哈希版本，写入在目标锁内校验版本，冲突时拒绝覆盖；向导仅在 `--version` 输出包含 `plugin-config-edit` 标记时调用该入口，并通过 stdin 传递密钥与更新内容
- `ConfigUpdate` 对 `daemon.toml` 的保存使用目标文件锁和同目录 `StagedConfig` 暂存副本：整批修改、完整配置校验、提交均成功后才更新内存，失败时保留原文件与内存配置
- DeepSeek provider 使用 `Authorization: Bearer <api_key>` 调用 `https://api.deepseek.com/v1/tools/search` 和 `/v1/tools/fetch`；可通过 `base_url` 覆盖对应 provider 端点
- 旧用户继续使用 Brave Search / Jina Reader 时无需迁移 provider；Brave/Jina 的密钥不会自动兼容 DeepSeek，切换 provider 时不要复用旧 key
- 包含可执行脚本和外部格式化器，`web_fetch` 通过 `needs_summarization` 标志触发 LLM 摘要化

**ConversationManager 孤立 tool_use 消毒：**
- `sanitize_orphaned_tool_use()` 在启动加载时扫描线程，为缺少匹配 tool_result 的 tool_use 注入合成错误 tool_result，防止 API 拒绝
- 运行时不执行消毒（尾部孤立 tool_use 表示工具正在执行中）

**Agent Loop 清理：**
- 移除冗余的 600 秒超时（与 per-iteration 超时重复）
- pending agent loop 清理超时从 120 秒延长到 30 分钟

**Vendor extra 字段保留：**
- `content_block_to_json()` 序列化 ToolUse 块时保留 `ToolCall.extra` 中的供应商特定字段（如 Gemini `thought_signature`）

**system-reminder 精简：**
- 聊天模式下不再包含最近命令列表（最近命令仅在补全上下文中包含）
- `build_system_reminder()` 移至 `CommandQueryTool`，新增 `include_commands` 参数控制

**ChatInterrupt 简化：**
- 移除运行时注入 phantom interrupt tool_result 的消毒逻辑

**hourly_summary 调度变更：**
- 默认 schedule 从每小时改为每 4 小时（`0 0 */4 * * *`）
- 午夜执行时保存为前一天的 `24.md`
- 移除 `schedule_hour` 和 `periodic_summary` 配置项

**daily_notes 调度变更：**
- 默认 schedule 改为每天 00:10（`0 10 0 * * *`），默认不启用

**proxy/no_proxy 简化：**
- 从 `ServerOpts` 中移除，改为从 `opts.daemon_config` 直接读取

**Dead code 清理：**
- 移除 ~300 行未使用的 SessionManager 方法（`get_hourly_summary_config()`、`build_hourly_summary_context()`、`get_daily_summary_config()`、`build_daily_summary_context()`）

### 2026-04-16 至 04-17 - 缓存提示后端无关化与补全提示词三层切分（#550）

**主要变更:**

1. **补全路径改用三层可缓存结构** (commit 72caf67, 5600f17):
   - `try_warmup_kv_cache()` 与 `handle_completion_request()` 改用 `build_completion_parts(input, cursor_pos)` 获取 `(system_prompt, user_input)` 两段
   - `LlmRequest.system_prompt` 传 `CachedText { text: system_prompt, cache: CacheHint::Long }`（1h TTL，供相邻补全复用静态指令）
   - `LlmRequest.context` 承载命令历史，Anthropic 后端在单轮 completion 分支内将其作为带 `cache_control: ephemeral` 的 user content block 发送
   - `LlmRequest.query` 承载变化的当前输入，不打缓存标记

2. **Chat agent 循环缓存策略** (commit 5600f17):
   - 新增守护进程内辅助函数 `mark_chat_message_hints(messages)`：每轮 LLM 调用前先将 `extra_messages` 所有 hint 重置为 None，再将末尾两条标记为 `CacheHint::Long`
   - 每轮 agent 循环迭代前调用一次，使新追加的 tool_use/tool_result 消息自动滚动进入缓存窗口，同时避免累积超过 Anthropic 的 4 断点预算
   - `full_system_prompt` 以 `CachedText { text, cache: CacheHint::Long }` 装入 `system_prompt`
   - `extra_messages` 全面改用 `Vec<TaggedMessage>`，所有 push 点（初始用户消息、assistant 响应、tool_result、恢复线程消息等）统一封装为 `TaggedMessage { content, cache: CacheHint::None }`，仅靠 `mark_chat_message_hints` 集中打标
   - 线程持久化时用 `msg.content.clone()` 还原原始 JSON，不泄露 hint 到磁盘
   - 移除调用方对已废弃 `LlmRequest.conversation` 字段的引用（daily_notes、hourly_summary、thread_summary、plugin、tool_registry、command_query 等）

3. **新增 chat cache hints 测试** (commit 5600f17):
   - `omnish-daemon/tests/chat_cache_hints_test.rs`：验证 `mark_chat_message_hints` 在 agent 循环中保持"系统提示 + 最后 2 条"的 Long 标记

### 2026-04-22 - `/thread rename` 支持

**主要变更:**

1. **ThreadMeta 新增 `title_override`** (commit f1c08c3, #580):
   - 用户通过 `/thread rename <name>` 设置永久标题，优先级高于 LLM 派生的 `title_word`，summary 循环不会清除
   - 新增 `effective_title_label()` helper 返回有效标签
   - `build_resumed_chat_ready` 与 `__cmd:thread rename` handler 使用 effective_label 让 tmux 重命名后立即生效
   - 通过 `update_meta` helper 原子写入

### 2026-04-23 - 插件包同步、补全 JSON 严格化、thread_summary 元数据安全（多 PR）

**主要变更:**

1. **守护进程侧插件包打包** (commit 5fd9874 / 2a1a0c6 / 523d786 / c2a5526 / 1d33a36, #588):
   - 新增 `plugin_bundle` 模块，构建 `~/.omnish/plugins/` 的确定性 gzip tar；后续将打包逻辑迁移到 omnish-common，`PluginBundler` 改为带缓存的状态封装
   - 文件权限归一化（目录与可执行 0755，数据 0644）、mtime 固定，相同输入产生相同 checksum
   - 协议新增 `PluginSyncCheck`/`PluginSyncInfo`/`PluginSyncRequest`，复用 `UpdateChunk` 流式传输 tarball
   - `server.rs` 抽出 `stream_chunks` 共享 helper（generic over `AsyncRead`），既被 `handle_update_request` 文件路径也被 `handle_plugin_sync_request` 内存字节 (`&[u8]`) 复用，统一 chunk 发射循环、`send_update_error`、done 标记
   - 重打从 ad-hoc spawn 循环迁移为 `PluginBundleTask` 正式 `ScheduledTask`
   - **陈旧缓存竞态修复**：`PluginSyncCheck` handler 在客户端 checksum 与缓存不一致时先 `rebuild` 再回答；单一 `rebuild()` 入口由 `Mutex<()>` 串行化 + 500ms 合并窗口去重，消除 daemon 重建 5 分钟内客户端 poll 触发对手户本地编辑的镜像下载倒退
2. **补全 JSON 严格化** (commit 9c89b6f, #586):
   - 补全响应解析丢弃 plaintext fallback，只接受两种文档化 JSON 数组形态；错误形 JSON 对象（如 `{"error": ..., "command": "exit"}`）不再被解读为建议
3. **`thread_summary` 元数据并发安全** (commit 0dae3a8, #587):
   - 加入 `ConversationManager::update_meta(tid, |m| ...)` 原子读改写 helper，避免 `thread_summary` 在 ~1s LLM 调用期间的 stale clone 覆盖并发 `/thread sandbox off` 等修改
   - `thread_summary` 的 save 路径改为仅 patch 自身字段（`summary`、`summary_rounds`、`title_word`）于最新 disk meta；`set_sandbox_disabled` / `set_title_override` 同步迁移
4. **`/resume` 跨主机与上限改造** (commit a350816, #583/#584):
   - `conversations` 子命令支持组合 token：`all`、`current_host`、数字 limit；存在 `current_host` 时解析会话 hostname 并按 `ThreadMeta.host` 过滤
   - `/resume` 默认按当前主机过滤无上限；`/resume all` 跨主机无上限；`/resume N` 索引上次 fetch 缓存

### 2026-04-23 至 04-24 - URL/本地包安装插件、deploy 通知定向、插件子目录热增删（多 PR）

**主要变更:**

1. **URL/本地 tar.gz 安装插件** (commit c000c66, #589):
   - `Plugins` 菜单顶部 `Install plugin` 表单：用户输入 URL（http/https）或本地路径，守护进程异步下载、校验、合并到 `~/.omnish/plugins/<name>/` 并通过 `NoticePush` 反馈
   - 包契约：恰好一个顶级目录（dotfile 忽略），含 `tool.json`；10 MiB 压缩大小上限；合并为 rsync 风格保留目的端独有文件
   - 协议 `NoticePush` 新增 `kind: Option<String>` 标签；客户端 `pending_notices::expect(handler_name, 90s)` 注册期望后按 kind consume
   - `apply_config_changes` 返回 `ConfigSideEffects { deploy_targets, plugin_installs }`，server 主循环在 TOML 写入后扇出 deploy 与 install 任务
   - 协议 v22；MIN_COMPATIBLE_VERSION 保持 14，旧客户端会静默丢弃新 daemon 的 NoticePush 帧
2. **Deploy 通知定向** (commit cac6dcf):
   - `deploy.rs` 不再无差别广播 `NoticePush`，`spawn_deploy` 通过 `ConfigSideEffects.deploy_targets` 携带的 handler 名（`add_client` / `deploy_client`）作为 kind 传出，与初始者的 `expect` 匹配
3. **插件子目录热增删自动激活** (commit f005248, #593):
   - `FileWatcher` 目录监视新增 `IN_CREATE`/`IN_DELETE`/`IN_MOVED_FROM`，新增 `PluginManager::rescan` 调和 on-disk 子目录与内存插件列表
   - `reload_plugins` 折入 `rescan`，统一 daemon.toml 事件路径与文件系统事件路径
   - `rescan` 早退保护：`read_dir` 失败时不批量卸载已加载插件；新插件 slot 在工具注册前 push，避免 `plugin_idx` 依赖 insert/push 顺序
   - `file_watcher` 模块移至 library，使 `PluginManager` 可引用

### 2026-04-25 - per-thread generation token、中断 thinking 契约保留

**主要变更:**

1. **per-thread generation token** (commit 12ab6c8):
   - 用户中断 tool 执行后立即发送新 `ChatMessage`，`ChatToolResult` / `ChatInterrupt` / `ChatMessage` 各自在独立 tokio 任务（每消息 spawn），旧 agent loop 与新 `handle_chat_message` 竞速同一线程文件，旧 loop 的 cancelled 路径写入真实 tool_result 而新 loop 已注入合成 tool_result，产生重复 `tool_use_id` API 拒绝
   - `ConversationManager` 维护 per-thread 单调 generation token，每次 `ChatMessage` 自增；`AgentLoopState` 启动时捕获值；每个磁盘写或客户端发送点先 `is_superseded`，过期则静默 bail
   - `handle_chat_interrupt` 与 `handle_tool_result` 在 state generation 过期时短路返回
   - 替代方案"按线程互斥"的劣势：会强迫用户等待旧 LLM 调用完成才能开始新消息，违背 interrupt 的本意
2. **中断保留 thinking 契约** (commit 05f38ae):
   - Ctrl-C 期间，守护进程不再注入合成 `<event>user interrupted</event>` assistant 消息（在 extended-thinking 模式下，DeepSeek Anthropic-compat 拒绝缺 thinking 块的合成消息一旦 cache_control 落上）
   - 仅持久化 `user[tool_result*]` 快照；下一条 `ChatMessage` 通过 `merge_interrupt_markers` 与 `merge_user_query_into_tail` 把 interrupt marker 与新 query 作为两个 text block 追加到同一条 user 消息（Claude Code 格式）
   - `reconstruct_history` 渲染合并消息时跳过 marker；启动时 sweep 历史文件统一格式；`handle_chat_interrupt` 的 "loop already finished" 分支变为 no-op
3. **合并谓词扩展** (commit 21c2bfe):
   - 用户连续发送两次 "继续" 时，尾部已是 `user[tool_result, marker, "继续"]`，原狭窄的 "tool_result-only" 谓词失败导致追加新 user 消息，违反 Anthropic 双 user 角色禁令
   - 改用宽 "尾部是 user-role" 谓词路由到 `merge_user_query_into_tail`，处理三种尾部形状（tool_result-only / tool_result+marker+text / 纯 text）；遗留 `is_user_tool_result_only_public` 移除

### 2026-05-06 - Button kind 与 ButtonStyle、clients 历史持久化（多 PR）

**主要变更:**

1. **Button kind 与 ButtonStyle** (commit 3f3e2bf, #604 配套):
   - 协议 `ConfigItemKind::Button { style: ButtonStyle }` 替代基于路径后缀（`._delete`）与 label 字符串的 hack；守护进程在 schema 中决定 destructive vs default，客户端严格按 kind 渲染
   - daemon: backend 子菜单 `_delete` -> `Button { Destructive }`；deploy 子菜单 `_submit` -> `Button { Default }`（form-bottom layout 仍按 `._submit` 后缀分派）
   - `._submit` / `._delete` 路径后缀对 daemon handler 分派仍有意义，仅不再参与客户端渲染决策
   - PROTOCOL_VERSION 22 -> 23，MIN_COMPATIBLE_VERSION 同步抬升至 23
2. **clients 历史持久化** (commit c6b7265, #604):
   - 新增 `ClientsHistory` 模块（`clients_history.rs`）按 `(deploy_addr, hostname)` 键控，记录 `first_seen` / `last_seen`，原子写 `$omnish_dir/clients.json`
   - `SessionManager` 持有 history，每次 `register()`（fast / double-check / slow 路径）调用 `touch()`；新增 `forget_client_addr()` 与 `prune_clients_history()`
   - `list_clients()` 以持久条目为真值，叠加内存非 ended 会话的 `is_active=true`，守护进程重启后 deploy 菜单不再丢失曾连过的主机
   - 启动时 90 天剪枝（在 `load_existing` 中）控制文件大小，3 个月未触达的主机自动落榜
   - per-host `Forget` 按钮（destructive Button）路径仅编码 `deploy_addr`，一次清除同地址下所有 hostname；通过新 `forget_client` 动态 handler 分派
   - `ConfigSideEffects` 新增 `client_forgets: Vec<String>`，`handle_config_update` 在 TOML 写后应用
3. **`/resume all` 跨主机列出显示主机** (commit 8acf519, #606):
   - `host_filter` 为 None 时在时间与轮次列间插入 `@<host>` 列，单主机模式保持原格式
   - `short_host()` 去掉 macOS `.local` mDNS 后缀（与 #600 主机归一化一致），12 字符封顶；遗留无主机记录的线程显示 `?` 占位

### 2026-05-11 - `/thread stats [N]` 路由修复（#608）

**主要变更:**

1. **handle_builtin_command 分派修复** (commit 7ed5d05):
   - 之前 `"conversations stats"` 精确匹配，非空 tail 退回通用 `"conversations"` 分支，导致 `/thread stats N` 渲染 `/thread list N` 输出
   - 改为先匹配 `"conversations stats[ <args>]"`，解析可选 limit（默认 10），应用到 `format_thread_stats` 的多线程回退路径；active-thread 路径不变
   - 新增 `test_thread_command.sh` 覆盖三种显示变体

### 2026-08-11 - 插件安装支持 zip 格式（#663）

**主要变更:**

1. **plugin_install 按魔术字节分派归档格式** (`plugin_install.rs`):
   - 新增 `extract_archive` 入口，按首字节分派：`1f 8b` -> `extract_tar_gz`，`50 4b`（"PK"）-> 新增 `extract_zip`，其余报 `unrecognized archive format`
   - `extract_zip` 用 `zip` crate 解压，`enclosed_name()` 防路径穿越（拒绝绝对路径与 `..`），unix 下按 `unix_mode()` 恢复文件权限
   - 因按魔术字节而非扩展名判定，URL/本地路径无需特定后缀即可识别；校验/合并逻辑复用不变
   - 新增依赖 `zip = { version = "2", default-features = false, features = ["deflate"] }`

### 2026-08-11 - 空响应不再丢弃 thinking（#662）

**背景:** deepseek-v4-flash（走 Anthropic 兼容端点）偶发返回只有 thinking、无 text block 的 end_turn 轮次。agent loop 的空文本守卫（`server.rs`）此前用 `<event>empty response</event>` 字符串**整段覆盖**该轮，把模型的 thinking 推理丢掉，thread log 里只剩 marker。（完全空的 end_turn 在 `anthropic.rs` 会返回 `Err`，走错误分支，不产生该 marker。）

**主要变更:**

1. **保留 thinking，marker 作为 text 输出** (`server.rs`):
   - 抽出纯函数 `build_empty_response_message(content, marker)`：若响应含 thinking block 则持久化 `[thinking..., text=marker]`，否则退回裸 marker 字符串
   - tool_use block 有意排除（存了没有后续 tool_result 会 brick 线程）
   - 用户侧仍展示原有 notice；thinking 现被记录进 thread log 可回看
   - 新增 3 个单测覆盖：保留 thinking、丢弃 tool_use、无 thinking 退回裸 marker

2. **工具执行门改为按 tool_use block 存在性判定(加 MaxTokens 护栏)** (`server.rs`):
   - 抽出 `should_execute_tools(response)`：`!tool_calls().is_empty() && stop_reason != MaxTokens`,替代原来的 `stop_reason == ToolUse`
   - 修复后端把 tool-calling 轮次的 stop_reason 错标成 end_turn 时,工具调用被丢弃/存成孤立块的隐患(某些 OpenAI/Anthropic 兼容代理会错标)
   - MaxTokens 护栏:截断响应可能以残缺 tool_use(input JSON 不全)结尾,仍走 final 路径当截断处理,不执行半成品调用
   - 顺带删除 `stop_reason==ToolUse && tool_calls 为空` 时的死 `break`(该退化态现走 final 路径,不再误报"max tool call limit")
   - 新增 4 个单测覆盖:正常 tool_use、错标 end_turn、MaxTokens 截断、无 tool_calls

### 2026-10-13 - 自动压缩（#691）

**主要变更:**

1. **自动压缩**：上下文达到后端 `context_window` 的 `auto_compact_percent`（默认 90%）时，在用户新消息加入前（轮前）或 agent loop 两次 LLM 调用之间（轮中）自动做完整压缩，进度以聊天中间文本提示
2. **用量估算**：上一次调用报告的 token 总数 + 其后消息的估算（字节数 / 4，图片固定 1600）；消息本身不足阈值一半时不压缩，避免 system prompt 主导的上下文被反复压缩
3. **`full_compact_thread` 重构**：增加 `CompactTrigger` 与可选 `CompactReplay` 参数，命令与自动压缩共用；压缩后清空 `usage_last`
4. **轮中续做**：轮中压缩的摘要追加 `COMPACT_CONTINUE_HINT`，请求从新窗口重建后继续循环
5. **显示**：自动压缩的摘要带 `_compact_auto`，`/resume` 显示为 `/compact (auto)`
6. 新增集成测试 `test_auto_compact.sh`（临时把阈值调到 1%，覆盖轮前、轮中与 `/resume`）

### 2026-10-14 - /config 支持自动压缩与看图设置（#692）

**主要变更:**

1. **LLM > Auto compact 子菜单**：`Enabled`（`llm.auto_compact`）与 `Threshold (%)`（`llm.auto_compact_percent`，限定 80-95）
2. **schema `int_range`**：text 项可声明整数范围，校验后写为 TOML 整数，不合法时报错且不写入
3. **Accept images**：后端编辑与新增表单增加 `supports_vision` toggle（默认开）；handler 表单内 toggle 改为以 schema `default` 为初始值
4. 集成测试 `test_config_backend.sh` 新增用例 2（设置阈值、拒绝范围外的值、关闭开关），用例 1 适配编辑表单新增的一项

### 2026-10-15 - 补全请求短超时

- `llm_pool::complete_within()`：含排队时间的超时，超时丢弃请求并释放 permit
- 补全请求 10 秒、补全 KV cache 预热 30 秒超时，防止慢上游下补全占满 LLM 调用池，导致聊天等全部卡住

### 2026-10-20 - 空响应自动重试一次

**背景:** CI 的 chat 模型 `qwen38-flash-next`（经 litellm）偶发在 thinking 之后直接 end_turn，没有正文也没有 tool call，用户只看到 "The AI returned an empty response"。CI job 10326（`verify_issue_286`）和 10489（`test_auto_compact`）都因此失败。

**主要变更:**

1. **空文本守卫先重试** (`server.rs`):
   - 纯函数 `should_retry_empty_response(stop_reason, already_retried)`：本次调用尚未重试且 stop_reason 不是 MaxTokens 时返回 true
   - 命中时打 `WARN ... returned empty text ...; retrying once`，置 `AgentLoopState.empty_retried` 并 `continue`，用同一个 `llm_req` 重发（不追加任何消息）
   - `empty_retried` 在每次收到响应时取出清零，只对紧接着的那次调用生效；重试仍为空则走原有占位逻辑（保留 thinking + `<event>empty response</event>`）
   - MaxTokens 截断不重试：重发大概率再次截断
