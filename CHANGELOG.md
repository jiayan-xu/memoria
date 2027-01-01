# 演进日志 / CHANGELOG

## 2027-01-01 — v0.5.8：HNSW 可达性自检 + 精确兜底通道

### 问题
- `patches/hnsw_rs` 的层级随机数是固定种子（`StdRng::seed_from_u64(0x4D45_4D4F)`），图拓扑由插入顺序决定；`memory_vectors` 每次启动按 `ORDER BY id` 全量重建，只要新增一行，其后所有 id 的第 i 次随机数抽样整体错位，导致每次重启后的图都不同。
- 新点 p 链到 q 时 `reverse_update_neighborhood_simple` 把 p 追加进 q 的邻居表，超过阈值（第 0 层 2×max_nb_connection=32）即按距离排序 pop 最远的；离群点 p 对邻居都很远，满表时立刻被挤掉 → p 没有入边 → 图搜索永远到不了它。备库 28391 条真实向量按生产参数（M=16、16 层、ef_c=200）实测：k=1、ef=128 时 713 条（2.5%）向量用自身查询找不到自己；同顺序重建结果完全相同（固定种子），只增删表里一行漏点集合就变——所以「重建直到通过」无效。
- 语义检索通道 `src/search/semantic.rs::search_and_merge` 使用 `search_with_ef(vector, overfetch, overfetch)`，`overfetch = max(limit*20, 2048).min(cap)`，即过取地板 2048、`MEMORIA_EF_SEARCH` 对这条通道无效；因此兜底必须按生产宽度复核。
- `memory_import` 此前只写 `memory_vectors` 表、不更新运行中的 HNSW，备库靠每 30 分钟定时重启才让同步向量进入语义检索。

### 方案
- **锁序修复（存量缺陷被 0.5.8 并发放大）**：`HnswIndex` 确立并文档化全局锁序 `inner → id_map → id_to_seq → vectors → fallback → audit_state`（`ef_search` 独立，`audit_guard` 仅串行化全量审计）。此前 `insert_entries` 先拿 `id_map.write` 再等 `inner.write`，而 `search_graph` 先拿 `inner.read` 再等 `id_map.read`，`save` 先拿 `vectors.read` 再等 `id_map.read`——并发搜索/写入/落盘构成环等待死锁；0.5.8 的 1–4 worker 并发审计与 `memory_import` 调 `add()` 使该风险成为真实故障。并发压力用例（4 search + 3 add + 1 save，10s 看门狗）在旧锁序下 0/8 线程汇合触发看门狗，修正后 2.01s 全通过。`insert_entries` 在拿任何写锁前整体校验维度/有限/非零范数，坏条目跳过并计数，Err 只剩锁中毒。
- `HnswIndex` 新增 `fallback: RwLock<Vec<VectorEntry>>`（按 id 去重）、`audit_state: RwLock<AuditStatus>`（`NotRun | Running | Done(ReachAudit) | Failed(String)`）与 `audit_guard: Mutex<()>`，新增 `fallback_len()` / `audit_status()` / `audit_health()` / `audit_config()` / `audit_reachability_default()` / `audit_reachability(probe_ef, confirm_ef, threads)`。配置在构造期解析一次，运行期与启动入口不再重读 env。
- 全量审计：对 `vectors` 全量做纯图自检索 `search_graph(v, 1, probe_ef)`，top-1 非自己进入候选，再用 `confirm_ef` 复核；仍非自己的登记进兜底。多次审计由 `audit_guard` 串行，兜底在**单次** `fallback.write()` 内完成「按 snapshot_ids 过滤旧值 + 合并新不可达 + 按 id 去重」的原子替换（重复审计收敛，并发 `add()` 新登记的条目按 id 保留）。`vectors` 按 128 条分片短暂持读锁克隆，审计不阻塞 `add()`；搜索只用读锁，绝不在持写锁时搜索。
- 失败不假装成功：worker 里 `search_graph` / `vectors.read` 返回 Err 或线程 panic 时中止审计，不动 fallback，`AuditStatus` 置 `Failed(String)`，`/health` 出 `status="failed"` 并带 `error` 字段，打 `[Memoria] WARN: HNSW reachability audit aborted: ...`；`self_check_new_entries` 的搜索 Err 同样跳过并 WARN、不登记。启动线程的 spawn 失败与 panic（catch_unwind）同样置 `Failed`。`n ≥ 1000` 且不可达占比 > 5% 时额外 WARN（不设硬上限，避免把向量挡在精确通道外）。
- `add()`：对本次新插入条目做 probe → confirm 自检（少于 64 条单线程，否则按 `audit_config.threads` 并行），不可达的追加进兜底；`add_bulk()` 供启动批量重建跳过逐条自检，由紧随其后的全量审计兜底，避免 28k 行同步自检阻塞启动。审计关闭时 `add()` 不做自检。
- `search()` / `search_with_ef()`：兜底非空时，用与 anndists 0.1.5 `DistCosine` 完全同一公式（f32 乘积转 f64 累加、`1 - dot/(|a|·|b|)` 负数钳 0、零向量记 0）计算兜底条目与 query 的距离；图结果按原顺序在先、兜底按 id 去重后追加，再**只按距离**做稳定排序并截断到 k。图内平局保持 hnsw_rs 原序（`remember.rs` 近重复检测、`semantic_edges.rs` 补边依赖），兜底与图平局时排在图后，撞 id 保留图结果。兜底为空时零改动返回图结果。
- 启动与 HyPE 刷新：`src/main.rs` 在 AppState 建好后于后台线程对内容索引与非空 HyPE 索引各跑一次 `audit_reachability_default()`，打印 `[Memoria] HNSW reachability audit: ...` / `HYPE ...`；`MemoriaEngine::new` 库入口同步审计，提供 `pub fn audit_reachability(&self)` 供宿主手动重跑。`swap_hype_index` / `refresh_hype_index` / Python 两阶段路径在装上新 HyPE 索引前先跑 `audit_reachability_default()` 并打 `HYPE ...` 日志，避免刷新后 `hype_audit` 退回 `not_run`、不可达问句永久搜不到。
- `/health`、`/health/full`、`memory_health` 响应新增 `hnsw_audit` 与 `hype_audit`（`status` / `checked` / `probe_misses` / `unreachable` / `elapsed_ms`，`error` 键**仅**在 `Failed` 时出现）；`running` / `not_run` 如实返回且不算健康检查失败，`failed` 如实暴露中止原因。成功路径省略 `error` 键，避免 `mcp_server.rs` dispatch 外层用 `!text.contains("\"error\"")` 判 allowed 时把成功的 `memory_health` 误记为 denied。
- `memory_import`：`import_ns` 在 `ImportReport.vectors` 带回本次实际插入（未被 `INSERT OR IGNORE` 忽略）的 `memory_vectors` 解码向量，新增 `skipped_vectors` 统计坏向量行；MCP 处理调用 `state.hnsw.add()`，响应增加 `indexed`、`index_error`、`skipped_vectors`、`index_skipped_existing`（无 index_error 时为回传向量数减实际入索引数，暴露 `on_conflict=replace` 命中已有 id 时索引保留旧向量的边界）；`index_error` 非空时打 WARN，`status` 恒为 `"ok"`（工作机 `memoria_sync.py` 把非 ok 当整批失败，不能改成 partial）。

### 环境变量
- `MEMORIA_HNSW_AUDIT`：严格解析 `0/1/true/false/on/off/yes/no`（不分大小写），默认开；空串或非法值 WARN 并取默认开。关闭时审计与 `add()` 自检均跳过。
- `MEMORIA_HNSW_AUDIT_PROBE_EF`：probe 宽度，默认 128（clamp 1..=4096）。
- `MEMORIA_HNSW_AUDIT_CONFIRM_EF`：confirm 宽度，默认 2048（clamp 1..=8192，对齐生产语义通道过取地板）。
- `MEMORIA_HNSW_AUDIT_THREADS`：审计并行度，默认 `min(4, available_parallelism)`（clamp 1..=16）。四者均在 `src/vector/persist.rs::resolve_reach_audit_config` 一处解析。

### 已知边界
- 兜底通道不持久化，每次启动由审计重算；`MEMORIA_EF_SEARCH` 对语义通道无效（过取地板 2048 由 `search_and_merge` 决定），审计 `confirm_ef` 按 2048 对齐。
- 后台审计完成前的短窗口内，不可达点仍搜不到；`/health` 的 `hnsw_audit.status` 会如实显示 `running` / `not_run` / `failed`（中止原因见 `error`）。
- 兜底为精确全比对，条目数不超过不可达向量规模（生产约数百条）；`add()` 的自检对每条新增向量多两次图搜索（probe + 仅 misses 的 confirm），批量重建走 `add_bulk` 规避。
- `memory_import` 对 `memory_vectors` 行的变化：缺 id、缺 vector、base64 坏、维度不对、含非有限值或**零范数**的行**跳过并记入 `errors` 与 `skipped_vectors`**（零向量口径与 `insert_entries` 一致，避免落库后被索引跳过却误报成 `index_skipped_existing`；此前坏 base64 会变成 NULL 向量、被 `INSERT OR IGNORE` 静默吞成 ignored）；`on_conflict=replace` 命中已存在 id 时 `add()` 按 id 跳过，索引里保留旧向量（主备同步用的是 INSERT OR IGNORE 且 id 是内容哈希，不受影响）。
- HyPE 问句索引（`hype_hnsw`）同样审计、同样有兜底通道。

## 2027-01-01 — v0.5.7：软信号排除拒收行与文档块

### 问题
- `temporal_search` / `importance_search` / `category_search` 三条软信号 SQL 此前只按 namespace 取行，缺少现行状态过滤：`confirm_status='rejected'` 的拒收行照样进入 `ORDER BY created_at DESC LIMIT ?`（`fts_limit = max_results×3`，默认仅 30 行）并占掉名额；虽在 `hybrid.rs` 后置可见性过滤中被剔除，但名额已浪费（生产命名空间 `org/cs-pufa-2nd-thermal/dept/gufei` 98 行中 54 行拒收，30 个时间窗口名额被占 15 个，44 个现行块有 29 个拿不到时间分）。
- 文档块（`memory_type='document'`）同样参与软信号。制度、手册类分块无新旧/重要之分，且 temporal 分含 `last_recalled` 项、每次检索后被 `record_recall_access` 刷新，导致同一份数据的排名随检索历史漂移（同实例相隔 40 秒连跑两遍 24 题，9 题前十顺序不同），语义第 1 的金标块被压到第 7 至 9 名。

### 修复
- 在 `src/search/mod.rs` 定义两段共享谓词 `SOFT_SIGNAL_VISIBLE_PREDICATE`（`(confirm_status IS NULL OR confirm_status = 'active' OR (? AND confirm_status = 'pending'))`，confirm_status 口径与后置过滤一致）与 `SOFT_SIGNAL_NON_DOCUMENT_PREDICATE`（`(memory_type IS NULL OR memory_type <> 'document')`），三条软信号 SQL 统一引用，布尔值经 rusqlite `params!` 绑定。被取代行（`superseded_by`）与有效区间（`valid_from` / `valid_to`）仍由后置过滤兜底、未前置到名额预筛。
- 三个函数新增 `include_pending: bool` 参数，`hybrid_search_reported` 把已有的 `include_pending` 透传；`record_recall_access`、权重、hnsw/semantic 均未改动。
- 文档判定用 `memory_type` 而非 `parent_id`（生产库另有十余行 entity/preference/relation/declarative 记忆带 `parent_id`，并非文档块）。
- 文档块在二阶段重排按未召回计分（`freq_n=0`、`recency_n=0.5`），频率/新鲜度分量不再随召回历史变化；`FusedResult` 的 `access_count` / `last_recalled` 仍照常填充并返回给客户端。

### 行为变化
- 含拒收行的普通记忆命名空间会释放软信号名额，此前拿不到时间/重要度/类别分的现行记忆重新参与排名；`pending` 行仅在 `include_pending=true` 时参与软信号，`rejected` 行永不参与。
- 文档型命名空间（全为 `memory_type='document'`）不再参与时间/重要度/类别软信号，排名不再随 `last_recalled` 刷新漂移；主通道 keyword/semantic 及后置可见性过滤不变。

### 测试
- 新增 `src/search/mod.rs::soft_signal_tests`：三行同命名空间（现行最早 / rejected 最新 / document 次新）在 `limit=1` 下三路软信号均返回现行行；`include_pending=false/true` 门控三路一致，夹具另含 rejected 与 document 行，放行待确认行时（`include_pending=true`、`limit=10`）三路都只返回 pending 与 active 行。
- 新增 `src/search/hybrid.rs::tests`：`two_stage_rerank_ignores_f1b_for_document_results`（文档块带不带召回历史同分，普通记忆仍吃频率/新鲜度分量）；`document_ranking_is_stable_across_recall_access`（内存库里同一查询连跑两遍、中间模拟 `record_recall_access` 回写，文档块的名次与分数不变）。

### 已知边界
- 文档判定依赖 `memory_type`。`memory_export` / `memory_import` 只传递 `confirm_status`、不传递 `memory_type` 与 `parent_id`（见 `src/tools/imp_exp.rs`），经主备同步过来的文档块在备库上 `memory_type` 为空，本修复对它们不生效，需另行回填或让同步带上这两列。

## 2026-12-31 — v0.5.6：文档级删除接口 DELETE /api/documents?id=

### 新增
- `DELETE /api/documents?id=<doc_id>`：按文档清单 id（= `GET /api/documents` 的 `id` / `POST /api/documents` 的 `manifest_id` / 分块的 `parent_id`），在一个事务内硬删清单行及其名下全部分块；返回 200 与 `{"status":"ok","doc_id":"...","deleted_chunks":N}`，仅匹配 `memory_type='document'` 的清单行，0 分块清单同样可删（`deleted_chunks=0`）。
- 鉴权与确认：与其他 `/api` 路由相同的管理员鉴权；必须带 `X-Confirm: delete-document`，缺失返回 428（与 `DELETE /api/memories` 的 `delete-memory` 同款语义）；未知 doc_id 返回 404，重复删除同一 doc_id 返回 404（首次已删，天然幂等）。
- 清理范围对照 `DELETE /api/memories`：显式清理 `memory_relations`、`entity_mentions`、`decay_log`，并由 `mem_ad` / `mem_ad_vec` 触发器随每行 `memories` 删除联动清理 `memories_fts`、`memory_vectors`、`memory_hype_vectors`；审计与整合日志为只追加记录，保留。

### 测试
- 新增 `tests/document_delete_api.rs` 真实 HTTP 集成测试：确认头 428 / 无鉴权 401 / 未知 id 404 / 多分块删除后检索与清单消失、各表零残留 / 0 分块清单 / 重复删除 404 / 同命名空间其它文档不受影响。

## 2026-12-31 — v0.5.5：制度类 docx 按条款号切块（auto 模式，可退回 atx）

### 问题
- `extract_docx` 把 Word 拍平成纯文本后在每个 `</w:t>` run 边界补一个空格，`5.1 入厂前置条件` 这类条款号行被割裂；`split_markdown_sections` 只认 Markdown 的 `#` 标题，制度类 docx 一行 `#` 都没有，整篇退回 `chunk_text` 定长硬切，条款被拦腰切断（2026-11-01 只能靠手工重切成 44 块）。

### 修复
- `extract_docx`：不再在 run 边界补空格；去掉 `trim_text(true)`，保留 `xml:space="preserve"` 的首尾空格。
- 新增 `parse_clause_heading`：识别「条款号 + 标题」短行（≤48 字、不含 `。，；`、`：` 允许、号后可带空格），层级 = 点分层数；`1. 先做` 这类列表项由标点集排除；超过 `MEMORIA_DOC_CLAUSE_MAX_DEPTH`（默认 2）的行留在父条款正文。
- `split_markdown_sections`：`MEMORIA_DOC_HEADING_DETECT=auto`（默认）且全文没有 ATX 标题时把条款号行当标题；存在 ATX 标题或设为 `atx` 时行为与 0.5.4 逐字节一致。
- 空壳节合并 `merge_tiny_clause_sections`：正文不足 `MEMORIA_DOC_CLAUSE_MIN_BODY`（默认 60 字）的节只并入自己的子条款，同级或无关条款不并。

### 验证
- `cargo test --lib -j 2 -- --test-threads=1` 96 通过；三份真实制度 docx 从定长硬切变为 21 / 14 / 1 块（合计 36，对照手工 44 块；考核细则的无编号逐条段落不拆）。
- 已知限制：纯数字开头的短行（日期行）会被当成一级标题；只影响新入库文档，已入库记忆不变。
## 2026-12-30 — v0.5.4：导出导入携带 memories.confirm_status

`memory_export` / `memory_import` 现传递 `memories.confirm_status`；旧格式导出（缺少该键）导入后该列为 NULL，与 'active' 等价。

## 2026-12-29 — v0.5.3：显式 supersedes_id 时跳过近重复自动取代

### 问题与修复
- 新写入路径原先先跑近义重复检测，同命名空间余弦 > 0.92 的现行记录一律被标为 `superseded_by`（`evidence=near_dup_detection`），仅跳过恰好等于显式 `supersedes_id` 的那一条；2026-12-29 生产实证显示，调用方显式取代某条旧记忆时，另一条与新记忆高相似但未被指定的现行记录会被连带取代。
- 调用方传入非空 `supersedes_id` 时整段跳过近重复自动取代，只按原有校验与事务应用显式目标；返回 action 仍为 `superseded_explicit`，`superseded_ids` 仅含显式目标。
- 未传 `supersedes_id` 时的近重复自动取代、`topic_key` 同主题收敛、精确重复路径（`updated_exact` / `superseded_explicit_exact`）及响应结构均不变，未新增配置开关。

## 2026-12-29 — v0.5.2：写入整合判「无变化」时不再丢弃调用方显式 supersedes_id

### 问题
- 启用写入整合（`MEMORIA_CONSOLIDATION_URL`）时，若整合判定为 NOOP 且给出既有记忆 `target_id`，系统会直接返回 `no_change_consolidated` 并跳过写入路径。
- 当调用方已显式传入 `supersedes_id`，该取代请求会被静默丢弃：指定目标未被取代，新记忆也未写入。

### 修复
- 在 NOOP 分支引入两态裁决：调用方未指定（含空串）时沿用原行为，记 `NOOP`、不落库并返回既有记忆 id；调用方显式指定非空取代目标（不论是否等于 NOOP 目标）时不采纳「不落库」判定，照常进入原有写入路径，由原有校验应用该目标，目标无效时沿用写入路径原有报错。
- `consolidation_log` 新增动作 `NOOP_KEEP_EXPLICIT`，`target_id` 记录模型选中的记忆，`reason` 保留判定理由与说明；该 NOOP 判定不参与实体/关系抽取转发，避免落库后产生额外副作用。

### 测试
- 经 `handle_tool_call` 的整合路径新增回归测试：显式取代旧记忆 A、mock 整合判定返回 NOOP 指向旧记忆 B，断言新记忆落库且只有 A 被取代、B 保持现行，日志记录 `NOOP_KEEP_EXPLICIT` 且 `target_id` 为 B。
- 新增无显式目标（未传与空串）时 NOOP 不落库的回归测试，保护原有行为；两态裁决纯函数补两条单元测试。

## 2026-12-28 — v0.5.1：写入整合 UPDATE 不再覆盖调用方显式 supersedes_id

### 问题
- 启用写入整合（`MEMORIA_CONSOLIDATION_URL`）时，若调用方已显式传入 `supersedes_id`，整合判定为 UPDATE 仍会无条件用模型选出的 `target_id` 覆盖该参数。
- 当模型选中的旧记忆与调用方指定的目标不同，系统会取代错误对象，而响应仍返回 `superseded_explicit`，与调用方意图不符。

### 修复
- 在写入整合的 UPDATE 分支引入三态裁决：调用方未指定（含空串）或指定的就是整合目标时沿用原行为（记 `UPDATE`）；调用方指定了不同目标时保留显式目标不改 `safe_args`，`consolidation_log` 记新动作 `UPDATE_KEEP_EXPLICIT` 并以整合目标为 `target_id`、在 `reason` 中留痕；整合目标无效时维持原行为（记 `UPDATE_BAD_TARGET`）。
- 动作分布查询（`action_stats`）与运维快照按字符串分组统计，新动作名可直接出现，无需额外解析。

### 测试
- 经 `handle_tool_call` 的整合路径新增回归测试：显式指定旧记忆 A、mock 整合判定返回旧记忆 B，断言最终只有 A 被取代、B 保持现行，且日志记录 `UPDATE_KEEP_EXPLICIT`。
- 三态裁决纯函数新增四条单元测试（空串视同未指定、同目标、目标冲突、整合目标无效）。

## 2026-12-23 — v0.5.0：全文索引侧切词 + 关键词通道短块降权（两个开关，默认关）

### 全文索引侧切词（`MEMORIA_FTS_TOKENIZE`）
- 问题：`memories_fts` 索引原文，一段连续中文算一个 token，查询侧 jieba 切出的词匹配不上，
  中文关键词只能靠 24 字以内的 LIKE 兜底。
- 修复：新增 SQLite 标量函数 `mem_seg`（`src/storage/fts5.rs`，jieba `cut(text, true)` 分词、带
  HMM 新词发现），三个同步触发器改为索引 `mem_seg(content)`。`mem_seg` 是唯一注册入口，在
  连接池的连接初始化与所有非池连接（`backup` / `ontology`）处注册。
- `mem_au` 收敛为 `AFTER UPDATE OF content, tags`：只改 namespace / confirm_status / importance
  的更新不再调用 `mem_seg`，不经 memoria 的直写连接（主备同步 helper 的改标签、改标签脚本）
  无需注册该函数。**直写正文的连接必须注册 `mem_seg`**，否则报 `no such function: mem_seg`；
  写正文一律经 memoria 接口。切词版索引里 `namespace` 列不参与索引（查询侧按
  `memories.namespace` 过滤），所以只改 namespace 不需要重建索引行。
- 索引与触发器随开关走，且永远一致（`sync_fts_index`，每次启动调用，一个事务内完成）。
  不变量：`fts_seg_index_v1` 已置位 ⟺ 索引按切词文本建、触发器是切词版。
  - 开关开、标志未置位 → 按切词整体重建，装切词触发器，置标志；
  - 开关关、标志已置位 → 按原文整体重建回去，装旧版触发器（写 `new.content` 原文、
    `mem_au` 为 `AFTER UPDATE`，与 0.4.x 语义一致），清标志；
  - 其余只对齐触发器。开关关着的库永远能被旧二进制接手。
- 为什么关掉开关也要重建：外部内容表上 FTS `'delete'` 的取值必须与建索引时一致。切词索引配
  旧版触发器，改正文/删除时删的是原文 token，旧词残留在索引里（假命中）；关着开关期间写入的
  原文索引行，重开开关后在切词触发器下改正文/删除会报 `database disk image is malformed`
  （语句失败、库不坏，但不会自愈）。两个方向都整体重建，回滚、再升级、来回切换都不留混合索引。
- 回滚须知：开关打开过的库要回退到不含 `mem_seg` 的旧二进制，先用新二进制**关掉开关**启动
  一次（自动重建回原文索引、装回旧版触发器、清标志），或用配套脚本把索引与触发器一并回退；
  只换触发器、不回退索引会让旧词残留。否则旧二进制写入时报 `no such function: mem_seg`。
- 测试：`src/storage/sqlite.rs`（默认旧版触发器、随开关来回切换、开→关→写入→开 整个生命周期
  不留混合索引、裸连接只改非索引列成功而直写正文失败并给出明确错误、重建后单词可命中、
  namespace 列不参与索引且只改 namespace 后再改正文/删除完整性仍 ok）。

### 关键词通道短块降权（`MEMORIA_KW_SHORT_PENALTY`；阈值 `MEMORIA_KW_SHORT_CHARS`，默认 240）
- 问题：FTS5 `bm25()` 的长度归一参数固定（b=0.75），只列小节标题的章节目录块在关键词通道占优。
- 修复：`src/search/keyword.rs` 打开后，正文长度在「阈值一半」到「阈值」之间的结果，分数按
  「字符数 / 阈值」线性缩小（分数是负的，缩小即更靠后）；FTS 命中按调整分稳定重排。
  打开时先把 FTS 候选取宽到 3 倍再重排、再截回 limit（降权只把分数往小调，按原始 bm25 截到
  limit 再重排会把原始名次在 limit 之外的块截掉）。关闭时顺序与分数与原来完全一致。
- **不足阈值一半的块不降权**（按笔记对待）：个人记忆区里几十字的短笔记往往是最准的命中，按长度
  线性压到接近 0 会把它埋掉——彩排实测一条 42 字的笔记原始 bm25 排第 1，线性降权后排到第 171。
  目录指针块实测 113–387 字（中位 171），落在被降权的区间里；按默认阈值 240，279 个指针块里有 2 个
  不足 120 字、不被降权。空正文仍乘以 0。
- 阈值取 240 的依据（44 条规程基准彩排，目录块实测 139–201 字）：阈值 160 时第 1 位是目录块的
  还有 5 条，200 时 1 条，240 / 280 / 320 时 0 条，取最小档位；另用 14 条非规程的日常问题对照
  （个人记忆区短笔记），开关关时第 1 位正确 2 条、前 4 含目标 6 条，240 时 6 条 / 10 条，280 时 5 条 / 10 条。
- 短块降权只作用于 FTS 命中；LIKE 精确命中（查询整句能在正文里原样找到）不降权、恒排最前。
- 索引切词打开后 BM25 的量级整体抬高（本库实测 24–38，原文索引时约 16–20），LIKE 精确命中的
  幅度改为「本批 FTS 最高幅度 + 1」（不低于 20），切词关闭时仍是 20，与 0.4.x 一致。
  彩排实测：固定 20 时「凝汽器真空下降」这类整句能原样命中的查询，精确命中会被泛化召回压到第 2。
- 测试：`src/search/keyword.rs`。

### 升级须知
- 两个开关默认关，行为与 0.4.0 一致：库里仍是旧版原样触发器与原文索引，旧二进制可随时接手。
- 打开 `MEMORIA_FTS_TOKENIZE` 后的首次启动会整体重建全文索引，日志行
  `rebuilt memories_fts with segmented tokens (<行数> rows, <毫秒> ms)`（本库 23,977 行约 3 秒）；
  向量索引不受影响。关掉开关后的首次启动同样整体重建回原文（日志 `with raw tokens`）。

### 本版本一并收入（v0.4.0 以来合并的 PR #19–#45）
- 检索守护：tags 入 `memories_fts` 与分层双口径（#38）、文档头剥离（#42）、JSON-RPC 错误上抛（#45）。
- 命名空间与安全：命名空间政策与契约（#20）、写策略加固与读路径仅子级下沉（#39）、
  `memory_graph_query` 原生 ns-scoped 实现、封存前缀语义与 `a2a_send` 过写闸（#40）、
  `register_user` ns_override 越权修复（#41）。
- 文档与入库：标题分块（#21）、表格分块 HyPE 门控（#22）、文档入库 embedding 修复（#28）等。
- 启动与运维：探活超时与启动分阶段计时（#43）、密钥外置与备份（#30）、业务时间线改本地时间（#35）。
- 工具：`memoria_connect.py` 接入四件套（#36 / #37）、评测样例合成化（#44）。

## 2026-10-30 — 修复关键词@5 假回归：tags 入 memories_fts + 守护分层/双口径

### 缺陷
10-30 03:01 守护报关键词@5=27.5%（历史最低，退出码1）。只读诊断：嵌入在线、活跃向量
覆盖 6011/6051=99.34%、完整内容@5/@10 健康；分层显示空tags 78.4%、auto_consolidated
5.4%、普通tags 13.0%，普通tags样本 89/115 的查询词在正文中零出现；同一样本仅把查询
换成正文前缀，auto miss 0/30→30/30、normal miss 0/30→18/30。
根因两点：① `memories_fts` 只索引 `content/namespace`，**tags 不在关键词通道里**，
「标签检索能力缺失」被测成召回回归；② 守护直接用 tags 当关键词，遇 10 月非空 tags
占比 75.7%（2205/2911）的数据漂移，旧基线 52.5% 失效，80 条抽样再打出低尾（模型
估算 ≤27.5% 概率约 4.15%）。新旧构建间关键词检索文件无差异，非构建回归。

### 修复
- `src/storage/sqlite.rs`：`memories_fts` 增加 `tags` 列（`content, tags, namespace`），
  三个同步触发器一并写 tags；新增幂等迁移 `migrate_memories_fts_tags`（缺 tags 列或
  触发器仍写旧列即重建 FTS + 回填 + 重建触发器），由 `init_core_tables` 自动调用，
  老库无需手工维护。
- `recall_guard.py`：拆三口径——完整内容@5（检索上限）、**正文关键词@5（唯一关键词
  告警口径）**、tags查询@5（仅诊断，不参与告警）；按 `empty / auto_consolidated /
  normal` 活跃占比分层抽样，消除数据漂移造成的指标含义变化；每次运行自动保存
  `recall_guard_detail_<ts>.json` 便于异常复放；告警保留 `kw_r5`/`n_kw` 兼容字段。
- 测试：`tests/tags_fts.rs`（新库 tags 命中 / tags UPDATE 重同步 / 老库迁移后命中）、
  `eval/test_recall_guard.py`（查询构造、分层配额、分层抽样排除失效记忆）。

### 校准（生产库快照 + 新二进制，240 条分层）
- 完整内容@5 **94.6%**、完整内容@10 **96.7%**、正文关键词@5 **67.9%**。
- tags 查询@5（诊断）由旧口径的 5.4%~13.0% 提升到 **54.2%**；普通非空 tags 实测
  **70.3%（45/64）**，证明 tags 入 FTS 生效。
- 正文关键词基线重订为 **68%**、告警阈值 **60%**（原 52.5%/40% 属 tags 混算口径，
  已废弃）。

---

## 2026-10-29 — 修复记录时间为 UTC（用户实测 WB 接力时暴露）

### 缺陷
memories 业务时间线全链用 `chrono::Utc::now()`（写入 created_at/updated_at、observe、
evolve、profile as_of、recall 的 last_recalled、entities 时间戳），中国单时区用户在
WB 里看到「2026-10-29 02:50 写入」（实际本地 10:50），时间直觉全错。

### 修复（memories/entities 业务链 8 处切 `chrono::Local`）
- remember(2)/observe/evolve/profile now_iso/hybrid as_of 基线/mcp_server entities
  与 last_recalled——存储、过滤、排序同一口径，整体自洽。
- 连带修 hybrid recency 时区错位隐患：`now_secs` 与 `last_recalled` 解析（and_utc）
  保持同构口径（本地挂钟按同一折算），差值恒等于真实差值；存储切 Local 后新记忆
  不会被误判 8 小时旧而遭降权。
- 保持 UTC 不动：health/auth token/imp_exp 导出/审计 rfc3339（带 Z 的运维面，
  不参与 memories 时间线）。
- 新旧记录混排安全：旧记录 UTC 值恒小于切换后 Local 值（+8h），created_at 排序
  单调不回退。

## 2026-10-29 — 修复交接协议 v1 读侧断链（memory_context 不出 handoff 锚点）

### 缺陷
协议 v1（#31）把锚点以 `category='handoff'` 落库，但 `memory_profile` 的 dynamic
查询白名单只有 `decision/fact/pattern`——**按协议写的锚点永远进不了新会话上下文**。
此前未被发现的巧合掩盖：上一份锚点恰好以 `decision` 类目写入。10-29 凌晨端到端
复测（memory_observe 写 → memory_context 读）暴露：写入 status=observed 成功，
`memory_context` dynamic 15 条里无锚点。

### 修复（`src/tools/profile.rs`）
- dynamic 主查询不动（handoff 本就不在其白名单）；新增 handoff 专查：取最新
  ≤3 条未取代（`superseded_by IS NULL`）、active、`valid_*` 生效的锚点**置顶**
  prepend 到 dynamic 列表。
- 渲染沿用 `derive_kind`：锚点以 `[handoff]` 标签出现在 prompt_block。
- 读侧回归（生产热态实测）：`memory_context` 现返回 `f8a2a042f4b4778b` 锚点置顶。

---

## 2026-10-28 — 交接协议 v1（跨智能体任务接力）

### 背景：无缝切换卖点的最后一公里
memoria 卖点「智能体无缝切换」实测卡在接入侧：客户端各自为战、无统一开场/收尾行为。
结论：协议应住服务端——MCP `initialize.instructions` + 工具描述两个通道都由服务端下发，
改协议全端生效，客户端零改动。

### 改动（`src/mcp_server.rs`，+26 行）
- **initialize 注入 `SERVER_INSTRUCTIONS`**：开场调 `memory_context` 拉交接状态（上一个
  会话/智能体刚定了什么、卡在哪、下一步）、会话中用 `memory_search` 查背景、轮末用
  `memory_observe` 写三段式交接记录（`[定了什么][卡在哪][下一步]`，source 带 agent 标识）。
- **`memory_context` / `memory_observe` 描述升级**：内嵌行为指令（"【会话开场必须先调我】"/
  "【每轮结束有状态变化就调我】"），兜底不渲染 instructions 的客户端——工具描述每次
  请求必注入模型，是第二通道。
- 明确边界：只做任务级状态接力，不逐字复述对话。

### 线上验证（2026-10-28，工作机生产）
- 版本 `0.4.0-ge2c0a1f`；initialize 下发 instructions、双工具描述已升级、health ok
  （embed pass）、数据完好（12,762 条）、家端隧道（127.0.0.1:9003）同样取到协议。
- 首条狗粮交接记录 `f81c4fba` 已按三段式写入 `agent/xujiayan`。

### 顺带排雷（部署时发现）
- **agent-core 编排缺 `MEMORIA_HOST=0.0.0.0`**：P2 迁移（10-22）后 memoria 由 agent-core
  Windows 服务编排，`agent.toml`/`services.json` 均未设 HOST → 任何重启都会绑回默认
  127.0.0.1、断掉 Tailscale 远程访问（潜伏 bug，重启机必炸）。两处均已补 0.0.0.0
  （备份 `.bak-20261028`），经重启 agent-core 服务生效，现绑 `0.0.0.0:9003`。
- ssh 跑 `restart.ps1` 的进程会被会话作业回收（AGENTS.md 已有教训，再次实证）；
  生产重启走 schtasks `MemoriaStackBoot` 或 agent-core 服务。

### 待办
- ~~ZCode / WorkBuddy 真实会话验证 instructions 渲染（服务端已确认下发）~~
  **ZCode 侧已验证（2026-10-29）**：无头实弹测试（zcode -p）证实——①ZCode 0.17.0 的 MCP SDK
  Client 会解析并缓存 `initialize.instructions`（bundle 内 `getInstructions` 仅 SDK 定义、
  零调用点），**不注入模型系统提示**；②协议照常生效，走的是第二通道（工具描述
  【会话开场必须先调我】）+ AGENTS.md 双保险：新会话第一个工具调用即
  `memory_context`，最新锚点全文拉回。验证过程中顺带修复 ZCode 配置问题：memoria
  MCP 条目含 schema 外键 `transport`，被客户端严格 schema 静默丢弃（移除后恢复加载）。
  WorkBuddy 渲染仍待验（其 memoria 连接器装而未用，见下）。
- `memoria connect <client>` 一键接入升级为**四件套**（2026-10-29 用户拍板，实测反推的设计）：
  ①注册身份 ②发钥 ③按客户端格式写 MCP 配置 ④**在工作区生成/合并 AGENTS.md 接力规则块**
  （幂等标记 `<!-- memoria-connect begin/end -->`；规则=跨会话问题先查 memoria、开场可拉
  memory_context、轮末三段式 memory_observe）。第④件是实测反推的必需品：ZCode/WB 均不渲染
  initialize.instructions、WB 工具描述被 ToolSearch 延迟加载——服务端通道被客户端削弱是常态，
  「接入即落工作区规则」才能无感接续（2026-10-29 手动为 C:/Users/user 工作区补了 AGENTS.md，
  connect 把这一步自动化）。
- ~~WorkBuddy memoria 连接器装而未用（工具快照零 memoria 工具），待修~~
  **已装通 + 验证完成（2026-10-29）**：工具快照（10-28 23:15 起）含 memoria 全套 63 工具
  （经 agent-core 网关合并面，`memory_context`/`memory_observe` 描述为带行为指令的新版）。
  无头实弹验证（codebuddy CLI + `--mcp-config` 直挂 :9003）：**读侧打通**——memory_context
  经 ToolSearch→DeferExecuteTool 成功执行，最新锚点 `f8a2a042f4b4778b` 全文拉回。
  两个通道性发现：①instructions 不渲染（与 ZCode 同款，源码定性：WB 运行时无 SDK
  instructions 消费点）；②**工具描述通道被延迟加载削弱**——WB 的 ToolSearch 初始只列
  `mcp__memoria__*` 工具名不带描述，【会话开场必须先调我】不在初始上下文，schema 按
  需加载后才可见。故 WB 里协议无法靠服务端通道自驱，开场接力需工作区侧提示
  （AGENTS.md/工作区规则）或客户端配置预载 memoria schema。

---

## 2026-10-28 — env 权威源切换 + 备份 E1 多目标/manifest（家机改动收口推送）

### ① guard/canary env 解析切换 `~/.svc-secrets`（R0 密钥归位收尾）
- `recall_guard.py` / `scripts/retrieval_canary.py`：env 定位顺序改为
  `MEMORIA_ENV_PATH` → `~/.svc-secrets/agent-core.env`（restart.ps1/托盘的权威源）→
  `memoria.env` → 旧项目内 `.env` 兜底（2026-10-19 已退役）。裸 shell 运行时不再静默
  找错配置。
- `MCP_URL` 支持 `MEMORIA_MCP_URL` 环境变量覆盖，默认仍 `:9003`。

### ② `daily_memoria_backup.py` E1：多目标 + sha256 manifest
- 覆盖面按 D9 分级（2026-10-19 拍板）扩到三系统：memoria（memoria.db / audit.db 必备）、
  agent-core（audit_events / checkpoints 必备；harness 建议；meta_evolution 可选；
  boot.db **备份但不恢复**——启动熔断锁存，恢复=恢复故障态）、
  dashboard（dashboard.db / event_bus.db 必备；harness_store 建议）。
- 全部成功后写 `manifest_<stamp>.json` + `latest_manifest.json`
  （sha256 / size / source_mtime / DB user_version / role / restore / 三系统源版本戳），
  供 `svc verify-backup` 校验。
- 失败产物即删（损坏副本不得混入备份目录被误当可用备份）；非必备库损坏仅隔离
  告警不阻塞，必备库缺失/失败即退出码 1。

### 其他
- `backups/`（本机 exe 版本备份，~32MB 二进制）加入 .gitignore，不入库。

---

## 2026-10-13 — 运维卫生 + R0 检索金丝雀（事故复盘第二轮）

### ① 实验启动器归位 + 正本启动自检
- **实验启动器归位**：`C:\services\memoria\` 根目录下 6 个 `start_memoria_*` 启动器（2026-08 遗留、
  未纳入 git）全部移入 `experiments/`。危害点：它们用的是**与生产同一个 exe 和同一个生产库**
  （`MEMORIA_DB_PATH = data\memoria.db`），却带着 `RERANK_ENABLED=1` + `RERANK_URL=:8777/rerank`
  （死端口）等实验配置——10-06 的提权 rogue 实例即由此而来。除一条已失效的 qclaw 路径外，
  无任何现行引用，移入子目录不影响现有流程。
- **正本 `restart.ps1` 启动自检**：起服务前断言 `MEMORIA_EMBEDDING_URL` 非空 + 嵌入端点 `/health`
  探活，**任一不过直接拒启**（exit 2），并打印生效配置（EMBEDDING_URL / RERANK_ENABLED / DB）
  便于事后归因"当时到底带了什么环境"。原则：宁可起不来，不要带病上线——10-02 / 10-13 两次事故
  都是"服务起来了、health 也 200，但语义通道是死的"且不落日志。逃生舱：`-SkipEmbedCheck`。

### ② R0 检索金丝雀（`scripts/retrieval_canary.py`）
双探针，补既有监控的两个盲区：
- **探针 A 读侧空结果**（10-13 事故型）：取 N 条库里确实存在的记忆，用原文片段查 MCP；
  **仅当 SQLite 侧有命中而 MCP 返回 0 条**才计为引擎层空结果——即事故当时的人工判定法
  （"库里有、接口不给"）。≥2 条（或有命中探针的 ≥50%）才报警，避免冷门查询误报。
- **探针 B 写侧覆盖**（本次故障型）：`memories` vs `memory_vectors` 缺口率 >2% 且**持续**
  >60min 才报警（状态文件记首次超阈时间，防补嵌/批量写入期间抖动误报）。
  现 `recall_guard` 用关键词查询打 FTS，而 FTS 覆盖恒为 100% → 对语义退化**完全全盲**。
- **解析契约**：`_results_of()` 双 schema 兼容（`results` 顶层 / `recall.results`）。
- 退出码 0/1/2（正常/告警/运行错误），告警落 `canary_alert.json`，可被 `memory_ops_status` / 巡检读取。
- **负向验证**：越界阈值强制触发 → exit 1 且 severity=warn；双 schema 三种结构解析均正确。
- 同轮把该教训落到 `recall_guard.py`——其 `recall_topk` 原为单 schema 解析，一并双 schema 化
  （改后回归：完整内容@5 95.0% / 关键词@5 65.0%，均高于基线，severity=ok）。

### 待办
- 金丝雀尚未挂调度（30 分钟一次）。挂法与 `recall_guard.py` 一致，需提权创建计划任务。
- `memoria_stack_launcher.py`（管 Memoria :9003 + A2A Bridge :9000）因换 exe 被停，
  恢复需提权创建计划任务，暂未恢复——:9000 目前无人看护（:9003 由托盘看门狗覆盖）。

---
## 2026-10-13 — 文档 ingestion 事后嵌（P0-1）

### 背景：检索故障双线诊断的写侧缺口
10-13 检索空结果事故（ZCODE 闭环：提权 rogue 实例）之外，并行诊断发现**写侧向量缺口**：生产库 9749 条记忆中 995 条（10.2%）无向量、语义召回完全不可见（仅 FTS 可捞），其中 602 条为文档 ingestion 产物（2026-09/10 的 `[文档]/[文档块]`，集中于 hot tier document）——ingest 路径调 `remember_with_dedup` 时 hnsw/query_cache 恒传 None，candidate_vector 结构上恒空。

### 改动
- **`document.rs` 事后嵌**：`ingest_bytes` / `ingest_plain_text` / `write_chunk_memories` 新增 `embed: Option<EmbedFn>` + `hnsw: Option<&HnswIndex>` 参数；manifest 与每个分块在 remember 返回 id 后嵌 body 文本 → `persist_and_index`（put_stored_vector + hnsw.add，与 MCP 写入侧共享 helper）。fail-open：回调缺失/返回 None（嵌入服务故障）= 降级不嵌，记忆照常写入可 FTS 召回，向量留待补嵌脚本。
- **嵌入桥下沉 lib**：`embed_query` / `block_on_embed` 从 mcp_server（bin 专享）迁至 `vector/embedding.rs`——web_api（lib）与 mcp_server（bin）共用同一 HTTP 嵌入桥，杜绝双路径复制漂移。`block_on_embed` 用临时 current-thread 运行时 block_on（dispatch/web 均在 spawn_blocking 同步上下文，与 block_on_rerank 同款范式）。
- **Web UI 上传路径打通**：`WebApiState` 增加 hnsw / embedding_url / http_client（main.rs 与 AppState 同源 clone）——此前上传的文档结构上永远不进 HNSW。
- **回归测试**：`ingest_persists_vectors_when_embed_provided`（manifest+每块落 memory_vectors + HNSW）、`ingest_degrades_without_embed`（fail-open 记忆照常）、`ingest_embed_fn_none_also_degrades`（单条故障不阻断）。
- **ops**：restart.ps1 显式注入 `MEMORIA_EMBEDDING_URL=8778`（exe 默认 8777 死端口，10-02 同款坑）+ `MEMORIA_RERANK_ENABLED=0`（10-13 事故处置，ZCODE）。

### 补嵌脚本（本 PR 提供，为独立运维动作）
- **`scripts/backfill_missing_vectors.py`**：清存量——跨全部 ns 的缺失向量记忆补嵌（含文档块），
  与 `rebuild_vectors.py`（指定 ns 活跃记忆全量重嵌，修污染向量）分工明确。沿用退化拒收整批
  重试 + 维度校验 + 抽样一致性安全闸 + 单事务写回。嵌全文不截断（与 P0-1 后写入侧一致，
  避免向量空间分裂）。跑完需重启服务让新向量进内存 HNSW。

### 线上执行结果（2026-10-13）
- 补嵌 1001 条，安全闸 20/20 一致性 >=0.9 通过，覆盖率 9766/9767 = **100.0%**
  （余 1 条为空内容记忆 `e3b0c442…`，脚本按 `length(content)>0` 正确排除）。
- 语义召回实证：改写问句「迁移到新机器后怎么保证监控还能正常告警？」命中 5 条，
  全部为此前无向量的文档块（2026-10-13_运维及迁移可靠性方案_v1.md 的分块）。
- 根因 B 复核：正本实例普通 `memory_remember` 写入记忆同时落向量 → 10-09~10-11 那批
  352 条缺失确系 rogue 实例嵌入通道环境问题，非写入路径缺陷。

### 待办（未含本 PR）
- **写侧覆盖金丝雀**：`memories` vs `memory_vectors` 缺口率 >2% 持续 1h 报警。现 recall_guard
  关键词查询打 FTS，对语义退化全盲——本次故障 10-09 间歇出现、10-13 才确诊，正是缺该探针。

---

## 2026-09-11 — v0.4.0

### 回填 0.3.0 之后未记账的功能（2026-08-17 ~ 08-29）
- **HyPE 假设问句嵌入 V1**（PR #6）：查询侧 HyDE 双索引，OCR 多轮加固后合入。
- **LongMemEval 完整集回归 harness**（PR #10）：500 问全评分入库 `eval/longmemeval/`。
- **SessionWatcher 落点可配置**（PR #11）：`MEMORIA_WATCH_NS`。
- **重排层近精确语义匹配 boost**（PR #12）：修复完整@5 召回回归。
- **向量重建守护**（PR #13）：`rebuild_vectors.py` batch 16→8 + 零向量拒绝重试。
- **HNSW 层级 RNG 种子固定**（PR #14/#15）：根治跨重启召回抖动。
- **本地嵌入服务** `embed_local_server.py`（:8778）：默认模型 Qwen3-0.6B → **bge-m3 int8**（0.6B 召回不达标，MRR 0.55→0.325）。
- **`MEMORIA_TRACE=1` 分段计时**：auth / query-embed / spawn_blocking-queue / dispatch-run / hybrid_search。
- **P1 写入整合（mem0 式）+ P2 Kuzu 时序图**（PR #16）：`consolidation.rs` 判 ADD/UPDATE/NOOP（fail-open）；`graph_kuzu_server.py` :8779 + MCP `memory_graph_query`。
- **OCR 安全加固**：cypher 只读护栏 v2、NOOP 无目标防丢数据、as_of 时效补全。

### 本轮：运维可观测 + 发版锚点补齐
- **`memory_backup_verify`**（MCP，admin）：校验备份归档 manifest/sha256/integrity；restore 仍走 CLI `memoria-server backup restore`（fresh-target-only）。
- **`memory_ops_status`**（MCP，admin）：图谱空名实体 / 整合 ADD·UPDATE·NOOP·FAIL_OPEN 分布 / 向量覆盖 / 备份清单 / `recall_alert.json` 快照一屏可读。
- **`consolidation_log` 表**：每次写入整合判定落账（含 FAIL_OPEN / UPDATE_BAD_TARGET），支撑 NOOP 率与误 UPDATE 治理。
- **健康软检查 `graph_consolidation`**：空名实体、向量覆盖率、24h 整合 FAIL_OPEN 率进 `/health`。
- **`recall_guard.py`**：写 `recall_alert.json`（severity=warn/elevated + 连续劣化次数），可被 `memory_ops_status` / 夜间巡检读取。
- **chore(release)**：bump 0.3.0 → **0.4.0**。合并后打 annotated tag `v0.4.0`。

---

## 2026-08-17

### SessionWatcher 观察落点可配置（MEMORIA_WATCH_NS）
- **改动**：`src/session_watcher.rs` 观察写入命名空间由硬编码 `"default"` 改为环境变量 `MEMORIA_WATCH_NS`（缺省 `"default"`，保持历史行为）；新增 `watch_namespace()`，启动日志打印目标 ns（`[SessionWatcher] Observations ns: ...`）。
- **动机**：观察与 consolidate/dsh 写入散落不同 ns，夜间巩固无原料可提炼。本机部署以 `MEMORIA_WATCH_NS=agent/xujiayan` 统一落点。
- **不 bump 版本**：当前 `0.3.0` 保持。

---

## 2026-08-10

### 版本管理补齐（发版纪律落地）
- **改动**：新增 `docs/RELEASING.md` 发版纪律；追补历史 tag `v0.2.0`（`7245341`，2026-07-05 初始发布）与 `v0.3.0`（`f4428bf`，2026-07-21 bump），使版本可回溯。
- **动机**：`Cargo.toml` 版本号在涨（0.2→0.3）但**从未打 tag、从未写 CHANGELOG**，123 commits 无可复现稳定点。
- **说明**：本条目合入时**不 bump 版本**——当前 `0.3.0` 保持，下个功能版再 bump。

---

## 2026-07-21 — v0.3.0

- **chore(release)**：bump memoria 0.2.0 -> 0.3.0（`f4428bf`）。
- **P2-5 dashboard authz**：dashboard 授权补齐。
- **P2-7 PyO3 默认关闭**：PyO3 绑定改为默认关闭，编译面收窄。
- **部门文档入库 + 图谱详情 `?id=` 规避 path 404**。

---

## 2026-07-05 — v0.2.0（初始发布）

- **初始发布**：Memoria v0.2.0 — Rust-native MCP memory server（`7245341`）。
- 记忆入库 / 检索 / 图谱 / A2A 桥接等基础能力成型。
