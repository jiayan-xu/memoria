//! MCP 协议服务端 — 符合 MCP 规范
//!
//! 独立模块，由 main.rs 调用 build_app() 启动。

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use chrono;
use std::sync::Arc;

use memoria_core::auth::{self, AuthResult};
use memoria_core::search;
use memoria_core::storage;
use memoria_core::tools;
use memoria_core::vector::embedding::{block_on_embed, embed_query};

/// 不认识的 MCP 工具调用转发到 A2A Bridge
const BRIDGE_TOOLS: &[&str] = &[
    "cross_agent_query",
    "system_status",
    "reasonix_dispatch",
    "continue_task",
    "auto_route",
];

/// 应用状态
pub struct AppState {
    pub pool: storage::SqlitePool,
    pub auth_pool: storage::SqlitePool,
    pub hnsw: Arc<memoria_core::vector::HnswIndex>,
    /// HyPE 假设问句索引（memory_hype_vectors 重建，启动时一次性构建）。
    /// **关键警告**：运行时外部重灌（重跑 build_hype_vectors.py）不会自动刷新——
    /// 需重启进程（refresh 语义与 in-place rebuild 的追加限制见
    /// `persist::rebuild_hype_hnsw_from_store` doc 与 `MemoriaEngine::refresh_hype_index`）。
    pub hype_hnsw: Arc<memoria_core::vector::HnswIndex>,
    pub hnsw_status: String,
    pub query_cache: Arc<memoria_core::vector::QueryCache>,
    pub admin_key: String,
    pub bridge_url: String,
    /// P3-0: 查询时嵌入服务地址。空 = 禁用 HNSW 语义信号（仅 FTS5+temporal+importance+category）。
    /// 非空（如 http://127.0.0.1:8777/embed）= 启用，memory_search 会先把 query 向量注入 QueryCache。
    pub embedding_url: String,
    pub http_client: reqwest::Client,
    pub db_path: String,
    pub backup_dir: String,
    pub vec_index_path: String,
    /// 审计/鉴权库路径 (audit.db)，供 `memory_backup` 一并备份（A 修复：此前自动/MCP 备份漏掉它）
    pub auth_db_path: String,
    /// P2-12：审计事件有界通道（背压）。落库 worker 在 main.rs 启动。
    pub audit_tx: tokio::sync::mpsc::Sender<AuditEvent>,
    /// P1 写入整合：OpenAI 兼容 chat/completions 完整 URL。空 = 关闭（保持哑存储，写入路径零 LLM）。
    /// 非空时 memory_remember 先语义检索 top-K 旧记忆，LLM 判定 ADD/UPDATE/NOOP，fail-open。
    pub consolidation_url: String,
    pub consolidation_model: String,
    pub consolidation_key: String,
    /// P2 时序图谱 sidecar（Kuzu，:8779）。写入整合抽取的实体/关系 fire-and-forget 转发至此。
    pub graph_url: String,
}

/// 审计事件（经有界通道异步落库，提供背压）
pub struct AuditEvent {
    pub agent_id: String,
    pub tool: String,
    pub params: String,
    pub allowed: bool,
}

/// 审计写入 worker：从有界通道取事件，隔离到阻塞线程池写 auth_pool。
/// 通道满（默认 1024）时 `spawn_audit` 的 `try_send` 丢弃该条审计（fire-and-forget，
/// 不阻塞业务响应），从而防止审计洪峰下无限 `spawn_blocking` 拖垮服务（P2-12 背压）。
pub fn spawn_audit_worker(
    pool: storage::SqlitePool,
    mut rx: tokio::sync::mpsc::Receiver<AuditEvent>,
) {
    tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            let p = pool.clone();
            let _ = tokio::task::spawn_blocking(move || {
                auth::audit_log(&p, &ev.agent_id, &ev.tool, &ev.params, ev.allowed);
            })
            .await;
        }
    });
}

/// P1-HyDE：是否对查询启用假设文档嵌入（env MEMORIA_HYDE）。
/// 默认关闭；开启后 embed_query 会让 embed_server 先把查询改写成假设答案文档再嵌入，
/// 缩小「问句 vs 知识库文档」的措辞 gap（仅对查询侧生效，写入侧恒为 false）。
fn hyde_enabled() -> bool {
    match std::env::var("MEMORIA_HYDE") {
        Ok(v) => {
            let s = v.trim().to_lowercase();
            matches!(s.as_str(), "1" | "true" | "on" | "yes" | "y")
        }
        Err(_) => false,
    }
}

/// P0-stage2：是否启用 cross-encoder 重排（env MEMORIA_RERANK_ENABLED）。
/// 默认关闭；开启后 memory_recall 在宽候选池上用 cross-encoder 重排再截断。
fn rerank_enabled() -> bool {
    match std::env::var("MEMORIA_RERANK_ENABLED") {
        Ok(v) => {
            let s = v.trim().to_lowercase();
            matches!(s.as_str(), "1" | "true" | "on" | "yes" | "y")
        }
        Err(_) => false,
    }
}

/// stage-2 重排端点（本地 embed_server 的 /rerank，复用 SiliconFlow bge-reranker-v2-m3）。
fn rerank_url() -> String {
    std::env::var("MEMORIA_RERANK_URL")
        .unwrap_or_else(|_| "http://127.0.0.1:8777/rerank".to_string())
}

fn env_u32_def(key: &str, default: u32) -> u32 {
    match std::env::var(key) {
        Ok(v) => v.trim().parse::<u32>().unwrap_or(default),
        Err(_) => default,
    }
}

/// 对候选文档集做 cross-encoder 重排，返回 (index, relevance_score) 列表（按分数降序）。
/// 任何错误（未配置/服务不可用/超时/解析失败）返回 None —— 优雅降级，保留 hybrid 原序，
/// 绝不抛错、绝不阻塞主链路。
async fn rerank_query(
    client: &reqwest::Client,
    url: &str,
    query: &str,
    docs: &[String],
) -> Option<Vec<(usize, f64)>> {
    if docs.is_empty() || url.is_empty() {
        return None;
    }
    let body = serde_json::json!({ "query": query, "documents": docs });
    let mut last_err: Option<String> = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        let resp = match client
            .post(url)
            .timeout(std::time::Duration::from_secs(5))
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(format!("send#{attempt}: {e}"));
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = Some(format!("http{}", resp.status().as_u16()));
            continue;
        }
        match resp.json::<serde_json::Value>().await {
            Ok(v) => {
                let arr = match v.get("results").and_then(|a| a.as_array()) {
                    Some(a) => a,
                    None => {
                        last_err = Some("no results field".into());
                        continue;
                    }
                };
                let mut out: Vec<(usize, f64)> = Vec::new();
                for item in arr {
                    let i = match item.get("index").and_then(|x| x.as_u64()) {
                        Some(i) => i as usize,
                        None => continue,
                    };
                    let s = item
                        .get("relevance_score")
                        .and_then(|x| x.as_f64())
                        .unwrap_or(0.0);
                    out.push((i, s));
                }
                if out.is_empty() {
                    last_err = Some("empty results".into());
                    continue;
                }
                return Some(out);
            }
            Err(e) => {
                last_err = Some(format!("json#{attempt}: {e}"));
                continue;
            }
        }
    }
    eprintln!(
        "[rerank_query] FAILED after retries for q={:?}: {:?}",
        query, last_err
    );
    None
}

/// 阻塞包装：在 dispatch 的 spawn_blocking 上下文里用临时 current-thread 运行时执行 rerank_query。
/// dispatch 是同步函数（被 spawn_blocking 调用），无法直接 .await；这里建一个轻量运行时 block_on。
fn block_on_rerank(
    client: &reqwest::Client,
    url: &str,
    query: &str,
    docs: &[String],
) -> Option<Vec<(usize, f64)>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    rt.block_on(rerank_query(client, url, query, docs))
}

/// 构建 axum Router
pub fn build_app(state: Arc<AppState>) -> Router {
    Router::new()
        // 2026-11-06 修：未匹配路由会被全局 fallback 判 401，直接访问
        // http://host:9003/ 是空白页。给根路径一条明确路由跳转到 Web UI。
        .route("/", get(|| async { axum::response::Redirect::temporary("/app/") }))
        .route("/mcp", post(handle_mcp))
        .route("/health", get(health_check))
        .route("/health/full", get(health_check_full))
        .with_state(state)
}

/// 健康检查（简化版，向后兼容）
async fn health_check(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    // 公开探针：含嵌入通道摘要（无密钥），供托盘 / PFAiX / agent-core 判断语义是否在线。
    // 探活是阻塞 socket 调用，必须放 spawn_blocking：否则 embed 挂起时占满 tokio worker，
    // 拖住 memoria 全部 HTTP 能力。外层再加 2500ms 超时：MCP dispatch 共用同一个有界
    // 阻塞池（生产默认 8 线程），embed 挂起时 /health 可能排队超过 agent-core 的 3s 探测预算。
    // 注意：被超时丢弃的阻塞任务无法取消（JoinHandle drop 只是 detach，不会中断线程），
    // 它自身受 socket 2000ms 超时约束，最多再存活约 2 秒。JoinError/超时均按降级处理，
    // 对外契约仍恒 200（body status 为 ok 或 degraded）。
    let emb = if state.embedding_url.trim().is_empty() {
        // 未配置嵌入地址：不 spawn，直接复用空 URL 的 warn 结果
        memoria_core::health::check_embedding_endpoint("")
    } else {
        let emb_url = state.embedding_url.clone();
        let start = std::time::Instant::now();
        match tokio::time::timeout(
            std::time::Duration::from_millis(2500),
            tokio::task::spawn_blocking(move || {
                memoria_core::health::check_embedding_endpoint(&emb_url)
            }),
        )
        .await
        {
            Ok(Ok(res)) => res,
            Ok(Err(e)) => memoria_core::health::CheckResult {
                name: "embedding".to_string(),
                status: "fail".to_string(),
                message: format!("嵌入探活任务失败: {}", e),
                duration_ms: start.elapsed().as_millis() as u64,
            },
            Err(_) => memoria_core::health::CheckResult {
                name: "embedding".to_string(),
                status: "fail".to_string(),
                message: "嵌入探活排队/执行超时 (2500ms)".to_string(),
                duration_ms: start.elapsed().as_millis() as u64,
            },
        }
    };
    let semantic_ok = emb.status == "pass";
    Json(serde_json::json!({
        "status": if semantic_ok { "ok" } else { "degraded" },
        "service": "memoria",
        "version": env!("MEMORIA_BUILD_VERSION"),
        "embed": {
            "configured": !state.embedding_url.trim().is_empty(),
            "status": emb.status,
            "message": emb.message,
            "duration_ms": emb.duration_ms,
        },
        "hnsw_audit": state.hnsw.audit_health(),
        "hype_audit": state.hype_hnsw.audit_health(),
    }))
}

/// 健康检查（完整版 — admin 显式全量入口：保持 PRAGMA integrity_check 语义）
async fn health_check_full(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<serde_json::Value>, StatusCode> {
    // P0-2 统一 require_admin：admin 角色（X-Agent-Id/Key）或 x-admin-key 兜底，与 P0-1 一致
    let agent_id = headers
        .get("x-agent-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let agent_key = headers
        .get("x-agent-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let legacy_key = headers
        .get("x-admin-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let auth_result =
        auth::authenticate(&state.auth_pool, agent_id, agent_key).unwrap_or_else(|_| {
            auth::AuthResult {
                agent_id: String::new(),
                allowed_ns: Vec::new(),
                role: String::new(),
            }
        });
    if !crate::permissions::require_admin(&auth_result, legacy_key, &state.admin_key) {
        return Err(StatusCode::FORBIDDEN);
    }
    let st = state.clone();
    let emb_url = state.embedding_url.clone();
    let report = tokio::task::spawn_blocking(move || {
        memoria_core::health::run_health_check(
            &st.pool,
            &st.auth_pool,
            &st.hnsw,
            &st.db_path,
            &st.hnsw_status,
            &emb_url,
        )
    })
    .await
    .unwrap_or_else(|_| memoria_core::health::HealthReport {
        overall: "fail".to_string(),
        hard_checks: vec![],
        soft_checks: vec![],
        timestamp: chrono::Utc::now().to_rfc3339(),
        version: env!("MEMORIA_BUILD_VERSION").to_string(),
    });
    let overall = report.overall.clone();
    let embed_check = report
        .soft_checks
        .iter()
        .find(|c| c.name == "embedding")
        .map(|c| {
            serde_json::json!({
                "status": c.status,
                "message": c.message,
                "duration_ms": c.duration_ms,
            })
        });
    Ok(Json(serde_json::json!({
        "status": overall,
        "service": "memoria",
        "version": env!("MEMORIA_BUILD_VERSION"),
        "embed": embed_check,
        "hnsw_audit": state.hnsw.audit_health(),
        "hype_audit": state.hype_hnsw.audit_health(),
        "report": report,
    })))
}

/// 交接协议 v1 —— 跨智能体任务级接力（server instructions 全文）
///
/// 目标形态：用户在任意客户端工作后切换到另一个客户端，新会话开场自动
/// 拉取「刚定了什么 / 卡在哪 / 下一步」，实现任务级无缝接续。
/// 协议全部住在服务端：改这里 = 全端生效，客户端无需发版。
/// 注意：instructions 会进入每个客户端的系统提示词，保持精炼（<200 词）。
const SERVER_INSTRUCTIONS: &str = "\
memoria 交接协议（跨智能体任务接力）：
1. 会话开场：先调用一次 memory_context（namespace 用你的主命名空间）拉取
   交接状态——上一个会话/上一个智能体刚定了什么、卡在哪、下一步是什么；
   有结果就自然接续工作，不要装作初次接触。
2. 会话中：需要背景（用户偏好、项目历史、既往决策）时用 memory_search 检索，
   不要凭空猜。
3. 每轮结束前：若本轮产生了任务状态变化（新决定/新卡点/下一步变化），调用
   memory_observe 写一条交接记录，内容用三段式——
   [定了什么] … [卡在哪] … [下一步] …
   并在 source 里带上你的 agent 标识。
只做任务级状态接力，不逐字复述对话。";

/// MCP 主入口
async fn handle_mcp(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<serde_json::Value>,
) -> Json<serde_json::Value> {
    let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = body.get("id").cloned().unwrap_or(serde_json::Value::Null);
    let params = body
        .get("params")
        .and_then(|p| p.as_object())
        .cloned()
        .unwrap_or_default();

    let agent_id = headers
        .get("x-agent-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("anonymous");
    let agent_key = headers
        .get("x-agent-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    // 联调：入站 x-trace-id（agent-core 转发），接入统一 trace 链
    let trace_id = headers
        .get("x-trace-id")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("none")
        .to_string();

    let result = match method {
        "initialize" => {
            // MCP 协议版本协商：回显客户端请求的版本（memoria-core 仅用基础 tools 能力，
            // 任何版本均兼容），缺省回退到广泛支持的 2024-11-05，避免客户端因版本过新拒绝握手。
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or("2024-11-05");
            rpc_ok(
                &id,
                serde_json::json!({
                    "protocolVersion": requested,
                    "serverInfo": {"name": "memoria", "version": "0.3.0"},
                    "capabilities": {"tools": {}},
                    // 交接协议（v1）：跨智能体任务级接力。协议住在服务端，全部
                    // 已连接客户端在下次握手时自动收到最新版本，无需改客户端。
                    "instructions": SERVER_INSTRUCTIONS,
                }),
            )
        }
        "tools/list" => rpc_ok(&id, serde_json::json!({"tools": tools_list()})),
        "tools/call" => {
            handle_tool_call(&state, &params, &id, agent_id, agent_key, &trace_id).await
        }
        _ => rpc_error(&id, -32601, &format!("Method not found: {}", method)),
    };
    Json(result)
}

/// MCP 工具模式定义
///
/// 每个工具必须包含合法的 `inputSchema`（JSON Schema 对象），
/// 否则 MCP 客户端（如 WorkBuddy）的 schema 校验会拒绝整个 tools/list 响应。
pub fn tools_list() -> Vec<serde_json::Value> {
    // 构造工具条目：name + description + 符合 MCP 规范的 inputSchema（必须存在且为 object）
    let tool = |name: &str, description: &str, props: serde_json::Value| -> serde_json::Value {
        serde_json::json!({
            "name": name,
            "description": description,
            "inputSchema": {
                "type": "object",
                "properties": props,
            },
        })
    };

    let mut tools = vec![
        tool(
            "memory_search",
            // #R63 bug/medium：**HyPE 索引是启动快照**——运行时写入（remember/
            // observe/supersede）只更新 content 索引，启动后新建的记忆对问句路
            // 不可见（不对称召回，重启后自愈）；工具描述如实声明限制。
            "搜索记忆（HyPE 问句路仅覆盖启动时已建索引的记忆；重启后全量生效）",
            serde_json::json!({
                "query": {"type": "string", "description": "搜索关键词（必填）"},
                "namespace": {"type": "string", "description": "命名空间（必填）；缺省时由 agent-core 注入调用者主 ns"},
                "max_results": {"type": "number", "description": "最大返回结果数", "default": 5},
                "tags": {"type": "string", "description": "标签过滤，JSON 数组字符串如 [\"a\",\"b\"]"},
                "as_of": {"type": "string", "description": "P1-5 时序真值：仅返回该 ISO-8601 时刻有效的记忆；不传则默认 now，自动过滤已失效"}
            }),
        ),
        tool(
            "memory_search_v2",
            // #R68 documentation/low：HyPE 启动快照限制同样适用（与 memory_search
            // 共享同一 dispatch 分支）。
            // #R69 documentation/low：**公开描述同步披露**——MCP 工具发现
            // （agent-core 会话开场、dashboard 徽标）只读 description 字符串，
            // 内部 #R68 注释对调用方不可见；不披露会让调用方误以为问句路
            // 覆盖全部记忆。
            "多信号融合搜索（HyPE 问句路仅覆盖启动时已建索引的记忆；重启后全量生效）",
            serde_json::json!({
                "query": {"type": "string", "description": "搜索关键词（必填）"},
                "namespace": {"type": "string", "description": "命名空间（必填）；缺省时由 agent-core 注入调用者主 ns"},
                "max_results": {"type": "number", "description": "最大返回结果数", "default": 5},
                "tags": {"type": "string", "description": "标签过滤，JSON 数组字符串"},
                "as_of": {"type": "string", "description": "P1-5 时序真值：仅返回该 ISO-8601 时刻有效的记忆；不传则默认返回「当前真值」（superseded_by IS NULL 且未失效）"},
                "include_superseded": {"type": "boolean", "description": "P0: 是否包含已被取代的历史记忆（默认 false，仅看当前真值）"},
                "include_pending": {"type": "boolean", "description": "P1(WeKnora 吸收)：是否包含 confirm_status=pending 的待确认记忆（默认 false）；rejected 永不返回"},
                "enrich_ledger": {"type": "boolean", "description": "O6：可选账本富化，默认 false；ledger 主路径在 memory_context"}
            }),
        ),
        tool(
            "memory_remember",
            "记录一条记忆",
            serde_json::json!({
                "content": {"type": "string", "description": "记忆内容（必填）"},
                "namespace": {"type": "string", "description": "命名空间（NamespaceArg 必填）：写入目标命名空间；不传将被拒绝（Namespace argument required）"},
                "category": {"type": "string", "description": "类别，默认 fact"},
                "importance": {"type": "number", "description": "重要度 1-5，默认 3"},
                "source": {"type": "string", "description": "来源，默认 mcp"},
                "tags": {"type": "string", "description": "标签 JSON 数组字符串（事件日：occurred:YYYY-MM-DD，O3）"},
                "valid_from": {"type": "string", "description": "P1-5 时序真值：记忆生效起点 ISO-8601（默认插入时刻）"},
                "valid_to": {"type": "string", "description": "P1-5 时序真值：记忆失效点 ISO-8601（默认 NULL，长期有效）"},
                "event_time": {"type": "string", "description": "DEPRECATED(O2)：勿写列；若传入则映射为 tags occurred:YYYY-MM-DD，不再 UPDATE event_time"},
                "supersedes_id": {"type": "string", "description": "P0-4: 显式取代的目标记忆 id（须同 ns 且为当前 tip）；失败返回 404/403/409"},
                "relation": {"type": "string", "description": "记忆边类型：updates|extends|derives（默认 updates）"},
                "actor": {"type": "string", "description": "PR1(Phase B 前置)：事实作者/来源主体；NULL 视为 agent_inferred"},
                "memory_type": {"type": "string", "description": "PR1：记忆类型 declarative/procedural/episodic/...；NULL 视为 declarative"},
                "parent_id": {"type": "string", "description": "PR1：原子事实挂回的原始记忆 id（1 raw→N 原子事实时用）"},
                "raw_ref": {"type": "string", "description": "PR1：原文旁路存储引用（避免整段 raw 入库）"},
                "topic_key": {"type": "string", "description": "P1(WeKnora 吸收)：主题身份键（如「生产数据库」）。显式传入时同主题旧记忆自动被本条取代（词序无关）；与近重复互补"},
                "confirm": {"type": "boolean", "description": "P1(WeKnora 吸收)：false → 写入为 pending（默认召回不可见，待 memory_confirm）；默认 true=active"}
            }),
        ),
        tool(
            "ingest_document",
            "部门共享文档入库（已抽文本）：写入 memory_type=document 清单+分块；默认 ns 可为 org/.../dept/...。二进制 PDF/DOCX 请用 HTTP POST /api/documents",
            serde_json::json!({
                "text": {"type": "string", "description": "已抽取的文档正文（必填）"},
                "filename": {"type": "string", "description": "原文件名，如 report.pdf / 制度.docx（必填）"},
                "namespace": {"type": "string", "description": "目标命名空间；部门共享例：org/cs-pufa-2nd-thermal/dept/gufei"}
            }),
        ),
        tool(
            "memory",
            "写入记忆（memory_remember 薄别名）：支持 supersedes_id / relation / valid_*",
            serde_json::json!({
                "content": {"type": "string", "description": "记忆内容（必填）"},
                "namespace": {"type": "string", "description": "命名空间（NamespaceArg 必填）：写入目标命名空间；不传将被拒绝（Namespace argument required）"},
                "category": {"type": "string", "description": "类别，默认 fact"},
                "importance": {"type": "number", "description": "重要度 1-5，默认 3"},
                "source": {"type": "string", "description": "来源，默认 mcp"},
                "tags": {"type": "string", "description": "标签 JSON 数组字符串（事件日用 occurred:YYYY-MM-DD，O3）"},
                "valid_from": {"type": "string", "description": "P1-5 时序真值：记忆生效起点 ISO-8601"},
                "valid_to": {"type": "string", "description": "P1-5 时序真值：记忆失效点 ISO-8601"},
                "event_time": {"type": "string", "description": "DEPRECATED(O2)：映射为 occurred: tag，不写列"},
                "supersedes_id": {"type": "string", "description": "P0-4: 显式取代的目标记忆 id"},
                "relation": {"type": "string", "description": "记忆边类型：updates|extends|derives（默认 updates）"},
                "actor": {"type": "string", "description": "PR1(Phase B 前置)：事实作者/来源主体；NULL 视为 agent_inferred"},
                "memory_type": {"type": "string", "description": "PR1：记忆类型 declarative/procedural/episodic/...；NULL 视为 declarative"},
                "parent_id": {"type": "string", "description": "PR1：原子事实挂回的原始记忆 id（1 raw→N 原子事实时用）"},
                "raw_ref": {"type": "string", "description": "PR1：原文旁路存储引用（避免整段 raw 入库）"},
                "topic_key": {"type": "string", "description": "P1(WeKnora 吸收)：主题身份键；显式传入时同主题旧记忆自动被本条取代"},
                "confirm": {"type": "boolean", "description": "P1(WeKnora 吸收)：false → 写入为 pending（待确认，默认召回不可见）；默认 true=active"}
            }),
        ),
        tool(
            "memory_confirm",
            "P1(WeKnora 吸收)：确认一条 pending 记忆 → active（进入默认召回）",
            serde_json::json!({
                "memory_id": {"type": "string", "description": "目标记忆 id（必填）"},
                "namespace": {"type": "string", "description": "命名空间（必填，须与记忆归属一致）"}
            }),
        ),
        tool(
            "memory_reject",
            "P1(WeKnora 吸收)：拒绝一条记忆 → rejected（软删除：数据保留，召回永不出；仅同 ns 可操作）",
            serde_json::json!({
                "memory_id": {"type": "string", "description": "目标记忆 id（必填）"},
                "namespace": {"type": "string", "description": "命名空间（必填，须与记忆归属一致）"}
            }),
        ),
        tool(
            "memory_profile",
            "会话开场注入：返回 ns 的静态偏好(static)+近期动态(dynamic)合成视图，计入 profile 配额",
            serde_json::json!({
                "namespace": {"type": "string", "description": "命名空间，默认 default"},
                "static_limit": {"type": "number", "description": "static 条数上限，默认 12"},
                "dynamic_limit": {"type": "number", "description": "dynamic 条数上限，默认 15"},
                "as_of": {"type": "string", "description": "可选 ISO-8601：按该时刻 valid_* 过滤（默认 now + tip）"}
            }),
        ),
        tool(
            "memory_context",
            // #R68 documentation/low：带 query 时经 profile::memory_context 走
            // Some(&state.hype_hnsw)——HyPE 启动快照限制同样适用。
            // #R69 documentation/low：公开描述同步披露（同 memory_search_v2——
            // memory_context 的 query recall 正是会话开场检索，最需要声明）。
            // 交接协议 v1：本工具是开场拉取入口，描述内嵌行为指令。
            "【会话开场必须先调我】拉取交接状态：上一个会话/智能体刚定了什么、卡在哪、下一步是什么（memory_profile + 可选 query 追加 top-k recall，产出 prompt_block；query recall 的 HyPE 问句路仅覆盖启动时已建索引的记忆，重启后全量生效）",
            serde_json::json!({
                "namespace": {"type": "string", "description": "命名空间，默认 default"},
                "query": {"type": "string", "description": "可选：本轮用户首句，用于追加 recall"},
                "recall_k": {"type": "number", "description": "recall 条数，默认 3"},
                "include_profile": {"type": "boolean", "description": "是否包含 profile，默认 true"},
                "static_limit": {"type": "number", "description": "static 条数上限，默认 12"},
                "dynamic_limit": {"type": "number", "description": "dynamic 条数上限，默认 15"},
                "as_of": {"type": "string", "description": "可选 ISO-8601：透传到 profile 过滤"}
            }),
        ),
        tool(
            "memory_recall",
            // #R68 documentation/low：同上（共享 dispatch 分支）。
            // #R69 documentation/low：公开描述同步披露（同 memory_search_v2）。
            "回忆检索（别名 memory_search_v2）：默认 isLatest，走 search 配额（HyPE 问句路仅覆盖启动时已建索引的记忆；重启后全量生效）",
            serde_json::json!({
                "query": {"type": "string", "description": "搜索关键词（必填）"},
                "namespace": {"type": "string", "description": "命名空间（必填）；缺省时由 agent-core 注入调用者主 ns"},
                "max_results": {"type": "number", "description": "最大返回结果数，默认 5"},
                "tags": {"type": "string", "description": "标签过滤，JSON 数组字符串"},
                "as_of": {"type": "string", "description": "P1-5 时序真值：仅返回该 ISO-8601 时刻有效的记忆；不传则默认返回当前真值"},
                "include_superseded": {"type": "boolean", "description": "P0: 是否包含已被取代的历史记忆（默认 false）"},
                "enrich_ledger": {"type": "boolean", "description": "O6：可选账本富化，默认 false"}
            }),
        ),
        tool(
            "memory_observe",
            // 交接协议 v1：轮末状态写入入口，描述内嵌三段式格式指令。
            "【每轮结束有状态变化就调我】写入交接记录，让下一个会话/智能体能接续。dialog 用三段式：[定了什么] … [卡在哪] … [下一步] …（低优先级观察；也用于日常对话流水沉淀）",
            serde_json::json!({
                "dialog": {"type": "string", "description": "对话/观察内容"},
                "role": {"type": "string", "description": "角色，默认 user"},
                "source": {"type": "string", "description": "来源，默认 mcp"},
                "session_id": {"type": "string", "description": "会话 ID"}
            }),
        ),
        tool(
            "memory_quota_status",
            "查询本命名空间当前配额用量与上限（P2-2 滥用防护；写入=日限额，搜索=分钟限额，备份=小时限额）",
            serde_json::json!({
                "namespace": {"type": "string", "description": "命名空间，默认 default"}
            }),
        ),
        tool(
            "register_agent",
            "注册Agent（需要Admin key）",
            serde_json::json!({
                "agent_id": {"type": "string", "description": "新 Agent ID"},
                "display_name": {"type": "string", "description": "显示名"},
                "admin_key": {"type": "string", "description": "Admin Key"},
                "namespace": {"type": "string", "description": "命名空间"}
            }),
        ),
        tool(
            "agent_update",
            "更新已注册 Agent 的 display_name/namespace/permission（需要 Admin key；不更换 badge）",
            serde_json::json!({
                "agent_id": {"type": "string", "description": "目标 Agent ID（必填）"},
                "display_name": {"type": "string", "description": "可选：新显示名"},
                "namespace": {"type": "string", "description": "可选：新命名空间（逗号分隔多个）"},
                "permission": {"type": "string", "description": "可选：新权限"},
                "admin_key": {"type": "string", "description": "Admin Key"}
            }),
        ),
        tool(
            "register_user",
            "注册个人登录账号（本地账密）：user_id + password，命名空间默认 agent/{user_id}（可选 namespace 覆盖）",
            serde_json::json!({
                "user_id": {"type": "string", "description": "登录用户名（唯一）"},
                "display_name": {"type": "string", "description": "显示名"},
                "password": {"type": "string", "description": "登录口令"},
                "namespace": {"type": "string", "description": "可选：命名空间覆盖（逗号分隔多个）"}
            }),
        ),
        tool(
            "login_user",
            "个人账号登录：校验 user_id + password，成功回传 badge_token 供客户端后续鉴权",
            serde_json::json!({
                "user_id": {"type": "string", "description": "登录用户名"},
                "password": {"type": "string", "description": "登录口令"}
            }),
        ),
        tool(
            "import_install_memories",
            "迁移记忆命名空间（需 Admin key）：把 from_ns 下记忆整体移到 to_ns（换设备/登录后归并旧记忆）。id=内容哈希与 ns 无关，故仅改 namespace，无需重建索引。",
            serde_json::json!({
                "from_ns": {"type": "string", "description": "源命名空间"},
                "to_ns": {"type": "string", "description": "目标命名空间"},
                "admin_key": {"type": "string", "description": "Admin Key"}
            }),
        ),
        tool(
            "get_allowed_ns",
            "返回当前调用者自身的命名空间授权列表（供 agent-core 按项目过滤 MCP 工具）",
            serde_json::json!({}),
        ),
        tool(
            "audit_query",
            "查询审计日志",
            serde_json::json!({
                "limit": {"type": "number", "description": "返回条数，默认 50"}
            }),
        ),
        tool("db_stats", "数据库统计", serde_json::json!({})),
        tool(
            "a2a_send",
            "向另一个Agent发送消息",
            serde_json::json!({
                "to": {"type": "string", "description": "目标 Agent ID（必填）"},
                "subject": {"type": "string", "description": "主题"},
                "body": {"type": "string", "description": "正文"}
            }),
        ),
        tool(
            "a2a_recv",
            "接收发给自己的消息",
            serde_json::json!({
                "limit": {"type": "number", "description": "返回条数，默认 10"}
            }),
        ),
        tool(
            "a2a_delete",
            "删除一条发给自己的消息（收件箱清理）",
            serde_json::json!({
                "id": {"type": "string", "description": "消息 ID（a2a_recv 返回的 id，必填）"}
            }),
        ),
        tool(
            "agent_list",
            "列出已注册的Agent（需要Admin key）",
            serde_json::json!({
                "admin_key": {"type": "string", "description": "Admin Key"}
            }),
        ),
        tool(
            "agent_revoke",
            "撤销Agent令牌（需要Admin key）",
            serde_json::json!({
                "agent_id": {"type": "string", "description": "目标 Agent ID（必填）"},
                "admin_key": {"type": "string", "description": "Admin Key"}
            }),
        ),
    ];
    // Bridge 转发工具（圆桌 panel_discuss 已 native 进 agent-core，不再经 bridge）
    for name in BRIDGE_TOOLS {
        let (desc, schema) = match *name {
            "cross_agent_query" => (
                "向另一个Agent提问",
                serde_json::json!({
                    "query": {"type": "string", "description": "要发送的问题（必填）"},
                    "target_agent": {"type": "string", "description": "目标 Agent ID（必填）"},
                    "namespace": {"type": "string", "description": "可选；调用者主 ns，缺省由引擎注入"}
                }),
            ),
            "system_status" => ("检查各Agent连接状态", serde_json::json!({})),
            "reasonix_dispatch" => (
                "派发编码任务给Reasonix",
                serde_json::json!({
                    "task": {"type": "string", "description": "任务描述"},
                    "namespace": {"type": "string", "description": "可选命名空间"}
                }),
            ),
            "continue_task" => (
                "继续一个等待输入的任务",
                serde_json::json!({
                    "task_id": {"type": "string", "description": "任务 ID"},
                    "input": {"type": "string", "description": "继续输入"}
                }),
            ),
            "auto_route" => (
                "动态路由查询到最佳Agent",
                serde_json::json!({
                    "query": {"type": "string", "description": "路由查询（必填）"},
                    "namespace": {"type": "string", "description": "可选；调用者主 ns，缺省由引擎注入"}
                }),
            ),
            _ => ("Bridge 转发工具", serde_json::json!({})),
        };
        tools.push(tool(name, desc, schema));
    }
    // Skill Market 工具
    tools.push(tool(
        "skill_market_search",
        "搜索技能市场中的可用技能",
        serde_json::json!({
            "query": {"type": "string", "description": "搜索关键词"},
            "category": {"type": "string", "description": "技能分类"},
            "max_results": {"type": "number", "description": "最大结果数，默认 10"}
        }),
    ));
    tools.push(tool(
        "skill_market_info",
        "查看技能详细信息",
        serde_json::json!({
            "name": {"type": "string", "description": "技能名（必填）"}
        }),
    ));
    tools.push(tool(
        "skill_market_publish",
        "发布技能到市场（需要Admin key或同namespace）",
        serde_json::json!({
            "name": {"type": "string", "description": "技能名（必填）"},
            "admin_key": {"type": "string", "description": "Admin Key"},
            "visibility": {"type": "string", "description": "可见性 public/tenant/<ns>"},
            "description": {"type": "string", "description": "描述"},
            "version": {"type": "string", "description": "版本，默认 1.0.0"},
            "author": {"type": "string", "description": "作者"},
            "category": {"type": "string", "description": "分类，默认 general"},
            "steps": {"type": "string", "description": "步骤 JSON 数组字符串"},
            "dependencies": {"type": "string", "description": "依赖 JSON 数组字符串"},
            "source": {"type": "string", "description": "来源，默认 manual"}
        }),
    ));
    tools.push(tool(
        "skill_market_install",
        "安装技能到指定Agent（需要Admin key或同namespace管理权）",
        serde_json::json!({
            "skill_name": {"type": "string", "description": "技能名（必填）"},
            "target_agent": {"type": "string", "description": "目标 Agent ID（必填）"},
            "admin_key": {"type": "string", "description": "Admin Key"}
        }),
    ));
    tools.push(tool(
        "skill_market_list_installed",
        "查询指定Agent已安装的技能列表",
        serde_json::json!({
            "agent_id": {"type": "string", "description": "Agent ID（必填）"}
        }),
    ));
    // Phase 3 工具（decay/graph/prefs）
    tools.push(tool(
        "memory_decay",
        "运行衰减循环（降低旧记忆权重）",
        serde_json::json!({}),
    ));
    tools.push(tool(
        "memory_graph",
        "构建记忆关系图",
        serde_json::json!({
            "batch_size": {"type": "number", "description": "批大小，默认 50"}
        }),
    ));
    tools.push(tool(
        "memory_graph_query",
        "时序知识图谱查询（Kuzu :8779）：传 entity(+depth,默认2) 查多跳邻居；传 cypher 跑只读查询（MATCH/RETURN）；都不传返回统计。as_of=YYYY-MM-DD 过滤时效（缺省仅现行事实，valid_to 为空）",
        serde_json::json!({
            "entity": {"type": "string", "description": "起点实体名（与 cypher 二选一）"},
            "depth": {"type": "number", "description": "多跳深度 1-4，默认 2"},
            "cypher": {"type": "string", "description": "只读 Cypher（须 MATCH/WITH/RETURN 开头）"},
            "as_of": {"type": "string", "description": "时效锚点 YYYY-MM-DD，缺省=仅现行"}
        }),
    ));
    tools.push(tool("memory_user_prefs", "获取用户偏好设置（按 ns 聚合，hard_rule 优先；写入走 memory_remember，category=preference，tags∈pref|hard_rule|style）", serde_json::json!({
        "tag": {"type": "string", "description": "可选：仅返回指定类型偏好 hard_rule|pref|style"}
    })));
    tools.push(tool(
        "memory_recent_decisions",
        "获取最近的决策记录",
        serde_json::json!({
            "limit": {"type": "number", "description": "返回条数，默认 10"}
        }),
    ));
    // P0 工具（backup/health/dedup）
    tools.push(tool(
        "memory_backup",
        "手动触发数据库备份（GFS 轮转）",
        serde_json::json!({}),
    ));
    tools.push(tool(
        "memory_backup_list",
        "列出所有备份文件",
        serde_json::json!({}),
    ));
    tools.push(tool(
        "memory_backup_verify",
        "校验备份归档 manifest/sha256/integrity（admin；不提取、不还原）。restore 请用 CLI：memoria-server backup restore <archive> <fresh_target>",
        serde_json::json!({
            "archive_dir": {"type": "string", "description": "备份归档目录（含 manifest.json）"},
            "admin_key": {"type": "string", "description": "Admin Key"}
        }),
    ));
    tools.push(tool(
        "memory_ops_status",
        "运维快照：图谱污染 / 整合 ADD·UPDATE·NOOP·FAIL_OPEN 分布 / 向量覆盖 / 最近备份 / recall 告警文件（admin）",
        serde_json::json!({
            "namespace": {"type": "string", "description": "可选：仅统计该 ns 的整合动作"},
            "hours": {"type": "number", "description": "整合统计窗口小时数，默认 24"},
            "recall_alert_path": {"type": "string", "description": "可选：recall_guard 告警 JSON 路径"}
        }),
    ));
    tools.push(tool(
        "memory_health",
        "完整健康检查报告",
        serde_json::json!({}),
    ));
    // ── P2-4 导入导出与迁移 ──
    tools.push(tool("memory_export", "导出某命名空间的记忆/实体为流式 JSONL（认证后；大库分块防 OOM）", serde_json::json!({
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "include_vectors": {"type": "boolean", "description": "是否包含 embedding 向量（base64），默认 false"}
    })));
    tools.push(tool("memory_import", "从 memory_export 的 JSONL 导入记忆/实体到本命名空间（认证后；INSERT OR IGNORE 幂等，重复导入不翻倍）", serde_json::json!({
        "namespace": {"type": "string", "description": "目标命名空间，默认 default"},
        "jsonl": {"type": "string", "description": "memory_export 产出的 JSONL 文本"},
        "on_conflict": {"type": "string", "description": "ignore（默认，跳过已存在）或 replace（覆盖）"}
    })));
    tools.push(tool(
        "memory_migration_manifest",
        "生成跨机迁移包清单：DB + HNSW 的 sha256 校验和与全表行数（admin；与 GFS 备份格式统一）",
        serde_json::json!({}),
    ));
    tools.push(tool(
        "memory_dedup_chain",
        "查询某条记忆的 superseded 链",
        serde_json::json!({
            "memory_id": {"type": "string", "description": "记忆 ID（必填）"}
        }),
    ));
    tools.push(tool(
        "memory_merge",
        "手动合并两条近义记忆（需 Admin key）",
        serde_json::json!({
            "keep_id": {"type": "string", "description": "保留的记忆 ID（必填）"},
            "merge_id": {"type": "string", "description": "被合并的记忆 ID（必填）"},
            "admin_key": {"type": "string", "description": "Admin Key"}
        }),
    ));
    // ── PR4（Phase A 演化）：演化写回 + 回滚（认知在 agent-core Dream/consolidate，此处哑存储）──
    tools.push(tool(
        "memory_evolve",
        "（PR4）对一条记忆施加演化：写入 evolved_context/evolved_at/link_count，并记 evolution_log（old_value 可回滚）。由 agent-core 夜间 consolidate 批处理调用，亦可手动。",
        serde_json::json!({
            "target_id": {"type": "string", "description": "被演化的记忆 id（必填）"},
            "namespace": {"type": "string", "description": "记忆所属命名空间（默认 default）"},
            "evolved_context": {"type": "string", "description": "演化合成的上下文/摘要（必填）"},
            "link_count": {"type": "number", "description": "演化后关联边数；省略则按 memory_relations 自动统计"},
            "model": {"type": "string", "description": "演化所用模型标识（记入 evolution_log）"},
            "change_type": {"type": "string", "description": "变更类型，如 context_update/links_update"}
        }),
    ));
    tools.push(tool(
        "evolution_rollback",
        "（PR4）按 evolution_log.id 回滚某次演化，恢复 old_value（evolved_context/link_count）。敏感操作，需 Admin key。",
        serde_json::json!({
            "log_id": {"type": "string", "description": "evolution_log 行 id（必填）"},
            "admin_key": {"type": "string", "description": "Admin Key"},
            "namespace": {"type": "string", "description": "记忆所属命名空间（NamespaceArg 必填）；不传将被拒绝（Namespace argument required）"}
        }),
    ));
    tools.push(tool(
        "evolution_log_query",
        "（PR5）只读查询 evolution_log 负样本（rolled_back/corrected 等），供 agent-core 元进化闭环采样。纯读取，不写库、不调 LLM。",
        serde_json::json!({
            "change_types": {"type": "array", "description": "按变更类型过滤，如 [\"rolled_back\",\"corrected\"]；空数组=不过滤"},
            "since": {"type": "string", "description": "created_at 下界 ISO8601（YYYY-MM-DDTHH:MM:SS），默认 1970-01-01"},
            "limit": {"type": "number", "description": "最多返回条数，默认 500，上限 5000"},
            "namespace": {"type": "string", "description": "命名空间（NamespaceArg 必填）；不传将被拒绝（Namespace argument required）"}
        }),
    ));
    tools.push(tool(
        "memory_evolve_auto",
        "（G2 自动演化）对命名空间内 evolved_at IS NULL 的记忆做内置提升式演化（memoria:builtin-auto，不调 LLM），写入 evolution_log 并标 evolved_at。幂等（只处理未演化），可周期/事件触发。",
        serde_json::json!({
            "namespace": {"type": "string", "description": "命名空间，默认 default"},
            "limit": {"type": "number", "description": "本次最多处理条数，默认 50，上限 2000"}
        }),
    ));
    tools.push(tool(
        "agent_registry_cleanup",
        "（G4 注册表清理）保守幂等移除 agent_registry 中死行（badge 为空 / test_ / demo_ 占位）。不删真实 agent。需 Admin key。",
        serde_json::json!({
            "admin_key": {"type": "string", "description": "Admin Key"}
        }),
    ));
    tools.push(tool(
        "memory_maintenance_normalize",
        "Q1 维护：归一 valid_from/valid_to 时间格式（补 T）+ 清洗 1970 哨兵为空。⚠️ 破坏性，调用前必须先 memory_backup（需 Admin key）",
        serde_json::json!({
            "admin_key": {"type": "string", "description": "Admin Key"}
        }),
    ));
    // ── 暗知识层 A1：夜间巩固哑工具（认知在 agent-core，此处只做纯 SQL）──
    tools.push(tool("memory_fetch_unconsolidated", "取本命名空间中 created_at > since 的未巩固观察记录（供 agent-core 夜间巩固提炼；纯读取）", serde_json::json!({
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "since": {"type": "string", "description": "游标：只取 created_at 大于此 ISO8601 时间的记录，默认 1970-01-01"},
        "limit": {"type": "number", "description": "最多返回条数，默认 200"}
    })));
    tools.push(tool("dream_state_get", "读取某命名空间某阶段的巩固进度（last_run / cursor_ts）", serde_json::json!({
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "phase": {"type": "string", "description": "阶段：consolidate/entity_extract/decay/graph，默认 consolidate"}
    })));
    tools.push(tool("dream_state_update", "推进某命名空间某阶段的巩固进度游标（P1-4 限流 + cursor 校验；幂等，只写进度表）", serde_json::json!({
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "phase": {"type": "string", "description": "阶段，默认 consolidate"},
        "cursor_ts": {"type": "string", "description": "本批处理到的最大 created_at（推进游标），必填且须比现有游标新"},
        "items_out": {"type": "number", "description": "本批产出条数，默认 0"},
        "sessions_processed": {"type": "number", "description": "本批处理会话数，默认 0"}
    })));
    // ── 知识图谱 B1：实体 MCP 工具 ──
    tools.push(tool("entity_upsert", "创建或更新一个实体（幂等：同名同类型的实体仅更新别名/摘要）", serde_json::json!({
        "namespace": {"type": "string", "description": "命名空间"},
        "entity_id": {"type": "string", "description": "实体唯一 ID（建议 UUID4，留空自动生成）"},
        "entity_type": {"type": "string", "description": "类型：person/system/tool/concept/org/project/location/event/other"},
        "name": {"type": "string", "description": "实体名称（必填）"},
        "aliases": {"type": "string", "description": "别名 JSON 数组字符串，如 [\"别名1\",\"别名2\"]"},
        "summary": {"type": "string", "description": "实体摘要描述"}
    })));
    tools.push(tool("entity_add_mention", "记录实体在某条记忆中的提及", serde_json::json!({
        "entity_id": {"type": "string", "description": "实体 ID"},
        "memory_id": {"type": "string", "description": "记忆 ID"},
        "context": {"type": "string", "description": "上下文片段（实体在记忆中出现的周围的文字）"},
        "namespace": {"type": "string", "description": "命名空间，默认 default"}
    })));
    tools.push(tool("entity_add_edge", "创建实体间关系边", serde_json::json!({
        "source_entity_id": {"type": "string", "description": "源实体 ID"},
        "target_entity_id": {"type": "string", "description": "目标实体 ID"},
        "relation_type": {"type": "string", "description": "关系类型，如 uses/depends_on/mentions/part_of/similar_to"},
        "weight": {"type": "number", "description": "关系权重 0-1，默认 1.0"},
        "evidence": {"type": "string", "description": "证据来源描述"},
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "valid_from": {"type": "string", "description": "P1-5 时序真值：关系生效起点 ISO-8601（默认插入时刻）"},
        "valid_to": {"type": "string", "description": "P1-5 时序真值：关系失效点 ISO-8601（默认 NULL，长期有效）"}
    })));
    tools.push(tool("entity_search", "搜索实体（按类型/名称/关键词）", serde_json::json!({
        "query": {"type": "string", "description": "搜索关键词（匹配 name/aliases/summary 及记忆提及上下文 context）"},
        "entity_type": {"type": "string", "description": "按类型过滤，可选"},
        "namespace": {"type": "string", "description": "命名空间，默认 default"},
        "max_results": {"type": "number", "description": "最大返回数，默认 20"}
    })));
    tools
}

// ── RPC helpers ──

fn rpc_ok(id: &serde_json::Value, result: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_ok_text(id: &serde_json::Value, text: &str) -> serde_json::Value {
    rpc_ok(
        id,
        serde_json::json!({"content": [{"type": "text", "text": text}]}),
    )
}

fn rpc_error(id: &serde_json::Value, code: i32, msg: &str) -> serde_json::Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

// ── Tool dispatch ──

/// 写入整合 UPDATE 与调用方显式 supersedes_id 的三态裁决（纯函数）。
/// `dispatch` 按 `as_str()` 读取该字段；此处把未传或空串视为未指定目标。
#[derive(Debug, PartialEq, Eq)]
enum UpdateSupersedeResolution {
    /// 调用方未指定或指定的就是整合目标 → 采用 tid，记 UPDATE
    Adopt(String),
    /// 调用方指定了不同目标 → 保留调用方目标，记 UPDATE_KEEP_EXPLICIT
    KeepExplicit(String),
    /// 整合目标无效（不存在 / 跨 ns / 非现行 tip）→ 记 UPDATE_BAD_TARGET
    BadTarget,
}

fn resolve_update_supersede(
    explicit: &str,
    tid: &str,
    valid: bool,
) -> UpdateSupersedeResolution {
    if !valid {
        return UpdateSupersedeResolution::BadTarget;
    }
    if explicit.is_empty() || explicit == tid {
        UpdateSupersedeResolution::Adopt(tid.to_string())
    } else {
        UpdateSupersedeResolution::KeepExplicit(explicit.to_string())
    }
}

/// 写入整合 NOOP 与调用方显式 supersedes_id 的两态裁决（纯函数）。
/// `dispatch` 按 `as_str()` 读取该字段；此处把未传或空串视为未指定目标。
/// 与 UPDATE 不同，NOOP 目标不参与裁决：只要调用方显式指定了取代目标，
/// 就不采纳「不落库」，照常走写入路径由原有校验应用该目标。
#[derive(Debug, PartialEq, Eq)]
enum NoopSupersedeResolution {
    /// 调用方未指定 → 采纳 NOOP 的不落库判定，记 NOOP
    Drop,
    /// 调用方显式指定取代目标（不论是否等于 NOOP target）→ 记 NOOP_KEEP_EXPLICIT
    KeepExplicit,
}

fn resolve_noop_supersede(explicit: &str) -> NoopSupersedeResolution {
    if explicit.is_empty() {
        NoopSupersedeResolution::Drop
    } else {
        NoopSupersedeResolution::KeepExplicit
    }
}

async fn handle_tool_call(
    state: &Arc<AppState>,
    params: &serde_json::Map<String, serde_json::Value>,
    id: &serde_json::Value,
    agent_id: &str,
    agent_key: &str,
    trace_id: &str,
) -> serde_json::Value {
    let tool = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    // 联调：mcp.request span（与 agent-core http.request span 对接 x-trace-id 链）
    let span = tracing::info_span!("mcp.request", trace_id = %trace_id, tool = %tool, agent_id = %agent_id);
    let _guard = span.enter();
    let mut args = params
        .get("arguments")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    // P1 写入整合：owned 克隆——整合 hook 需注入 supersedes_id（原 & 借用不可变）
    let mut safe_args: serde_json::Map<String, serde_json::Value> = args.clone();

    // 性能插桩（MEMORIA_TRACE=1 激活）：分段计时定位热路径等待
    let trace_on = std::env::var("MEMORIA_TRACE").as_deref() == Ok("1");
    let t_start = std::time::Instant::now();

    // 鉴权：同步 SQLite 查询，必须隔离到阻塞线程池，否则会占住 async worker
    // 导致整服务冻结（initialize/tools/list 全卡）。
    let auth_result = authenticate_async(state, agent_id, agent_key).await;
    if trace_on {
        eprintln!("[trace] {} auth +{:?}", tool, t_start.elapsed());
    }

    let auth = match auth_result {
        Some(a) => a,
        None => {
            spawn_audit(
                state,
                agent_id,
                tool,
                &serde_json::to_string(&args).unwrap_or_else(|_| format!("{:?}", args)),
                false,
            );
            return rpc_error(
                id,
                -32001,
                "Authentication failed. Send X-Agent-Id and X-Agent-Key headers.",
            );
        }
    };

    // 自省工具：仅返回调用者自身命名空间授权，无需命名空间参数，跳过 ns 门控
    if tool == "get_allowed_ns" {
        let text = serde_json::json!({
            "agent_id": auth.agent_id,
            "allowed_ns": auth.allowed_ns,
        })
        .to_string();
        spawn_audit(
            state,
            agent_id,
            tool,
            &format!("agent_id={}", auth.agent_id),
            true,
        );
        return rpc_ok_text(id, &text);
    }

    // P1-④ ns 门控：依据 NsPolicy 矩阵决定 namespace 来源与是否校验（去 unwrap_or("default")）
    let ns_policy = crate::permissions::matrix_lookup(tool).map(|e| e.ns_policy.clone());
    let ns: &str = match ns_policy {
        // 无命名空间概念的工具：用调用者主命名空间占位，跳过校验
        Some(crate::permissions::NsPolicy::None) => auth
            .allowed_ns
            .first()
            .map(|s| s.as_str())
            .unwrap_or("default"),
        // NamespaceArg 及其它需按 namespace 门控的变体：要求调用方显式传 namespace；
        // 若缺省则回退到调用者主授权 ns（禁止静默落到 "default" 造成跨租户串写）。
        Some(_) => match safe_args
            .get("namespace")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        {
            Some(n) => n,
            None => {
                match auth
                    .allowed_ns
                    .iter()
                    .map(|s| s.as_str())
                    .find(|s| !s.is_empty() && *s != "*")
                {
                    Some(primary) => primary,
                    None => {
                        spawn_audit(
                            state,
                            agent_id,
                            tool,
                            &serde_json::to_string(&args).unwrap_or_else(|_| format!("{:?}", args)),
                            false,
                        );
                        return rpc_error(id, -32002, "Namespace argument required for this tool.");
                    }
                }
            }
        },
        // 未在矩阵登记的工具：维持历史行为（默认 default + 校验），避免误伤
        None => safe_args
            .get("namespace")
            .and_then(|v| v.as_str())
            .unwrap_or("default"),
    };
    let ns_authorized = match ns_policy {
        Some(crate::permissions::NsPolicy::None) => true, // 无 ns 概念，跳过校验
        _ => auth::check_ns_access(&auth, ns),
    };
    if !ns_authorized {
        spawn_audit(
            state,
            agent_id,
            tool,
            &serde_json::to_string(&args).unwrap_or_else(|_| format!("{:?}", args)),
            false,
        );
        return rpc_error(id, -32002, &format!("Namespace '{}' not authorized.", ns));
    }
    // ── D0-NS R4（2026-11-07）：写入类工具统一策略层 ──
    // 补上 agent-core 侧 `resolve_memory_ns` 显式分支在生产链路不可达的缺口：
    // 该分支（含 write_deny_ns 封存）因 caller_ns 恒传 explicit=None 永不触发，
    // 直连 MCP 传 namespace="agent/user" 仍可写封存桶。此处覆盖所有 MCP 入口：
    //   * 封存名单对 admin 同样禁止写入；
    //   * 写授权只允许 ==/子级，禁止祖先方向（父级共享桶越权写）。
    // 只读白名单工具与 NsPolicy::None 工具不受影响——读历史数据不受限。
    let ns_governed = !matches!(ns_policy, Some(crate::permissions::NsPolicy::None));
    if ns_governed && !crate::permissions::is_sealed_read_tool(tool) {
        if let Err(reason) = auth::check_ns_write(&auth, ns) {
            spawn_audit(
                state,
                agent_id,
                tool,
                &serde_json::to_string(&args).unwrap_or_else(|_| format!("{:?}", args)),
                false,
            );
            return rpc_error(id, -32002, &reason);
        }
    }
    // P1：转为 owned，断开对 safe_args 的借用——后续整合 hook 需可变注入 supersedes_id
    let ns = ns.to_string();

    // ── P2：memory_graph_query —— Kuzu 时序图谱代理（异步早返回，不进 dispatch）──
    // entity → /neighbors 多跳；cypher → /query 只读；缺省 → /stats。sidecar 不可用 → 错误 JSON（不挂起）。
    if tool == "memory_graph_query" {
        // NS 对齐 P3（2026-11-08）：Kuzu 边车缺位补偿——原生 ns-scoped 图谱查询，
        // 直查 entities/entity_mentions/entity_edges（自带 namespace 列，硬过滤）。
        // cypher 模式需要 Kuzu（未部署）：明确报错，不再代理到不存在的全局存储
        // （顺带消灭"cypher 绕过 ns 过滤读全局图谱"的门禁问题）。
        let has_cypher = safe_args
            .get("cypher")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);
        if has_cypher {
            spawn_audit(state, agent_id, tool, &format!("ns={} mode=cypher", ns), false);
            return rpc_ok_text(
                id,
                &serde_json::json!({
                    "error": "cypher 模式需要 Kuzu 边车（当前未部署）。请改用 entity 查邻居，或留空查统计。"
                })
                .to_string(),
            );
        }
        let entity_arg = safe_args
            .get("entity")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let depth = safe_args
            .get("depth")
            .and_then(|v| v.as_u64())
            .unwrap_or(1)
            .clamp(1, 3) as i64;
        let ns_exact = ns.to_string();
        let ns_prefix = format!("{}/", ns_exact);
        let pool = state.pool.clone();
        let ns_for_task = ns_exact.clone();
        let prefix_for_task = ns_prefix.clone();
        let entity_for_task = entity_arg.clone();
        let graph_json = tokio::task::spawn_blocking(move || {
            let conn = match pool.get() {
                Ok(c) => c,
                Err(e) => return serde_json::json!({"error": format!("pool: {e}")}),
            };
            // 统计口径：ns 精确 + 子树（org 共享子树一并可见）
            let ent_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM entities WHERE namespace=?1 OR namespace LIKE ?2||'/%'",
                    rusqlite::params![ns_for_task, ns_prefix],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let edge_count: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM entity_edges WHERE namespace=?1 OR namespace LIKE ?2||'/%'",
                    rusqlite::params![ns_for_task, ns_prefix],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            if entity_for_task.is_empty() {
                let mut by_type = std::collections::BTreeMap::new();
                if let Ok(mut stmt) = conn.prepare(
                    "SELECT entity_type, COUNT(*) FROM entities \
                     WHERE namespace=?1 OR namespace LIKE ?2||'/%' GROUP BY entity_type",
                ) {
                    if let Ok(rows) = stmt.query_map(rusqlite::params![ns_for_task, ns_prefix], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                    }) {
                        for row in rows.flatten() {
                            by_type.insert(row.0, row.1);
                        }
                    }
                }
                return serde_json::json!({
                    "stats": {
                        "namespace": ns_for_task,
                        "entities": ent_count,
                        "edges": edge_count,
                        "by_type": by_type,
                    }
                });
            }
            // neighbors：实体名（name 或 aliases 精确段）起步，最多 depth 跳
            let seed_ids: Vec<String> = {
                let mut stmt = match conn.prepare(
                    "SELECT id FROM entities \
                     WHERE (namespace=?1 OR namespace LIKE ?2||'/%') \
                     AND (name=?3 OR (','||aliases||',') LIKE '%,'||?3||',%')",
                ) {
                    Ok(s2) => s2,
                    Err(e) => return serde_json::json!({"error": format!("seed: {e}")}),
                };
                match stmt.query_map(rusqlite::params![ns_for_task, ns_prefix, entity_for_task], |r| {
                    r.get::<_, String>(0)
                }) {
                    Ok(rows) => rows.flatten().collect(),
                    Err(e) => return serde_json::json!({"error": format!("seed q: {e}")}),
                }
            };
            if seed_ids.is_empty() {
                return serde_json::json!({
                    "error": format!("实体「{}」在当前命名空间不存在", entity_for_task),
                    "hint": "检查名称，或该实体的记忆尚未抽取实体",
                });
            }
            let mut hops = std::collections::HashMap::new();
            for id in &seed_ids {
                hops.insert(id.clone(), 0i64);
            }
            let mut frontier = seed_ids.clone();
            for hop in 1..=depth {
                if frontier.is_empty() {
                    break;
                }
                let ph = frontier.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let q2 = format!(
                    "SELECT DISTINCT CASE WHEN source_entity_id IN ({ph}) THEN target_entity_id \
                     ELSE source_entity_id END AS nid FROM entity_edges \
                     WHERE (source_entity_id IN ({ph}) OR target_entity_id IN ({ph})) \
                     AND (namespace=?1 OR namespace LIKE ?2||'/%')",
                    ph = ph,
                );
                let mut params2: Vec<String> = Vec::new();
                params2.push(ns_for_task.clone());
                params2.push(ns_prefix.clone());
                params2.extend(frontier.clone());
                let qp: Vec<&str> = params2.iter().map(|x| x.as_str()).collect();
                if let Ok(mut stmt) = conn.prepare(&q2) {
                    if let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(qp.iter()), |r| {
                        r.get::<_, String>(0)
                    }) {
                        let mut next = Vec::new();
                        for nid in rows.flatten() {
                            if !hops.contains_key(&nid) {
                                hops.insert(nid.clone(), hop);
                                next.push(nid);
                            }
                        }
                        frontier = next;
                    }
                }
            }
            let ids: Vec<String> = hops.keys().cloned().collect();
            let ph = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            let mut nodes = Vec::new();
            {
                let q = format!(
                    "SELECT id, entity_type, name, summary FROM entities WHERE id IN ({ph})"
                );
                if let Ok(mut stmt) = conn.prepare(&q) {
                    let qp: Vec<&str> = ids.iter().map(|x| x.as_str()).collect();
                    if let Ok(rows) =
                        stmt.query_map(rusqlite::params_from_iter(qp.iter()), |r| {
                            Ok(serde_json::json!({
                                "id": r.get::<_, String>(0)?,
                                "type": r.get::<_, String>(1)?,
                                "name": r.get::<_, String>(2)?,
                                "summary": r.get::<_, String>(3)?,
                            }))
                        })
                    {
                        for n in rows.flatten() {
                            nodes.push(n);
                        }
                    }
                }
            }
            let mut edges = Vec::new();
            {
                let q = format!(
                    "SELECT source_entity_id, target_entity_id, relation_type, weight \
                     FROM entity_edges WHERE namespace=?1 OR namespace LIKE ?2||'/%'"
                );
                if let Ok(mut stmt) = conn.prepare(&q) {
                    if let Ok(rows) = stmt.query_map(
                        rusqlite::params![ns_for_task, ns_prefix],
                        |r| {
                            Ok(serde_json::json!({
                                "source": r.get::<_, String>(0)?,
                                "target": r.get::<_, String>(1)?,
                                "relation": r.get::<_, String>(2)?,
                                "weight": r.get::<_, f64>(3)?,
                            }))
                        },
                    ) {
                        for e in rows.flatten() {
                            let src = e["source"].as_str().unwrap_or("").to_string();
                            let dst = e["target"].as_str().unwrap_or("").to_string();
                            if hops.contains_key(&src) && hops.contains_key(&dst) {
                                edges.push(e);
                            }
                        }
                    }
                }
            }
            serde_json::json!({
                "namespace": ns_for_task,
                "root": entity_for_task,
                "hops": depth,
                "nodes": nodes,
                "edges": edges,
            })
        })
        .await
        .unwrap_or_else(|_| serde_json::json!({"error": "graph join failed"}));
        let text = serde_json::to_string(&graph_json)
            .unwrap_or_else(|_| "{\"error\":\"graph serialize failed\"}".to_string());
        spawn_audit(
            state,
            agent_id,
            tool,
            &format!("ns={} entity={} depth={}", ns, entity_arg, depth),
            !text.contains("\"error\""),
        );
        return rpc_ok_text(id, &text);
    }

    // Bridge 工具 → 异步转发（网络 I/O，留在 async worker，正确 yield）
    if BRIDGE_TOOLS.contains(&tool) {
        let text = forward_to_bridge(state, tool, &safe_args).await;
        let allowed = !text.contains(r#""error""#);
        spawn_audit(
            state,
            agent_id,
            tool,
            &serde_json::to_string(&args).unwrap_or_else(|_| format!("{:?}", args)),
            allowed,
        );
        return rpc_ok_text(id, &text);
    }

    // P3-0: 查询时注入 query embedding（在 async 上下文，早于 spawn_blocking）。
    // 这是评测报告「HNSW 未生效」的根因修复点：原 MCP 路径从不生成 query 向量，
    // 导致 semantic_search 的 QueryCache 恒为空、HNSW 那 1174 个向量永不参与融合排序。
    // 此处异步调本地嵌入服务拿到向量写入共享 QueryCache，dispatch 内的 hybrid_search
    // 即可让语义信号真正参与 RRF 融合。未配置 MEMORIA_EMBEDDING_URL 或服务不可用 → 静默降级。
    if (tool == "memory_search" || tool == "memory_search_v2" || tool == "memory_recall")
        && !state.embedding_url.is_empty()
    {
        if let Some(q) = safe_args.get("query").and_then(|v| v.as_str()) {
            if !q.is_empty() {
                let t_emb = std::time::Instant::now();
                if let Some(qvec) =
                    embed_query(&state.http_client, &state.embedding_url, q, hyde_enabled()).await
                {
                    state.query_cache.put(q, qvec);
                }
                if trace_on {
                    eprintln!("[trace] {} query-embed +{:?}", tool, t_emb.elapsed());
                }
            }
        }
    }

    // P3-0 写入侧嵌入（与查询侧对称）：memory_remember 时把 content 向量注入共享 QueryCache，
    // 使 remember_with_dedup 能正常落表 + 入 HNSW。这是「写入侧从不嵌入、HNSW 恒空」根因的
    // 另一半修复——benchmark / 独立 HTTP 部署只传 content，从不预缓存向量，导致记忆写入后
    // 索引里永远没有它的向量。此处异步调本地嵌入服务补齐，未配置/不可用则静默降级。
    // 2026-08-06：扩展到 memory_observe（其近义去重依赖写入侧向量，防观察流相似变体堆积）。
    if (tool == "memory_remember" || tool == "memory" || tool == "memory_observe")
        && !state.embedding_url.is_empty()
    {
        let text = if tool == "memory_observe" {
            safe_args.get("dialog").and_then(|v| v.as_str())
        } else {
            safe_args.get("content").and_then(|v| v.as_str())
        };
        if let Some(c) = text {
            if !c.is_empty() {
                if let Some(cvec) =
                    embed_query(&state.http_client, &state.embedding_url, c, false).await
                {
                    state.query_cache.put(c, cvec);
                }
            }
        }
    }

    // ── P1 写入整合（mem0 式，env 门控 + fail-open）────────────────────────
    // 仅 MEMORIA_CONSOLIDATION_URL 非空时启用：语义检索 top-K 既有候选 → LLM 判
    // ADD/UPDATE/NOOP。UPDATE 注入 supersedes_id 走既有显式取代链；NOOP 在无显式取代目标时
    // 直接返回不落库；LLM 任何失败 → 原生 ADD（哑存储兜底）。实体/关系抽取缓存到 consolidation_decision，
    // 插入成功后 fire-and-forget 转发 Kuzu 图谱与 SQLite 实体表（P2）。
    let mut consolidation_decision: Option<crate::consolidation::Decision> = None;
    if (tool == "memory_remember" || tool == "memory") && !state.consolidation_url.is_empty() {
        let content = safe_args.get("content").and_then(|v| v.as_str()).unwrap_or("");
        if !content.is_empty() {
            let content_len = content.len();
            let content_owned = content.to_string();
            let t_cons = std::time::Instant::now();
            let ns_owned = ns.to_string();
            let st_cand = state.clone();
            let qv = state.query_cache.get(&content_owned);
            let candidates = tokio::task::spawn_blocking(move || -> Vec<(String, String)> {
                let Some(qv) = qv else { return vec![] };
                let Ok(hits) = st_cand.hnsw.search(&qv, 8) else { return vec![] };
                let Ok(conn) = st_cand.pool.get() else { return vec![] };
                let mut out = Vec::new();
                for (mid, _dist) in hits {
                    let row: Option<(String, String)> = conn
                        .query_row(
                            "SELECT namespace, content FROM memories WHERE id = ? AND superseded_by IS NULL",
                            [&mid],
                            |r| Ok((r.get(0)?, r.get(1)?)),
                        )
                        .ok();
                    if let Some((cand_ns, cand_content)) = row {
                        if cand_ns == ns_owned && !cand_content.trim().is_empty() {
                            out.push((mid, cand_content));
                        }
                    }
                }
                out
            })
            .await
            .unwrap_or_default();
            let decision = crate::consolidation::classify(
                &state.http_client,
                &state.consolidation_url,
                &state.consolidation_model,
                &state.consolidation_key,
                &content_owned,
                &candidates,
            )
            .await;
            if trace_on {
                eprintln!(
                    "[trace] {} consolidation +{:?} (candidates={} decision={:?})",
                    tool,
                    t_cons.elapsed(),
                    candidates.len(),
                    decision.as_ref().map(|d| d.action.as_str())
                );
            }
            if let Some(d) = decision {
                match d.action.as_str() {
                    "NOOP" if d.target_id.is_some() => {
                        let tid = d.target_id.as_deref().unwrap_or_default();
                        let explicit = safe_args
                            .get("supersedes_id")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string();
                        match resolve_noop_supersede(&explicit) {
                            NoopSupersedeResolution::Drop => {
                                crate::consolidation::record_decision(
                                    &state.pool,
                                    &ns,
                                    "NOOP",
                                    Some(tid),
                                    &d.reason,
                                    content_len,
                                    t_cons.elapsed().as_millis() as u64,
                                );
                                // 重复：不落库，直接返回既有记忆 id。
                                // 无目标的 NOOP 已在 parse 层拒绝（fail-open ADD），此处双保险
                                let resp = serde_json::json!({
                                    "status": "remembered",
                                    "id": d.target_id.clone().unwrap_or_default(),
                                    "action": "no_change_consolidated",
                                    "reason": d.reason,
                                })
                                .to_string();
                                spawn_audit(
                                    state,
                                    agent_id,
                                    tool,
                                    &serde_json::to_string(&safe_args).unwrap_or_default(),
                                    true,
                                );
                                return rpc_ok_text(id, &resp);
                            }
                            NoopSupersedeResolution::KeepExplicit => {
                                let reason = format!(
                                    "调用方已显式指定取代目标，未采用不落库判定({})：{}",
                                    tid, d.reason
                                );
                                crate::consolidation::record_decision(
                                    &state.pool,
                                    &ns,
                                    "NOOP_KEEP_EXPLICIT",
                                    Some(tid),
                                    &reason,
                                    content_len,
                                    t_cons.elapsed().as_millis() as u64,
                                );
                                // 照常进入 dispatch 写入路径，由原有校验应用调用方的 supersedes_id。
                                // 不设置 consolidation_decision：NOOP 判定认为内容无新增信息，
                                // 不把其抽取的实体/关系转发到 Kuzu 与 SQLite 实体表。
                            }
                        }
                    }
                    "UPDATE" => {
                        // 目标预校验（存在 + 同 ns + 现行 tip）；无效目标降级 ADD（防 LLM 幻觉卡死写入）
                        if let Some(tid) = d.target_id.clone() {
                            let st_v = state.clone();
                            let ns_v = ns.to_string();
                            let tid_v = tid.clone();
                            let valid = tokio::task::spawn_blocking(move || {
                                let Ok(conn) = st_v.pool.get() else { return false };
                                conn.query_row(
                                    "SELECT 1 FROM memories WHERE id = ? AND namespace = ? AND superseded_by IS NULL",
                                    [&tid_v, &ns_v],
                                    |_| Ok(()),
                                )
                                .is_ok()
                            })
                            .await
                            .unwrap_or(false);
                            let explicit = safe_args
                                .get("supersedes_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            match resolve_update_supersede(&explicit, &tid, valid) {
                                UpdateSupersedeResolution::Adopt(tid) => {
                                    safe_args.insert("supersedes_id".into(), serde_json::json!(tid));
                                    crate::consolidation::record_decision(
                                        &state.pool,
                                        &ns,
                                        "UPDATE",
                                        Some(tid.as_str()),
                                        &d.reason,
                                        content_len,
                                        t_cons.elapsed().as_millis() as u64,
                                    );
                                }
                                UpdateSupersedeResolution::KeepExplicit(_) => {
                                    let reason = format!(
                                        "调用方已显式指定取代目标，未采用整合目标({})：{}",
                                        tid, d.reason
                                    );
                                    crate::consolidation::record_decision(
                                        &state.pool,
                                        &ns,
                                        "UPDATE_KEEP_EXPLICIT",
                                        Some(tid.as_str()),
                                        &reason,
                                        content_len,
                                        t_cons.elapsed().as_millis() as u64,
                                    );
                                }
                                UpdateSupersedeResolution::BadTarget => {
                                    crate::consolidation::record_decision(
                                        &state.pool,
                                        &ns,
                                        "UPDATE_BAD_TARGET",
                                        Some(tid.as_str()),
                                        &d.reason,
                                        content_len,
                                        t_cons.elapsed().as_millis() as u64,
                                    );
                                }
                            }
                        }
                    }
                    action => {
                        crate::consolidation::record_decision(
                            &state.pool,
                            &ns,
                            action,
                            d.target_id.as_deref(),
                            &d.reason,
                            content_len,
                            t_cons.elapsed().as_millis() as u64,
                        );
                    }
                }
                // NOOP 判定（含 NOOP_KEEP_EXPLICIT）代表无新增事实，不转发实体/关系抽取；
                // 其余判定照常缓存实体/关系供落库后转发。
                if d.action != "NOOP" {
                    consolidation_decision = Some(d);
                }
            } else {
                // LLM 失败/解析失败 → fail-open 原生 ADD，但必须可观测
                crate::consolidation::record_decision(
                    &state.pool,
                    &ns,
                    "FAIL_OPEN",
                    None,
                    "classify returned None",
                    content_len,
                    t_cons.elapsed().as_millis() as u64,
                );
            }
        }
    }

    // P0 修复：dispatch 内含同步重计算（FTS5 / HNSW 语义检索等）+ audit_log 同步写，
    // 全部隔离到阻塞线程池，避免占住 async worker 导致整服务冻结。
    let st = state.clone();
    let tool_owned = tool.to_string();
    let args_owned = safe_args.clone();
    let auth_owned = auth.clone();
    let agent_id_owned = agent_id.to_string();
    let t_disp = std::time::Instant::now();
    let text = match tokio::task::spawn_blocking(move || {
        if trace_on {
            eprintln!("[trace] {} spawn_blocking-queue +{:?}", tool_owned, t_disp.elapsed());
        }
        let t_run = std::time::Instant::now();
        let text = dispatch(&st, &tool_owned, &args_owned, &auth_owned);
        if trace_on {
            eprintln!("[trace] {} dispatch-run +{:?}", tool_owned, t_run.elapsed());
        }
        let allowed = !text.contains(r#""error""#);
        // P0 修复（终极）：闭包内若 dispatch 已对 auth_pool 写过（如 register_agent），
        // 再同步调 auth::audit_log 写同一池 → WAL 串行写下第二次写死等第一次写锁释放，
        // 导致 spawn_blocking 的 .await 卡到超时（实测 40s）。改为 fire-and-forget，
        // 审计在独立阻塞线程异步写，与 get_allowed_ns / 鉴权失败分支保持一致，不阻塞响应。
        // 审计参数改用标准 JSON（而非 Rust Debug 格式）：Debug 串如
        // `Object({"api_key": String("...")})` 会让 sanitize_params 走非 JSON 分支，
        // 其 value 提取在 `:` 后第一个空格截断 → 只把空格打码、真实密钥明文落库。
        // 改成 JSON 后走 sanitize_json_value 分支，按值正确打码（secret 卫生）。
        spawn_audit(
            &st,
            &agent_id_owned,
            &tool_owned,
            &serde_json::to_string(&args_owned).unwrap_or_else(|_| format!("{:?}", args_owned)),
            allowed,
        );
        text
    })
    .await
    {
        Ok(t) => t,
        Err(_) => "{\"error\":\"dispatch task panicked\"}".to_string(),
    };

    // ── P2：插入成功后把抽取的实体/关系 fire-and-forget 转发（Kuzu + SQLite 实体表）──
    if let Some(dec) = consolidation_decision.take() {
        let remembered_ok = text.contains("\"status\":\"remembered\"");
        if (remembered_ok) && (!dec.entities.is_empty() || !dec.edges.is_empty()) {
            let resp: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::Value::Null);
            if let Some(mid) = resp.get("id").and_then(|i| i.as_str()).map(|s| s.to_string()) {
                let st_g = state.clone();
                let ns_g = ns.to_string();
                let gurl = state.graph_url.trim_end_matches('/').to_string();
                tokio::spawn(async move {
                    // 1) Kuzu sidecar（图查询面）
                    let body = serde_json::json!({
                        "namespace": ns_g,
                        "memory_id": mid,
                        "entities": dec.entities.iter()
                            .map(|e| serde_json::json!({"name": e.name, "etype": e.etype}))
                            .collect::<Vec<_>>(),
                        "edges": dec.edges.iter()
                            .map(|e| serde_json::json!({"subject": e.subject, "predicate": e.predicate,
                                 "obj": e.obj, "valid_from": e.valid_from, "valid_to": e.valid_to}))
                            .collect::<Vec<_>>(),
                    });
                    let _ = st_g
                        .http_client
                        .post(format!("{}/upsert", gurl))
                        .timeout(std::time::Duration::from_secs(5))
                        .json(&body)
                        .send()
                        .await;
                    // 2) SQLite 实体表（entity_* MCP 工具的数据面），阻塞线程池
                    let st_s = st_g.clone();
                    let mid_s = mid.clone();
                    let ents = dec.entities.clone();
                    let egs = dec.edges.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        use chrono::Local;
                        let Ok(conn) = st_s.pool.get() else { return };
                        let now = Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                        let mut ensure = |name: &str, etype: &str| -> Option<String> {
                            let eid = crate::consolidation::auto_entity_id(&ns_g, name);
                            let _ = conn.execute(
                                "INSERT INTO entities (id, namespace, entity_type, name) VALUES (?, ?, ?, ?) \
                                 ON CONFLICT(id) DO UPDATE SET entity_type = excluded.entity_type",
                                rusqlite::params![eid, ns_g, etype, name],
                            );
                            Some(eid)
                        };
                        for e in &ents {
                            if let Some(eid) = ensure(&e.name, &e.etype) {
                                let _ = conn.execute(
                                    "INSERT INTO entity_mentions (entity_id, memory_id, context, namespace) \
                                     SELECT ?, ?, '', ? WHERE NOT EXISTS \
                                     (SELECT 1 FROM entity_mentions WHERE entity_id = ? AND memory_id = ?)",
                                    rusqlite::params![eid, mid_s, ns_g, eid, mid_s],
                                );
                            }
                        }
                        for ed in &egs {
                            let se = ensure(&ed.subject, "other");
                            let oe = ensure(&ed.obj, "other");
                            if let (Some(se), Some(oe)) = (se, oe) {
                                let vf = if ed.valid_from.is_empty() { now.clone() } else { ed.valid_from.clone() };
                                let _ = conn.execute(
                                    "INSERT INTO entity_edges (namespace, source_entity_id, target_entity_id, \
                                     relation_type, weight, evidence, valid_from, valid_to) \
                                     VALUES (?, ?, ?, ?, 1.0, ?, ?, ?) \
                                     ON CONFLICT(namespace, source_entity_id, target_entity_id, relation_type) \
                                     DO UPDATE SET weight = 1.0, evidence = excluded.evidence",
                                    rusqlite::params![ns_g, se, oe, ed.predicate,
                                        format!("auto:{}", mid_s), vf, ed.valid_to],
                                );
                            }
                        }
                    })
                    .await;
                });
            }
        }
    }

    rpc_ok_text(id, &text)
}

/// 鉴权（同步 SQLite 查询隔离到阻塞线程池，不占 async worker）
async fn authenticate_async(
    state: &Arc<AppState>,
    agent_id: &str,
    agent_key: &str,
) -> Option<auth::AuthResult> {
    let st = state.clone();
    let a = agent_id.to_string();
    let k = agent_key.to_string();
    tokio::task::spawn_blocking(move || auth::authenticate(&st.auth_pool, &a, &k).ok())
        .await
        .unwrap_or(None)
}

/// 审计日志写入（P2-12 背压）：经有界通道发送给 worker，fire-and-forget 不阻塞调用方。
/// 通道满（默认 1024）时丢弃该条审计（审计为尽力而为，不阻塞业务响应）。
fn spawn_audit(state: &Arc<AppState>, agent_id: &str, tool: &str, params: &str, allowed: bool) {
    let ev = AuditEvent {
        agent_id: agent_id.to_string(),
        tool: tool.to_string(),
        params: params.to_string(),
        allowed,
    };
    if let Err(e) = state.audit_tx.try_send(ev) {
        eprintln!("[Memoria][audit] dropped (channel full): {}", e);
    }
}

/// P1-4：Dream 阶段 ns 限流（per-(phase, namespace) cooldown，秒）。
/// 各阶段可通过环境变量 `MEMORIA_DREAM_COOLDOWN_<PHASE>` 覆盖，默认：
///   consolidate / entity_extract / graph = 300s，decay = 60s。
fn dream_cooldown(phase: &str) -> u64 {
    let key = format!("MEMORIA_DREAM_COOLDOWN_{}", phase.to_uppercase());
    if let Ok(v) = std::env::var(&key) {
        if let Ok(secs) = v.parse::<u64>() {
            return secs;
        }
    }
    // 兜底（未设环境变量时）
    if let Ok(v) = std::env::var("MEMORIA_DREAM_COOLDOWN_DEFAULT") {
        if let Ok(secs) = v.parse::<u64>() {
            return secs;
        }
    }
    match phase {
        "decay" => 60,
        // consolidate 追平会连续多轮推进游标；300s 冷却会导致更新被静默拒绝、同批 observation 反复写 pattern
        "consolidate" => 0,
        _ => 300,
    }
}

/// P2-2：结构化配额超限错误。spawn_audit 会将其记 `allowed=false`（denied），
/// 形成滥用可见性；客户端可据 `retry_after_sec` 退避。
fn quota_error_json(kind: &str, limit: u64, retry_after_sec: u64) -> String {
    serde_json::to_string(&serde_json::json!({
        "status": "error",
        "code": "quota_exceeded",
        "message": format!("namespace quota exceeded for '{}' (limit {} per window)", kind, limit),
        "kind": kind,
        "limit": limit,
        "retry_after_sec": retry_after_sec,
    }))
    .unwrap_or_default()
}

/// P2-2：配额闸门。写/搜对 admin 豁免（避免运维自锁）；备份本身已 admin 门禁，
/// 故备份配额对所有人生效（限制备份频率、防备份风暴）。返回 true=放行。
fn quota_gate(state: &Arc<AppState>, ns: &str, kind: &str, role: &str) -> Option<String> {
    if kind != memoria_core::quota::KIND_BACKUP && role == "admin" {
        return None; // admin 免写/搜配额
    }
    match memoria_core::quota::check_quota(&state.pool, ns, kind) {
        Ok(()) => None,
        Err(e) => Some(quota_error_json(kind, e.limit, e.retry_after_sec)),
    }
}

/// F1a：召回命中后异步批量回写 access_count + last_recalled（不阻塞召回响应）。
/// 克隆 pool 在 spawn_blocking 单事务提交；失败仅告警，不影响召回结果。
/// 若不在 tokio runtime 内（如部分测试），退化为同步提交。
fn record_recall_access(state: &Arc<AppState>, fused: &[search::rrf::FusedResult]) {
    if fused.is_empty() {
        return;
    }
    let ids: Vec<String> = fused.iter().map(|r| r.memory_id.clone()).collect();
    let pool = state.pool.clone();
    let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let task = move || {
        if let Ok(conn) = pool.get() {
            if let Ok(tx) = conn.unchecked_transaction() {
                for id in &ids {
                    let _ = tx.execute(
                        "UPDATE memories SET access_count = access_count + 1, last_recalled = ? WHERE id = ?",
                        rusqlite::params![now.as_str(), id.as_str()],
                    );
                }
                let _ = tx.commit();
            }
        }
    };
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            let _ = h.spawn_blocking(move || task());
        }
        Err(_) => {
            task();
        }
    }
}

fn dispatch(
    state: &Arc<AppState>,
    tool: &str,
    args: &serde_json::Map<String, serde_json::Value>,
    _auth: &AuthResult,
) -> String {
    let ns = args
        .get("namespace")
        .and_then(|v| v.as_str())
        .unwrap_or("default");

    match tool {
        "memory_search" | "memory_search_v2" | "memory_recall" => {
            // P2-2 配额：搜索 QPS（admin 豁免）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_SEARCH, &_auth.role)
            {
                return err;
            }
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let max_results = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(5) as u32;
            let tags_filter: Option<Vec<String>> = args.get("tags").and_then(|v| {
                // tags 可以是 JSON 数组 ["a","b"] 或 JSON 字符串 "[\"a\",\"b\"]"
                if let Some(arr) = v.as_array() {
                    Some(
                        arr.iter()
                            .filter_map(|t| t.as_str().map(String::from))
                            .collect(),
                    )
                } else if let Some(s) = v.as_str() {
                    // 尝试作为 JSON 数组字符串解析
                    Some(serde_json::from_str::<Vec<String>>(s).unwrap_or_default())
                } else {
                    None
                }
            });

            // P0-2 (§14.1 Q2): 默认不传 as_of → hybrid 走 is_latest_now（superseded_by IS NULL + 当前有效），
            // 即默认检索只见「当前真值」；显式 as_of → visible_as_of（仅 valid_*，含后来被取代的历史真值）。
            // include_superseded 默认 false（可由 MCP 参数开启以查看历史）。
            let as_of: Option<&str> = args.get("as_of").and_then(|v| v.as_str());
            let include_superseded = args
                .get("include_superseded")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // P1-b：待确认记忆默认不可见，显式 include_pending=true 补回
            let include_pending = args
                .get("include_pending")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            // P0-stage2：cross-encoder 重排（env MEMORIA_RERANK_ENABLED）。
            // 开启时用更大候选池(rerank_pool)调 hybrid，重排后再截断到 max_results。
            let rerank_on = rerank_enabled();
            let search_depth = if rerank_on {
                env_u32_def("MEMORIA_RERANK_POOL", 100).max(max_results)
            } else {
                max_results
            };
            let t_hybrid = std::time::Instant::now();
            // Phase A P0-2（WeKnora 吸收）：带降级报告的召回——outcome/dropped
            // 随响应透传，「为什么结果是空的」不再只活在日志里。
            let (mut fused, mut recall_report) = match search::hybrid::hybrid_search_reported(
                &state.pool,
                query,
                ns,
                search_depth,
                Some(&state.hnsw),
                Some(&state.hype_hnsw),
                Some(&state.query_cache),
                as_of,
                include_superseded,
                include_pending,
            ) {
                Ok(v) => v,
                Err(e) => {
                    let mut rep = search::hybrid::RecallReport::default();
                    rep.outcome = "no_candidates".to_string();
                    rep.dropped.push(format!("hybrid_error: {e}"));
                    (Vec::new(), rep)
                }
            };
            if std::env::var("MEMORIA_TRACE").as_deref() == Ok("1") {
                eprintln!("[trace] {} hybrid_search +{:?} (fused={})",
                    tool, t_hybrid.elapsed(), fused.len());
            }

            // stage-2 重排：在宽候选池上用 cross-encoder 重排，再交回 tags 过滤 + take(max_results)。
            // 仅改变相对序，不增删候选；失败则保留 hybrid 原序（优雅降级）——
            // Phase A P0-2：降级同时写入 recall_report（可观测，不再只影响顺序）。
            if rerank_on && fused.len() > 1 {
                let docs: Vec<String> = fused.iter().map(|r| r.content.clone()).collect();
                match block_on_rerank(&state.http_client, &rerank_url(), query, &docs) {
                    Some(scored) => {
                        let mut order_score: Vec<f64> = vec![0.0; fused.len()];
                        for (i, s) in scored {
                            if i < order_score.len() {
                                order_score[i] = s;
                            }
                        }
                        let mut idxs: Vec<usize> = (0..fused.len()).collect();
                        idxs.sort_by(|&a, &b| {
                            order_score[b]
                                .partial_cmp(&order_score[a])
                                .unwrap_or(std::cmp::Ordering::Equal)
                        });
                        let reord: Vec<search::rrf::FusedResult> =
                            idxs.into_iter().map(|i| fused[i].clone()).collect();
                        fused = reord;
                    }
                    None => {
                        recall_report.dropped.push("rerank_model_error".to_string());
                    }
                }
            }

            // F1a：异步回写召回命中计数（access_count + last_recalled），不阻塞响应。
            record_recall_access(state, &fused);

            // Tags 过滤（如果有）
            let filtered: Vec<search::rrf::FusedResult> = if let Some(ref tags) = tags_filter {
                if tags.is_empty() {
                    fused
                } else {
                    fused
                        .into_iter()
                        .filter(|r| matches_memory_tags(&state.pool, &r.memory_id, tags))
                        .collect()
                }
            } else {
                fused
            };

            // O6：默认不 enrich ledger；仅 enrich_ledger=true 时可选富化
            let want_ledger = args
                .get("enrich_ledger")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let results: Vec<serde_json::Value> = if want_ledger {
                tools::ledger::enrich_ledger(&state.pool, ns, &filtered)
                    .into_iter()
                    .take(max_results as usize)
                    .map(|mut row| {
                        if let Some(obj) = row.as_object_mut() {
                            let text = obj
                                .get("content")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string();
                            obj.insert(
                                "content".to_string(),
                                serde_json::json!(truncate(&text, 2000)),
                            );
                        }
                        row
                    })
                    .collect()
            } else {
                filtered
                    .iter()
                    .take(max_results as usize)
                    .map(|r| {
                        serde_json::json!({
                            "memory_id": r.memory_id,
                            "content": truncate(&r.content, 2000),
                            "rrf_score": r.rrf_score,
                            "source": r.source,
                            "signal_scores": r.signal_scores,
                            "sem_cos": r.sem_cos,
                            "kw_bm25": r.kw_bm25,
                            "evolved_at": r.evolved_at,
                            "pending_evolution": r.pending_evolution,
                            "primary_channel": r.primary_channel,
                            "channel_scores": r.channel_scores,
                            "access_count": r.access_count,
                            "last_recalled": r.last_recalled,
                            "time_status": r.time_status,
                        })
                    })
                    .collect()
            };
            serde_json::to_string(&serde_json::json!({
                "status": "ok",
                "total_results": filtered.len(),
                "recall": {
                    "outcome": recall_report.outcome,
                    "dropped": recall_report.dropped,
                    "signals": recall_report.signals,
                },
                "results": results,
            }))
            .unwrap_or_default()
        }
        "memory_remember" | "memory" => {
            // P2-2 配额：写入限流（admin 豁免）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_WRITE, &_auth.role) {
                return err;
            }
            let content = args.get("content").and_then(|v| v.as_str()).unwrap_or("");
            let cat = args
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("fact");
            let imp = args.get("importance").and_then(|v| v.as_i64()).unwrap_or(3);
            let src = args.get("source").and_then(|v| v.as_str()).unwrap_or("mcp");
            // tags: 支持 JSON 数组 ["a","b"] 或 JSON 字符串 "[\"a\",\"b\"]"
            let mut tags = if let Some(arr) = args.get("tags").and_then(|v| v.as_array()) {
                serde_json::to_string(arr).unwrap_or_else(|_| "[]".to_string())
            } else if let Some(s) = args.get("tags").and_then(|v| v.as_str()) {
                if s.is_empty() || s == "[]" {
                    "[]".to_string()
                } else {
                    s.to_string()
                }
            } else {
                "[]".to_string()
            };
            // P1-5: 可选时序真值区间
            let valid_from = args.get("valid_from").and_then(|v| v.as_str());
            let valid_to = args.get("valid_to").and_then(|v| v.as_str());
            // O2/O3：event_time 参数 deprecate → 映射为 occurred:YYYY-MM-DD tag，不写列
            if let Some(et) = args.get("event_time").and_then(|v| v.as_str()) {
                if !et.is_empty() {
                    eprintln!(
                        "[Memoria] WARN: event_time param deprecated (O2); mapping to occurred: tag"
                    );
                    if let Some(otag) = tools::ledger::occurred_tag_from_iso(et) {
                        tags = tools::ledger::merge_occurred_tag(&tags, &otag);
                    }
                }
            }
            // P0-4: 显式取代目标（取代指定旧记忆，带 404/403/409 失败模式）
            let supersedes_id = args.get("supersedes_id").and_then(|v| v.as_str());
            let relation = args.get("relation").and_then(|v| v.as_str());
            // PR1（Phase B 前置）：提取压缩元数据（由 agent-core 写入前门填充；Memoria 哑存储，不调 LLM）
            let actor = args.get("actor").and_then(|v| v.as_str());
            let memory_type = args.get("memory_type").and_then(|v| v.as_str());
            let parent_id = args.get("parent_id").and_then(|v| v.as_str());
            let raw_ref = args.get("raw_ref").and_then(|v| v.as_str());
            // P1（WeKnora 吸收）：topic_key 主题收敛 + 确认状态机参数
            let topic_key = args.get("topic_key").and_then(|v| v.as_str());
            let confirm = args.get("confirm").and_then(|v| v.as_bool());
            // P0: 带近义重复检测的 remember
            let body = match tools::remember::remember_with_dedup_ex(
                &state.pool,
                content,
                cat,
                imp,
                src,
                ns,
                &tags,
                Some(&state.hnsw),
                Some(&state.query_cache),
                valid_from,
                valid_to,
                supersedes_id,
                relation,
                actor,
                memory_type,
                parent_id,
                raw_ref,
                tools::remember::WriteExtras {
                    topic_key,
                    confirm,
                },
            ) {
                Ok(result) => {
                    if result.action == "superseded_topic_key" && !result.superseded_ids.is_empty()
                    {
                        // P1-a：主题收敛的 supersede 无相似度语义（key 精确匹配），只列 id
                        let ids: Vec<String> = result
                            .superseded_ids
                            .iter()
                            .map(|id| format!("{{\"id\":\"{id}\"}}"))
                            .collect();
                        format!(
                            r#"{{"status":"remembered","id":"{}","action":"{}","superseded":[{}]}}"#,
                            result.id,
                            result.action,
                            ids.join(",")
                        )
                    } else if result.action == "superseded_near_dup"
                        && !result.superseded_ids.is_empty()
                    {
                        let pairs: Vec<String> = result
                            .superseded_ids
                            .iter()
                            .zip(result.similarities.iter())
                            .map(|(id, sim)| {
                                format!(
                                    "{{\"id\":\"{}\",\"similarity\":{}}}",
                                    id,
                                    (sim * 100.0).round() / 100.0
                                )
                            })
                            .collect();
                        format!(
                            r#"{{"status":"remembered","id":"{}","action":"{}","superseded":[{}]}}"#,
                            result.id,
                            result.action,
                            pairs.join(",")
                        )
                    } else {
                        format!(
                            r#"{{"status":"remembered","id":"{}","action":"{}"}}"#,
                            result.id, result.action
                        )
                    }
                }
                Err(e) => {
                    // P0-4：把 remember_with_dedup 返回的 "404:/403:/409:" 前缀映射为结构化错误码；
                    // 其余（db 写入失败等内部错误）归为 400。
                    let (code, msg) = match e.split_once(':') {
                        Some((prefix, rest)) => match prefix.trim().parse::<u16>() {
                            Ok(c @ (404 | 403 | 409)) => (c, rest.trim().to_string()),
                            _ => (400u16, e.clone()),
                        },
                        None => (400u16, e.clone()),
                    };
                    format!(
                        r#"{{"status":"error","code":{},"message":"{}"}}"#,
                        code, msg
                    )
                }
            };
            body
        }
        "memory_confirm" | "memory_reject" => {
            // P1-b（WeKnora 吸收）：确认状态机。confirm → active（进默认召回）；
            // reject → rejected（软删除：数据保留、召回永不出）。仅同 ns 可操作。
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_WRITE, &_auth.role)
            {
                return err;
            }
            let memory_id = args.get("memory_id").and_then(|v| v.as_str()).unwrap_or("");
            if memory_id.is_empty() {
                return r#"{"status":"error","message":"memory_id required"}"#.to_string();
            }
            let target_status = if tool == "memory_confirm" { "active" } else { "rejected" };
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            // 先验归属 + 存在性（404/403 语义对齐 supersedes_id 的失败模式）
            let owner: Option<(String, Option<String>)> = conn
                .query_row(
                    "SELECT namespace, confirm_status FROM memories WHERE id = ?",
                    rusqlite::params![memory_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .ok();
            match owner {
                None => format!(
                    r#"{{"status":"error","code":404,"message":"memory not found: {}"}}"#,
                    memory_id
                ),
                Some((mem_ns, cstat)) if mem_ns != ns => format!(
                    r#"{{"status":"error","code":403,"message":"cross-namespace: {} not in {}"}}"#,
                    memory_id, ns
                ),
                Some((_, cstat)) => {
                    // 2026-10-04 审查修复：状态机守卫——confirm 仅从 pending 出发，
                    // reject 从 pending/active（含 NULL 视同 active）出发，rejected 为
                    // 终态。此前无守卫：confirm 可复活 rejected（违背"软删除、召回
                    // 永不出"承诺）、可确认已 superseded 的记忆造成状态自相矛盾。
                    let cur = cstat.as_deref().unwrap_or("active");
                    let allowed = match target_status {
                        "active" => cur == "pending",
                        _ => cur == "pending" || cur == "active",
                    };
                    if !allowed {
                        return format!(
                            r#"{{"status":"error","code":409,"message":"confirm_status transition not allowed: {} -> {} (current='{}')"}}"#,
                            cur, target_status, cur
                        );
                    }
                    match conn.execute(
                        "UPDATE memories SET confirm_status = ?1 WHERE id = ?2 AND confirm_status IS ?3",
                        rusqlite::params![target_status, memory_id, cstat],
                    ) {
                        Ok(n) if n > 0 => format!(
                            r#"{{"status":"ok","memory_id":"{}","confirm_status":"{}"}}"#,
                            memory_id, target_status
                        ),
                        Ok(_) => format!(
                            r#"{{"status":"error","code":409,"message":"confirm_status changed concurrently for {}"}}"#,
                            memory_id
                        ),
                        Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
                    }
                }
            }
        }
        "ingest_document" => {
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_WRITE, &_auth.role) {
                return err;
            }
            let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let filename = args
                .get("filename")
                .and_then(|v| v.as_str())
                .unwrap_or("document.txt");
            if text.trim().is_empty() {
                return r#"{"status":"error","code":400,"message":"text required"}"#.to_string();
            }
            // P0-1（2026-10-13）：文档 ingestion 事后嵌。dispatch 是同步函数
            // （spawn_blocking 上下文），用 block_on_embed 阻塞包装调嵌入服务；
            // 每次 ingest 只建一次运行时，块级嵌在闭包内复用。未配置 embed
            // （embedding_url 空）= 降级不嵌，记忆照常写入（fail-open）。
            let emb_url = state.embedding_url.clone();
            let emb_client = state.http_client.clone();
            let embed_fn = move |s: &str| -> Option<Vec<f32>> {
                block_on_embed(&emb_client, &emb_url, s)
            };
            match memoria_core::document::ingest_plain_text(
                &state.pool,
                ns,
                filename,
                text,
                &_auth.agent_id,
                Some(&embed_fn),
                Some(&state.hnsw),
            ) {
                Ok(out) => serde_json::to_string(&serde_json::json!({
                    "status": "ok",
                    "doc_id": out.doc_id,
                    "namespace": out.namespace,
                    "filename": out.filename,
                    "kind": out.kind,
                    "raw_ref": out.raw_ref,
                    "chars": out.chars,
                    "chunk_count": out.chunk_count,
                    "manifest_id": out.manifest_id,
                    "chunk_ids": out.chunk_ids,
                }))
                .unwrap_or_else(|_| r#"{"status":"error","message":"serialize"}"#.to_string()),
                Err(e) => format!(
                    r#"{{"status":"error","code":422,"message":"{}"}}"#,
                    e.replace('"', "'")
                ),
            }
        }
        "memory_profile" => {
            // P0-3：profile_bucket 配额（每 ns ≤10/分钟，admin 豁免，见 §14.1 Q3）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_PROFILE, &_auth.role)
            {
                return err;
            }
            let static_limit = args
                .get("static_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(12) as usize;
            let dynamic_limit = args
                .get("dynamic_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(15) as usize;
            let as_of = args.get("as_of").and_then(|v| v.as_str());
            match tools::profile::memory_profile(
                &state.pool,
                ns,
                static_limit,
                dynamic_limit,
                as_of,
            ) {
                Ok(v) => serde_json::to_string(&v).unwrap_or_else(|_| {
                    "{\"status\":\"error\",\"message\":\"serialize\"}".to_string()
                }),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_context" => {
            // P0-3：profile_bucket 配额（同上）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_PROFILE, &_auth.role)
            {
                return err;
            }
            let query = args.get("query").and_then(|v| v.as_str());
            let recall_k = args.get("recall_k").and_then(|v| v.as_u64()).unwrap_or(3) as u32;
            let include_profile = args
                .get("include_profile")
                .and_then(|v| v.as_bool())
                .unwrap_or(true);
            let static_limit = args
                .get("static_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(12) as usize;
            let dynamic_limit = args
                .get("dynamic_limit")
                .and_then(|v| v.as_u64())
                .unwrap_or(15) as usize;
            let as_of = args.get("as_of").and_then(|v| v.as_str());
            match tools::profile::memory_context(
                &state.pool,
                Some(&state.hnsw),
                Some(&state.hype_hnsw),
                Some(&state.query_cache),
                ns,
                query,
                recall_k,
                include_profile,
                static_limit,
                dynamic_limit,
                as_of,
            ) {
                Ok(v) => serde_json::to_string(&v).unwrap_or_else(|_| {
                    "{\"status\":\"error\",\"message\":\"serialize\"}".to_string()
                }),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_observe" => {
            // P2-2 配额：写入限流（admin 豁免）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_WRITE, &_auth.role) {
                return err;
            }
            let dialog = args.get("dialog").and_then(|v| v.as_str()).unwrap_or("");
            let role = args.get("role").and_then(|v| v.as_str()).unwrap_or("user");
            let src = args.get("source").and_then(|v| v.as_str()).unwrap_or("mcp");
            let sid = args
                .get("session_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            match tools::observe::observe(
                &state.pool,
                dialog,
                role,
                src,
                sid,
                ns,
                Some(&state.hnsw),
                Some(&state.query_cache),
            ) {
                Ok(id) => format!(r#"{{"status":"observed","id":"{}"}}"#, id),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_quota_status" => {
            // P2-2：返回本 ns 当前配额用量与上限（写入=日、搜索/profile=分钟、备份=小时）
            use memoria_core::quota::{KIND_BACKUP, KIND_PROFILE, KIND_SEARCH, KIND_WRITE};
            let kinds: [(&str, &str, &str); 4] = [
                ("write", KIND_WRITE, "MEMORIA_QUOTA_WRITES_PER_DAY"),
                ("search", KIND_SEARCH, "MEMORIA_QUOTA_SEARCHES_PER_MIN"),
                ("profile", KIND_PROFILE, "MEMORIA_QUOTA_PROFILES_PER_MIN"),
                ("backup", KIND_BACKUP, "MEMORIA_QUOTA_BACKUPS_PER_HOUR"),
            ];
            let mut quotas = serde_json::Map::new();
            for (label, k, env_key) in &kinds {
                let window = memoria_core::quota::quota_window(k);
                let limit: serde_json::Value = std::env::var(env_key)
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|n| serde_json::json!(n))
                    .unwrap_or_else(|| serde_json::json!(memoria_core::quota::quota_limit(k)));
                let used = memoria_core::quota::current_usage(&state.pool, ns, k);
                quotas.insert(
                    label.to_string(),
                    serde_json::json!({
                        "window": window,
                        "limit": limit,
                        "used": used,
                    }),
                );
            }
            serde_json::to_string(&serde_json::json!({
                "status": "ok",
                "namespace": ns,
                "quotas": quotas,
            }))
            .unwrap_or_default()
        }
        "memory_export" => {
            // P2-4：导出本 ns 记忆/实体为流式 JSONL（权限矩阵已按 NamespaceArg 校验 ns 归属）
            let include_vectors = args
                .get("include_vectors")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            match memoria_core::tools::imp_exp::export_ns(&state.pool, ns, include_vectors) {
                Ok(jsonl) => serde_json::to_string(&serde_json::json!({
                    "status": "ok",
                    "namespace": ns,
                    "bytes": jsonl.len(),
                    "export": jsonl,
                }))
                .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_import" => {
            // P2-4：从 JSONL 导入到本 ns（INSERT OR IGNORE 幂等；内部校验每行 ns 一致）
            let jsonl = args.get("jsonl").and_then(|v| v.as_str()).unwrap_or("");
            let on_conflict = match args
                .get("on_conflict")
                .and_then(|v| v.as_str())
                .unwrap_or("ignore")
            {
                "replace" => memoria_core::tools::imp_exp::OnConflict::Replace,
                _ => memoria_core::tools::imp_exp::OnConflict::Ignore,
            };
            if jsonl.is_empty() {
                return r#"{"status":"error","message":"jsonl 必填"}"#.to_string();
            }
            match memoria_core::tools::imp_exp::import_ns(&state.pool, ns, jsonl, on_conflict) {
                Ok(mut report) => {
                    // 0.5.8：导入的向量立刻加入运行中的索引，免等定时重启；
                    // add() 自检会把不可达向量登记进兜底。索引故障不推翻已提交导入。
                    let entries: Vec<memoria_core::vector::VectorEntry> = report
                        .vectors
                        .drain(..)
                        .map(|(id, vector)| memoria_core::vector::VectorEntry { id, vector })
                        .collect();
                    let (indexed, index_error) = if entries.is_empty() {
                        (0usize, None)
                    } else {
                        match state.hnsw.add(&entries) {
                            Ok(n) => (n, None),
                            Err(e) => (0usize, Some(e)),
                        }
                    };
                    if let Some(e) = &index_error {
                        eprintln!(
                            "[Memoria] WARN: memory_import: {} vectors committed but not indexed: {}",
                            entries.len(),
                            e
                        );
                    }
                    // on_conflict=replace 命中已有 id 时 add() 按 id 跳过，索引仍保留旧向量；
                    // 用 index_skipped_existing 暴露这一边界（不把 status 改成 partial，
                    // memoria_sync.py 把非 ok 当整批失败）。
                    let index_skipped_existing = if index_error.is_none() {
                        Some(entries.len().saturating_sub(indexed))
                    } else {
                        None
                    };
                    serde_json::to_string(&serde_json::json!({
                        "status": "ok",
                        "namespace": ns,
                        "inserted": report.inserted,
                        "ignored": report.ignored,
                        "errors": report.errors,
                        "skipped_vectors": report.skipped_vectors,
                        "indexed": indexed,
                        "index_error": index_error,
                        "index_skipped_existing": index_skipped_existing,
                    }))
                    .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_migration_manifest" => {
            // P2-4：迁移包清单（admin 专属，暴露全库行数 + DB/HNSW 校验和）
            if _auth.role != "admin" {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            match memoria_core::tools::imp_exp::build_migration_manifest(
                &state.pool,
                &state.db_path,
                &state.vec_index_path,
            ) {
                Ok(manifest) => {
                    serde_json::to_string(&serde_json::json!({"status":"ok","manifest":manifest}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "register_agent" => {
            let new_id = args.get("agent_id").and_then(|v| v.as_str()).unwrap_or("");
            let display_name = args
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(new_id);
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            // P0-1：统一 admin 门禁（角色优先 + body key 兜底）
            if !crate::permissions::require_admin(&_auth, admin_key, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let default_ns = format!("agent/{}", new_id);
            let ns = args
                .get("namespace")
                .and_then(|v| v.as_str())
                .unwrap_or(&default_ns);
            match auth::register_agent(&state.auth_pool, new_id, display_name, &[ns], "user") {
                Ok(badge) => {
                    serde_json::to_string(&serde_json::json!({"status":"registered","badge":badge}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "agent_update" => {
            let target = args.get("agent_id").and_then(|v| v.as_str()).unwrap_or("");
            if target.is_empty() {
                return r#"{"status":"error","message":"missing agent_id"}"#.to_string();
            }
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, admin_key, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let display_name = args
                .get("display_name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let namespace = args
                .get("namespace")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let permission = args
                .get("permission")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let ns_list = namespace.map(|ns| vec![ns]);
            match auth::update_agent(
                &state.auth_pool,
                target,
                display_name,
                ns_list.as_deref(),
                permission,
            ) {
                Ok(badge) => serde_json::to_string(&serde_json::json!({
                    "status": "updated",
                    "agent_id": badge.agent_id,
                    "display_name": badge.display_name,
                    "namespace": badge.namespace,
                    "permission": badge.permission
                }))
                .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "register_user" => {
            let user_id = args.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
            let display_name = args
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(user_id);
            let password = args.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if user_id.is_empty() || password.is_empty() {
                return r#"{"status":"error","message":"user_id 与 password 必填"}"#.to_string();
            }
            // 口令强度最低要求：长度 >= 6（内部可信 LAN，仅作基本防线）
            if password.len() < 6 {
                return r#"{"status":"error","message":"口令至少 6 位"}"#.to_string();
            }
            let ns_override = args.get("namespace").and_then(|v| v.as_str());
            // 2026-11-23 P0 修复：namespace_override 必须过与写路径同一道 ns 闸——
            // 此前完全不校验，任意持 badge 的智能体可注册指向 agent/xujiayan 的账号
            //（主记忆区全读写）甚至 "*"（login 后 allowed_ns 含 *，绕过整个 ACL）。
            if let Some(ns_raw) = ns_override {
                let ns = ns_raw.trim();
                if !ns.is_empty() {
                    if ns.split(',').any(|seg| seg.trim().contains('*')) {
                        return r#"{"status":"error","message":"namespace 不得包含通配符 *"}"#
                            .to_string();
                    }
                    if auth::is_write_sealed(ns) {
                        return r#"{"status":"error","message":"namespace 指向只读封存区，禁止注册"}"#
                            .to_string();
                    }
                    let caller_admin =
                        _auth.role == "admin" || _auth.allowed_ns.iter().any(|s| s == "*");
                    if !caller_admin {
                        if let Err(e) = auth::check_ns_write(&_auth, ns) {
                            return format!(r#"{{"status":"error","message":"越权: {}"}}"#, e);
                        }
                    }
                }
            }
            match auth::register_user(
                &state.auth_pool,
                user_id,
                display_name,
                password,
                ns_override,
            ) {
                Ok(badge) => serde_json::to_string(&serde_json::json!({
                    "status": "registered",
                    "agent_id": badge.agent_id,
                    "namespace": badge.namespace
                }))
                .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "login_user" => {
            let user_id = args.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
            let password = args.get("password").and_then(|v| v.as_str()).unwrap_or("");
            if user_id.is_empty() || password.is_empty() {
                return r#"{"status":"error","message":"user_id 与 password 必填"}"#.to_string();
            }
            match auth::login_user(&state.auth_pool, user_id, password) {
                Ok(badge) => serde_json::to_string(&serde_json::json!({
                    "status": "ok",
                    "agent_id": badge.agent_id,
                    "display_name": badge.display_name,
                    "namespace": badge.namespace,
                    "badge_token": badge.badge_token
                }))
                .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "import_install_memories" => {
            let from_ns = args.get("from_ns").and_then(|v| v.as_str()).unwrap_or("");
            let to_ns = args.get("to_ns").and_then(|v| v.as_str()).unwrap_or("");
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            // P0-1：统一 admin 门禁（角色优先 + body key 兜底）
            if !crate::permissions::require_admin(&_auth, admin_key, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            if from_ns.is_empty() || to_ns.is_empty() || from_ns == to_ns {
                return r#"{"status":"error","message":"from_ns / to_ns 必填且不能相同"}"#
                    .to_string();
            }
            match state.pool.get() {
                Ok(conn) => {
                    // 迁移仅改 namespace 列：memory id = SHA256(content) 与 ns 无关，
                    // 全局唯一 PK；HNSW 按 id 索引、FTS 索引 content，均不含 ns，
                    // 故移动 ns 后向量/全文索引仍指向同一条记忆，无需重建。
                    let n1 = conn
                        .execute(
                            "UPDATE memories SET namespace=?1 WHERE namespace=?2",
                            rusqlite::params![to_ns, from_ns],
                        )
                        .unwrap_or(0);
                    let n2 = conn
                        .execute(
                            "UPDATE memory_relations SET namespace=?1 WHERE namespace=?2",
                            rusqlite::params![to_ns, from_ns],
                        )
                        .unwrap_or(0);
                    // user_prefs（B3 已加 namespace 列）一并迁移；若无该列则忽略。
                    let n3 = conn
                        .execute(
                            "UPDATE user_prefs SET namespace=?1 WHERE namespace=?2",
                            rusqlite::params![to_ns, from_ns],
                        )
                        .unwrap_or(0);
                    format!(
                        r#"{{"status":"ok","memories_moved":{},"relations_moved":{},"prefs_moved":{}}}"#,
                        n1, n2, n3
                    )
                }
                Err(e) => format!(r#"{{"status":"error","message":"pool: {}"}}"#, e),
            }
        }
        "audit_query" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(50) as u32;
            match state.auth_pool.get() {
                Ok(conn) => {
                    // 收集所有 audit_log_2026Wxx 表，UNION ALL 查询
                    let tables: Vec<String> = conn
                        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'audit_log_%' ORDER BY name DESC")
                        .and_then(|mut stmt| stmt.query_map([], |row| row.get::<_, String>(0))
                            .map(|rows| rows.filter_map(|r| r.ok()).collect()))
                        .unwrap_or_default();
                    if tables.is_empty() {
                        return serde_json::to_string(
                            &serde_json::json!({"status":"ok","logs":[]}),
                        )
                        .unwrap_or_default();
                    }
                    let union_sql: String = tables
                        .iter()
                        .map(|t| {
                            format!(
                                "SELECT agent_id, tool, params, allowed, timestamp FROM {}",
                                t
                            )
                        })
                        .collect::<Vec<_>>()
                        .join(" UNION ALL ");
                    let full_sql = format!(
                        "SELECT * FROM ({}) AS all_logs ORDER BY timestamp DESC LIMIT ?",
                        union_sql
                    );
                    let mut stmt = match conn.prepare(&full_sql) {
                        Ok(s) => s,
                        Err(e) => return format!(r#"{{"error":"{}"}}"#, e),
                    };
                    let rows = stmt.query_map(rusqlite::params![limit], |row| {
                        Ok(serde_json::json!({"agent_id":row.get::<_,String>(0)?,"tool":row.get::<_,String>(1)?,"params":row.get::<_,String>(2)?,"allowed":row.get::<_,i32>(3)?,"timestamp":row.get::<_,String>(4)?}))
                    });
                    let items: Vec<serde_json::Value> = match rows {
                        Ok(r) => r.flatten().collect(),
                        Err(_) => vec![],
                    };
                    serde_json::to_string(&serde_json::json!({"status":"ok","logs":items}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"error":"{}"}}"#, e),
            }
        }
        "db_stats" => {
            // P0-1 修复：全库统计含 agent_registry / 审计总数 / HNSW 向量数，需 admin 门禁
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"{}"}}"#, e),
            };
            let auth_conn = match state.auth_pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"{}"}}"#, e),
            };
            let tables = [
                "memories",
                "messages",
                "sessions",
                "decisions",
                "user_prefs",
                "memory_relations",
                "decay_log",
                "dream_state",
            ];
            let auth_tables = ["agent_registry"];
            let mut m = serde_json::Map::new();
            for t in &tables {
                let c: i64 = conn
                    .query_row(&format!("SELECT COUNT(*) FROM {}", t), [], |r| r.get(0))
                    .unwrap_or(0);
                m.insert(t.to_string(), serde_json::Value::Number(c.into()));
            }
            for t in &auth_tables {
                let c: i64 = auth_conn
                    .query_row(&format!("SELECT COUNT(*) FROM {}", t), [], |r| r.get(0))
                    .unwrap_or(0);
                m.insert(t.to_string(), serde_json::Value::Number(c.into()));
            }
            // 审计总行数（跨分区）
            let audit_count: i64 = auth_conn
                .prepare(
                    "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'audit_log_%'",
                )
                .and_then(|mut stmt| {
                    let tables: Vec<String> = stmt
                        .query_map([], |row| row.get::<_, String>(0))
                        .map(|rows| rows.filter_map(|r| r.ok()).collect())
                        .unwrap_or_default();
                    let mut total: i64 = 0;
                    for t in tables {
                        if let Ok(c) =
                            auth_conn.query_row(&format!("SELECT COUNT(*) FROM {}", t), [], |r| {
                                r.get::<_, i64>(0)
                            })
                        {
                            total += c;
                        }
                    }
                    Ok(total)
                })
                .unwrap_or(0);
            m.insert(
                "audit_log_total".to_string(),
                serde_json::Value::Number(audit_count.into()),
            );
            m.insert(
                "hnsw_vectors".to_string(),
                serde_json::Value::Number((state.hnsw.len() as i64).into()),
            );
            // #R63 maintainability/medium：HyPE 索引规模镜像 lib.rs 双字段——hype
            // 空/构建失败时 memory_search 静默退化为 content-only，MCP stats 无
            // 感知（lib.rs db_stats 已有 store/live 对照）。
            m.insert(
                "hype_hnsw_vectors".to_string(),
                serde_json::Value::Number((state.hype_hnsw.len() as i64).into()),
            );
            // #R66 maintainability/low：**store count 对照**——build_hype_hnsw_or_
            // default 失败时软降级为空索引（仅 stderr WARN），live==0 无法区分
            // "未启用/空表"与"构建失败"；store>0 && live==0 揭示降级（镜像
            // lib.rs db_stats 双字段）。
            // #R67 maintainability/low：**复用 conn**（本分支已有连接）+ **缺表与
            // 故障分开 sentinel**（-1=查询失败；0=表存在但空/表缺失——legacy 库
            // 缺表时 0 与"空表"不可分是既有表循环的惯例，但故障不再伪装）。
            // #R69 maintainability/low：**表名共享常量**——此前内嵌字面量构成
            // 同一表的第四处独立查询点（lib.rs query_hype_count_cached 双字段 +
            // 本处），表 rename/迁移时本处静默翻 -1 而 lib.rs 仍工作；收敛到
            // storage::MEMORY_HYPE_VECTORS_TABLE 单一事实源。
            // #R69 bug/medium：**缺表与故障分开 sentinel**——#R67 注释契约
            // "-1=查询失败；0=表存在但空/表缺失"但实现不符：SQLite 对缺失表的
            // COUNT 返回错误（非 0 行），`.unwrap_or(-1)` 把"缺表"（DDL 软降级的
            // legacy 库真实态，sqlite.rs 显式处理）与"真查询故障"折叠为同一 -1
            // ——db_stats 的降级检测启发（store>0 && live==0 揭示软降级）在缺表
            // 库上误报"查询失败"。缺表返回 0（与空表同义，#R67 注释原意），
            // 仅真查询错误返回 -1。缺表错误是 SQLITE_ERROR(1) + "no such table"
            // 消息（rusqlite 未映射为 CannotOpen，须按消息判别）。
            let hype_store: i64 = match conn.query_row(
                &format!("SELECT COUNT(*) FROM {}", crate::storage::MEMORY_HYPE_VECTORS_TABLE),
                [],
                |r| r.get(0),
            ) {
                Ok(c) => c,
                Err(rusqlite::Error::SqliteFailure(_, msg))
                    if msg
                        .as_deref()
                        .is_some_and(|m| m.contains("no such table")) =>
                {
                    0
                }
                Err(_) => -1,
            };
            m.insert(
                "hype_hnsw_store".to_string(),
                serde_json::Value::Number(hype_store.into()),
            );
            serde_json::to_string(&serde_json::json!({"status":"ok","stats":m})).unwrap_or_default()
        }
        "a2a_send" => {
            let to = args.get("to").and_then(|v| v.as_str()).unwrap_or("");
            let subject = args.get("subject").and_then(|v| v.as_str()).unwrap_or("");
            let body = args.get("body").and_then(|v| v.as_str()).unwrap_or("");
            // PFAiX 协作收件箱（A2A）：结构化信封支持。
            // 优先使用调用方直接传入的 content（JSON 字符串，审批流即如此）或 envelope（JSON 对象），
            // 兼容旧版 subject/body 文本格式。修复 latent bug：旧实现忽略 content 参数，
            // 导致审批流发送的 JSON 信封被丢弃为 "[ ] "。
            let raw_content = match args.get("content") {
                Some(serde_json::Value::String(s)) => s.clone(),
                Some(other) => serde_json::to_string(other)
                    .unwrap_or_else(|_| format!("[{}] {}", subject, body)),
                None => {
                    if let Some(env) = args.get("envelope") {
                        serde_json::to_string(env)
                            .unwrap_or_else(|_| format!("[{}] {}", subject, body))
                    } else {
                        format!("[{}] {}", subject, body)
                    }
                }
            };
            // 审计摘要：优先取信封里的 subject，否则用旧 subject
            let audit_subject = if let Some(serde_json::Value::String(s)) = args.get("content") {
                serde_json::from_str::<serde_json::Value>(s)
                    .ok()
                    .and_then(|v| {
                        v.get("subject")
                            .and_then(|x| x.as_str())
                            .map(|x| x.to_string())
                    })
                    .unwrap_or_else(|| subject.to_string())
            } else {
                subject.to_string()
            };
            if to.is_empty() {
                return format!(r#"{{"status":"error","message":"missing 'to'"}}"#);
            }
            // P1-6：to 格式校验 — 仅允许字母数字连字符（agent-id 格式），
            // 拒绝含 ".." ".." "/" 等路径遍历/注入字符。
            if !to
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                || to.len() > 64
            {
                return r#"{"status":"error","message":"invalid 'to' format: agent-id only, max 64 chars"}"#.to_string();
            }
            // P0-M1 修复：校验目标 Agent 的命名空间属于调用者授权范围，
            // 防止任意已认证 agent 向任意 namespace 注入消息（跨租户/跨项目消息投毒）。
            // 调用者自身（to == 自己）或 admin(*) 始终允许；其余必须落在 allowed_ns 内。
            let target_ns = format!("agent/{}", to);
            let self_msg = to == _auth.agent_id;
            // OCR v1.2 security·high 修复：a2a_send 实际向 agent/{to} INSERT 记忆，
            // 原先只过读规则（check_ns_access），封存桶对 admin 也可写——改走写闸
            // （check_ns_write：封存名单对 admin 同样生效 + 仅 ==/子级授权）。
            if !self_msg {
                if let Err(reason) = auth::check_ns_write(_auth, &target_ns) {
                    return format!(
                        r#"{{"status":"error","message":"{}"}}"#,
                        reason
                    );
                }
            }
            // Phase A P0-1（WeKnora 吸收）：a2a 消息同样入 memories 表、会被召回
            // 重发到模型，写入前过同一道脱敏门。
            let raw_content = if tools::redact::redact_enabled() {
                let (redacted, changed) = tools::redact::redact_sensitive(&raw_content);
                if changed {
                    eprintln!("[a2a_send] sensitive content redacted (to={to})");
                }
                redacted
            } else {
                raw_content
            };
            match state.pool.get() {
                Ok(conn) => {
                    let _ = conn.execute(
                        "INSERT INTO memories (id, namespace, source, content, category, confidence, created_at, tier, importance)
                         VALUES (?, ?, ?, ?, 'a2a_message', 1.0, datetime('now'), 'hot', 2)",
                        rusqlite::params![format!("a2a_{}", uuid::Uuid::new_v4()), format!("agent/{}", to),
                                          format!("agent:{}", _auth.agent_id),
                                          raw_content.clone()],
                    );
                    // P1-6：a2a_send 审计（记录目标 agent + subject 摘要）
                    auth::audit_log(
                        &state.auth_pool,
                        &_auth.agent_id,
                        "a2a_send",
                        &format!("to={},subject={:.40}", to, audit_subject),
                        true,
                    );
                    format!(r#"{{"status":"sent","to":"{}"}}"#, to)
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "a2a_recv" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
            match state.pool.get() {
                Ok(conn) => {
                    let result = (|| -> Result<String, String> {
                        let mut stmt = conn
                            .prepare(
                                "SELECT id, source, content, created_at FROM memories
                             WHERE namespace = ? AND category = 'a2a_message'
                             ORDER BY created_at DESC LIMIT ?",
                            )
                            .map_err(|e| format!("prepare: {}", e))?;
                        let rows: Vec<serde_json::Value> = stmt.query_map(
                            rusqlite::params![format!("agent/{}", _auth.agent_id), limit],
                            |row| Ok(serde_json::json!({"id":row.get::<_,String>(0)?,"from":row.get::<_,String>(1)?,"content":row.get::<_,String>(2)?,"time":row.get::<_,String>(3)?}))
                        ).map_err(|e| format!("query: {}", e))?.flatten().collect();
                        Ok(serde_json::to_string(
                            &serde_json::json!({"status":"ok","messages":rows}),
                        )
                        .unwrap_or_default())
                    })();
                    match result {
                        Ok(s) => s,
                        Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
                    }
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "a2a_delete" => {
            let msg_id = args.get("id").and_then(|v| v.as_str()).unwrap_or("");
            if msg_id.is_empty() {
                return r#"{"status":"error","message":"missing 'id'"}"#.to_string();
            }
            match state.pool.get() {
                Ok(conn) => {
                    // 仅允许删除自己收件箱的消息（namespace 强约束防越权删除）
                    let ns = format!("agent/{}", _auth.agent_id);
                    // ocr 门禁修复：传播 SQLite 错误（原 unwrap_or(0) 把 DB 故障误报成
                    // "not found or not owned"，且无审计；与其他分支一致返回 status:error）
                    let deleted = match conn.execute(
                        "DELETE FROM memories WHERE id = ? AND namespace = ? AND category = 'a2a_message'",
                        rusqlite::params![msg_id, ns],
                    ) {
                        Ok(n) => n,
                        Err(e) => {
                            return format!(r#"{{"status":"error","message":"a2a_delete db error: {}"}}"#, e);
                        }
                    };
                    if deleted > 0 {
                        auth::audit_log(
                            &state.auth_pool,
                            &_auth.agent_id,
                            "a2a_delete",
                            &format!("id={}", msg_id),
                            true,
                        );
                        format!(r#"{{"status":"ok","deleted":{}}}"#, deleted)
                    } else {
                        format!(
                            r#"{{"status":"ok","deleted":0,"message":"not found or not owned"}}"#
                        )
                    }
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "agent_list" => {
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            // P0-1：统一 admin 门禁（角色优先 + body key 兜底）
            if !crate::permissions::require_admin(&_auth, admin_key, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            match state.auth_pool.get() {
                Ok(conn) => {
                    let result = (|| -> Result<String, String> {
                        // v1.2 D3（2026-11-08）：归档账号不出现在任何名单（通讯录/目录源）
                        let mut stmt = conn.prepare(
                            "SELECT agent_id, display_name, namespace, permission, created_at FROM agent_registry                              WHERE COALESCE(status, 'active') != 'archived' ORDER BY created_at"
                        ).map_err(|e| format!("prepare: {}", e))?;
                        let rows: Vec<serde_json::Value> = stmt.query_map([], |row| Ok(serde_json::json!({
                            "agent_id":row.get::<_,String>(0)?,"display_name":row.get::<_,String>(1)?,
                            "namespace":row.get::<_,String>(2)?,"permission":row.get::<_,String>(3)?,
                            "registered_at":row.get::<_,String>(4)?
                        }))).map_err(|e| format!("query: {}", e))?.flatten().collect();
                        Ok(
                            serde_json::to_string(
                                &serde_json::json!({"status":"ok","agents":rows}),
                            )
                            .unwrap_or_default(),
                        )
                    })();
                    match result {
                        Ok(s) => s,
                        Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
                    }
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "agent_revoke" => {
            let target = args.get("agent_id").and_then(|v| v.as_str()).unwrap_or("");
            if target.is_empty() {
                return format!(r#"{{"status":"error","message":"missing agent_id"}}"#);
            }
            // 只有 admin 可以吊销 agent
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            // P0-1：统一 admin 门禁（角色优先 + body key 兜底）
            if !crate::permissions::require_admin(&_auth, admin_key, &state.admin_key) {
                return format!(r#"{{"status":"error","message":"admin required"}}"#);
            }
            match state.auth_pool.get() {
                Ok(conn) => {
                    let n = conn
                        .execute(
                            "DELETE FROM agent_registry WHERE agent_id = ?",
                            rusqlite::params![target],
                        )
                        .unwrap_or(0);
                    format!(
                        r#"{{"status":"revoked","agent_id":"{}","deleted":{}}}"#,
                        target, n
                    )
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "skill_market_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let category = args.get("category").and_then(|v| v.as_str()).unwrap_or("");
            let max_results = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(10) as u32;
            let caller_ns = _auth
                .allowed_ns
                .first()
                .map(|s| s.as_str())
                .unwrap_or("default");
            match state.auth_pool.get() {
                Ok(conn) => {
                    let like = format!("%{}%", query);
                    let mut rows: Vec<serde_json::Value> = Vec::new();
                    let sql = if category.is_empty() {
                        "SELECT name, description, version, author, category, confidence, install_count, visibility
                         FROM skill_catalog WHERE is_active = 1 AND (visibility = 'public' OR visibility = ?)
                         AND (name LIKE ? OR description LIKE ?) ORDER BY install_count DESC, confidence DESC LIMIT ?"
                    } else {
                        "SELECT name, description, version, author, category, confidence, install_count, visibility
                         FROM skill_catalog WHERE is_active = 1 AND (visibility = 'public' OR visibility = ?)
                         AND category = ? AND (name LIKE ? OR description LIKE ?) ORDER BY install_count DESC, confidence DESC LIMIT ?"
                    };
                    if let Ok(mut stmt) = conn.prepare(sql) {
                        if category.is_empty() {
                            if let Ok(iter) = stmt.query_map(rusqlite::params![caller_ns, like, like, max_results], |row| {
                                Ok(serde_json::json!({"name": row.get::<_,String>(0)?, "description": row.get::<_,String>(1)?,
                                    "version": row.get::<_,String>(2)?, "author": row.get::<_,String>(3)?,
                                    "category": row.get::<_,String>(4)?, "confidence": row.get::<_,f64>(5)?,
                                    "install_count": row.get::<_,i64>(6)?, "visibility": row.get::<_,String>(7)?}))
                            }) {
                                for r in iter.flatten() { rows.push(r); }
                            }
                        } else {
                            if let Ok(iter) = stmt.query_map(rusqlite::params![caller_ns, category, like, like, max_results], |row| {
                                Ok(serde_json::json!({"name": row.get::<_,String>(0)?, "description": row.get::<_,String>(1)?,
                                    "version": row.get::<_,String>(2)?, "author": row.get::<_,String>(3)?,
                                    "category": row.get::<_,String>(4)?, "confidence": row.get::<_,f64>(5)?,
                                    "install_count": row.get::<_,i64>(6)?, "visibility": row.get::<_,String>(7)?}))
                            }) {
                                for r in iter.flatten() { rows.push(r); }
                            }
                        }
                    }
                    serde_json::to_string(&serde_json::json!({"status":"ok","results":rows}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "skill_market_info" => {
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                return r#"{"status":"error","message":"missing name"}"#.to_string();
            }
            match state.auth_pool.get() {
                Ok(conn) => {
                    let row = conn.query_row(
                        "SELECT name, description, version, author, category, visibility,
                                steps, dependencies, confidence, install_count, checksum, source, published_at
                         FROM skill_catalog WHERE name = ? AND is_active = 1",
                        rusqlite::params![name],
                        |row| Ok(serde_json::json!({"name": row.get::<_,String>(0)?,
                            "description": row.get::<_,String>(1)?, "version": row.get::<_,String>(2)?,
                            "author": row.get::<_,String>(3)?, "category": row.get::<_,String>(4)?,
                            "visibility": row.get::<_,String>(5)?, "steps": row.get::<_,String>(6)?,
                            "dependencies": row.get::<_,String>(7)?, "confidence": row.get::<_,f64>(8)?,
                            "install_count": row.get::<_,i64>(9)?, "checksum": row.get::<_,String>(10)?,
                            "source": row.get::<_,String>(11)?, "published_at": row.get::<_,String>(12)?}))
                    );
                    match row {
                        Ok(skill) => {
                            serde_json::to_string(&serde_json::json!({"status":"ok","skill":skill}))
                                .unwrap_or_default()
                        }
                        Err(_) => format!(
                            r#"{{"status":"error","message":"skill '{}' not found"}}"#,
                            name
                        ),
                    }
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "skill_market_publish" => {
            let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.is_empty() {
                return r#"{"status":"error","message":"missing name"}"#.to_string();
            }
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            let visibility = args
                .get("visibility")
                .and_then(|v| v.as_str())
                .unwrap_or("public");
            let description = args
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let version = args
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("1.0.0");
            let author = args.get("author").and_then(|v| v.as_str()).unwrap_or("");
            let category = args
                .get("category")
                .and_then(|v| v.as_str())
                .unwrap_or("general");
            let steps = args
                .get("steps")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".to_string());
            let dependencies = args
                .get("dependencies")
                .map(|v| v.to_string())
                .unwrap_or_else(|| "[]".to_string());
            let source = args
                .get("source")
                .and_then(|v| v.as_str())
                .unwrap_or("manual");

            // 权限检查：admin_key 或 require_admin（精确角色，非子串）
            if !auth::ct_eq(admin_key, &state.admin_key) && _auth.role != "admin" {
                if visibility.starts_with("tenant/") {
                    let vis_ns = &format!("agent/{}", &visibility[7..]); // "tenant/finance" → "agent/finance"
                    if !auth::check_ns_access(_auth, vis_ns) {
                        return r#"{"status":"error","message":"no permission to publish to this visibility"}"#.to_string();
                    }
                } else if visibility != "public" {
                    return r#"{"status":"error","message":"invalid visibility"}"#.to_string();
                }
            }

            let publish_result = match state.auth_pool.get() {
                Ok(conn) => {
                    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                    conn.execute(
                        "INSERT INTO skill_catalog (name, description, version, author, category, visibility,
                         steps, dependencies, confidence, checksum, source, published_at, updated_at, published_by)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, 0.5, '', ?, ?, ?, ?)
                         ON CONFLICT(name) DO UPDATE SET
                         description=excluded.description, version=excluded.version,
                         steps=excluded.steps, dependencies=excluded.dependencies,
                         updated_at=excluded.updated_at, is_active=1",
                        rusqlite::params![name, description, version, author, category, visibility,
                                          steps, dependencies, source, now, now, _auth.agent_id],
                    ).ok();
                    format!(
                        r#"{{"status":"published","name":"{}","visibility":"{}"}}"#,
                        name, visibility
                    )
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            };
            // P1-6：publish 审计（记录 name + visibility）
            if publish_result.contains("\"status\":\"published\"") {
                auth::audit_log(
                    &state.auth_pool,
                    &_auth.agent_id,
                    "skill_market_publish",
                    &format!("name={},visibility={}", name, visibility),
                    true,
                );
            }
            return publish_result;
        }
        "skill_market_install" => {
            let skill_name = args
                .get("skill_name")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target_agent = args
                .get("target_agent")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let admin_key = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if skill_name.is_empty() || target_agent.is_empty() {
                return r#"{"status":"error","message":"missing skill_name or target_agent"}"#
                    .to_string();
            }

            // 权限检查：admin_key 或 同 namespace
            if !auth::ct_eq(admin_key, &state.admin_key) {
                // 非 admin：只能给同 namespace 的 Agent 安装（使用精确角色判定，非子串）
                if _auth.role != "admin"
                    && !auth::check_ns_access(_auth, &format!("agent/{}", target_agent))
                {
                    return r#"{"status":"error","message":"no permission to install on this agent"}"#.to_string();
                }
            }

            let install_result = match state.auth_pool.get() {
                Ok(conn) => {
                    let now = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                    conn.execute(
                        "INSERT OR IGNORE INTO agent_skill_whitelist (agent_id, skill_name, installed_at, installed_by)
                         VALUES (?, ?, ?, ?)",
                        rusqlite::params![target_agent, skill_name, now, _auth.agent_id],
                    ).ok();
                    // 增加 install_count
                    conn.execute(
                        "UPDATE skill_catalog SET install_count = install_count + 1 WHERE name = ?",
                        rusqlite::params![skill_name],
                    )
                    .ok();
                    format!(
                        r#"{{"status":"installed","skill":"{}","target_agent":"{}"}}"#,
                        skill_name, target_agent
                    )
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            };
            // P1-6：install 审计（记录 skill_name + target_agent）
            if install_result.contains("\"status\":\"installed\"") {
                auth::audit_log(
                    &state.auth_pool,
                    &_auth.agent_id,
                    "skill_market_install",
                    &format!("skill={},target={}", skill_name, target_agent),
                    true,
                );
            }
            return install_result;
        }
        "skill_market_list_installed" => {
            let agent_id = args.get("agent_id").and_then(|v| v.as_str()).unwrap_or("");
            if agent_id.is_empty() {
                return r#"{"status":"error","message":"missing agent_id"}"#.to_string();
            }
            // P0-1 修复：NS 隔离 —— 仅自身（同 agent）或授权命名空间内的 agent 可查，
            // 防任意已认证 agent 查他人已装技能清单（信息泄露）。
            if _auth.role != "admin" && agent_id != _auth.agent_id.as_str() {
                let target_ns = format!("agent/{}", agent_id);
                if !auth::check_ns_access(_auth, &target_ns) {
                    return r#"{"status":"error","message":"no permission to view this agent's installed skills"}"#.to_string();
                }
            }
            match state.auth_pool.get() {
                Ok(conn) => {
                    let mut rows: Vec<serde_json::Value> = Vec::new();
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT skill_name, installed_at, installed_by FROM agent_skill_whitelist
                         WHERE agent_id = ? AND is_active = 1 ORDER BY installed_at DESC",
                    ) {
                        if let Ok(iter) = stmt.query_map(rusqlite::params![agent_id], |row| {
                            Ok(serde_json::json!({"skill_name": row.get::<_,String>(0)?,
                                "installed_at": row.get::<_,String>(1)?,
                                "installed_by": row.get::<_,String>(2)?}))
                        }) {
                            for r in iter.flatten() {
                                rows.push(r);
                            }
                        }
                    }
                    serde_json::to_string(&serde_json::json!({"status":"ok","skills":rows}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        // ── Phase 3 工具 ──
        "memory_decay" => match tools::decay::run_decay(&state.pool, ns) {
            Ok((processed, cold)) => format!(
                r#"{{"status":"ok","processed":{},"cold":{}}}"#,
                processed, cold
            ),
            Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
        },
        "memory_graph" => match tools::graph::build_graph(&state.pool, ns, 50) {
            Ok((nodes, edges)) => {
                format!(r#"{{"status":"ok","nodes":{},"edges":{}}}"#, nodes, edges)
            }
            Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
        },
        "memory_user_prefs" => {
            // 可选 tag 过滤（hard_rule|pref|style），默认返回全部偏好
            let tag_filter = args
                .get("tag")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            match tools::prefs::user_prefs(&state.pool, &ns) {
                Ok(prefs) => {
                    let items: Vec<serde_json::Value> = prefs
                        .into_iter()
                        .filter(|p| tag_filter.as_ref().map_or(true, |t| &p.tag == t))
                        .map(|p| {
                            serde_json::json!({
                                "key": p.key,
                                "value": p.value,
                                "importance": p.importance,
                                "tag": p.tag,
                                "confidence": p.confidence,
                                "created_at": p.created_at,
                            })
                        })
                        .collect();
                    serde_json::to_string(&serde_json::json!({"status":"ok","prefs":items}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_recent_decisions" => {
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as u32;
            match tools::prefs::recent_decisions(&state.pool, ns, limit) {
                Ok(decisions) => {
                    let items: Vec<serde_json::Value> = decisions.into_iter().map(|(id, content, ts)| {
                        serde_json::json!({"id": id, "content": content, "time": ts})
                    }).collect();
                    serde_json::to_string(&serde_json::json!({"status":"ok","decisions":items}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        // ── P0 工具：备份 / 健康 / 去重 ──
        "memory_backup" => {
            // P2-5 修复：备份类操作需 admin 门禁
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if _auth.role != "admin" && !auth::ct_eq(ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin key required"}"#.to_string();
            }
            // P2-2 备份配额（对所有人生效，含 admin；限制备份频率、防备份风暴）
            if let Some(err) = quota_gate(state, ns, memoria_core::quota::KIND_BACKUP, &_auth.role)
            {
                return err;
            }
            // 手动触发备份
            match memoria_core::backup::perform_backup(
                &state.pool,
                &state.db_path,
                &state.backup_dir,
                Some(&state.vec_index_path),
                Some(&state.auth_db_path),
            ) {
                Ok(r) => format!(
                    r#"{{"status":"ok","backup_path":"{}","size_mb":{},"integrity_ok":{},"rotation_deleted":{},"tier":"{}","audit_backed_up":{}}}"#,
                    r.backup_path,
                    r.db_size_bytes / 1048576,
                    r.integrity_ok,
                    r.rotation_deleted,
                    r.tier,
                    r.audit_backed_up
                ),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_backup_list" => {
            // P2-5 修复：备份类操作需 admin 门禁
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if _auth.role != "admin" && !auth::ct_eq(ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin key required"}"#.to_string();
            }
            match memoria_core::backup::list_backups(&state.backup_dir) {
                Ok(v) => serde_json::to_string(&serde_json::json!({"status":"ok","backups":v}))
                    .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_backup_verify" => {
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let archive_dir = args.get("archive_dir").and_then(|v| v.as_str()).unwrap_or("");
            if archive_dir.is_empty() {
                return r#"{"status":"error","message":"missing archive_dir"}"#.to_string();
            }
            match memoria_core::backup::backup_verify_json(archive_dir) {
                Ok(report) => {
                    let mut v = serde_json::to_value(&report).unwrap_or_default();
                    if let Some(obj) = v.as_object_mut() {
                        obj.insert("status".into(), serde_json::json!("ok"));
                    }
                    serde_json::to_string(&v).unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_ops_status" => {
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let ns_filter = args.get("namespace").and_then(|v| v.as_str());
            let hours = args.get("hours").and_then(|v| v.as_i64()).unwrap_or(24);
            let alert_path = args
                .get("recall_alert_path")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            let mut out = serde_json::Map::new();

            // 图谱 / 向量
            if let Ok(conn) = state.pool.get() {
                let empty_entities: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM entities WHERE TRIM(COALESCE(name,'')) = ''",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let active_mem: i64 = conn
                    .query_row(
                        "SELECT COUNT(*) FROM memories WHERE superseded_by IS NULL",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let stored_vec: i64 = conn
                    .query_row("SELECT COUNT(*) FROM memory_vectors", [], |r| r.get(0))
                    .unwrap_or(0);
                let edges_by_type: serde_json::Value = {
                    let mut m = serde_json::Map::new();
                    if let Ok(mut stmt) = conn.prepare(
                        "SELECT relation_type, COUNT(*) FROM memory_relations
                         GROUP BY relation_type ORDER BY 2 DESC",
                    ) {
                        if let Ok(rows) = stmt.query_map([], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                        }) {
                            for row in rows.flatten() {
                                m.insert(row.0, serde_json::json!(row.1));
                            }
                        }
                    }
                    serde_json::Value::Object(m)
                };
                out.insert(
                    "graph".into(),
                    serde_json::json!({
                        "empty_entities": empty_entities,
                        "active_memories": active_mem,
                        "stored_vectors": stored_vec,
                        "hnsw_live": state.hnsw.len(),
                        "relations_by_type": edges_by_type,
                    }),
                );
            }

            // 整合动作分布
            match crate::consolidation::action_stats(&state.pool, ns_filter, hours) {
                Ok(rows) => {
                    let total: i64 = rows.iter().map(|(_, c)| c).sum();
                    let by_action: serde_json::Map<String, serde_json::Value> = rows
                        .iter()
                        .map(|(a, c)| (a.clone(), serde_json::json!(c)))
                        .collect();
                    let fail_open = rows
                        .iter()
                        .find(|(a, _)| a == "FAIL_OPEN")
                        .map(|(_, c)| *c)
                        .unwrap_or(0);
                    out.insert(
                        "consolidation".into(),
                        serde_json::json!({
                            "window_hours": hours,
                            "namespace": ns_filter,
                            "total": total,
                            "fail_open": fail_open,
                            "by_action": by_action,
                        }),
                    );
                }
                Err(e) => {
                    out.insert(
                        "consolidation".into(),
                        serde_json::json!({"error": e}),
                    );
                }
            }

            // 最近备份
            match memoria_core::backup::list_backups(&state.backup_dir) {
                Ok(v) => {
                    out.insert(
                        "backups".into(),
                        serde_json::json!({"dir": state.backup_dir, "inventory": v}),
                    );
                }
                Err(e) => {
                    out.insert("backups".into(), serde_json::json!({"error": e}));
                }
            }

            // recall 告警（可选文件）
            let path = alert_path.unwrap_or_else(|| {
                std::env::var("MEMORIA_RECALL_ALERT")
                    .unwrap_or_else(|_| "recall_alert.json".to_string())
            });
            if let Ok(raw) = std::fs::read_to_string(&path) {
                let parsed: serde_json::Value =
                    serde_json::from_str(&raw).unwrap_or(serde_json::Value::Null);
                out.insert(
                    "recall_guard".into(),
                    serde_json::json!({"path": path, "alert": parsed}),
                );
            } else {
                out.insert(
                    "recall_guard".into(),
                    serde_json::json!({"path": path, "alert": null}),
                );
            }

            out.insert("status".into(), serde_json::json!("ok"));
            serde_json::to_string(&serde_json::Value::Object(out)).unwrap_or_default()
        }
        "memory_health" => {
            // P2-5 修复：备份类操作需 admin 门禁
            let ak = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if _auth.role != "admin" && !auth::ct_eq(ak, &state.admin_key) {
                return r#"{"status":"error","message":"admin key required"}"#.to_string();
            }
            // 显式体检工具入口：保持 run_health_check 的全量 integrity_check 语义
            let report = memoria_core::health::run_health_check(
                &state.pool,
                &state.auth_pool,
                &state.hnsw,
                &state.db_path,
                &state.hnsw_status,
                &state.embedding_url,
            );
            serde_json::to_string(&serde_json::json!({
                "status":"ok",
                "embed": report.soft_checks.iter().find(|c| c.name == "embedding"),
                "hnsw_audit": state.hnsw.audit_health(),
                "hype_audit": state.hype_hnsw.audit_health(),
                "report": report
            }))
            .unwrap_or_default()
        }
        "memory_dedup_chain" => {
            let memory_id = args.get("memory_id").and_then(|v| v.as_str()).unwrap_or("");
            if memory_id.is_empty() {
                return r#"{"status":"error","message":"missing memory_id"}"#.to_string();
            }
            // P1-2 修复：校验该记忆所属 NS 对调用者可见（防跨 NS 读取 superseded 链 / IDOR）
            let mem_ns: String = match state.pool.get() {
                Ok(conn) => conn
                    .query_row(
                        "SELECT namespace FROM memories WHERE id = ?1",
                        rusqlite::params![memory_id],
                        |r| r.get::<_, String>(0),
                    )
                    .unwrap_or_default(),
                Err(_) => return r#"{"status":"error","message":"db error"}"#.to_string(),
            };
            if !auth::check_ns_access(_auth, &mem_ns) {
                return r#"{"status":"error","message":"namespace not authorized"}"#.to_string();
            }
            match tools::remember::get_supersession_chain(&state.pool, memory_id) {
                Ok(chain) => {
                    serde_json::to_string(&serde_json::json!({"status":"ok","superseded":chain}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_merge" => {
            let admin_key_val = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            // P0-1：统一 admin 门禁（角色优先 + body key 兜底）
            if !crate::permissions::require_admin(&_auth, admin_key_val, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let keep_id = args.get("keep_id").and_then(|v| v.as_str()).unwrap_or("");
            let merge_id = args.get("merge_id").and_then(|v| v.as_str()).unwrap_or("");
            if keep_id.is_empty() || merge_id.is_empty() {
                return r#"{"status":"error","message":"missing keep_id or merge_id"}"#.to_string();
            }
            match tools::remember::merge_memories(&state.pool, keep_id, merge_id) {
                Ok(()) => format!(
                    r#"{{"status":"merged","keep":"{}","merged":"{}"}}"#,
                    keep_id, merge_id
                ),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_evolve" => {
            // 演化写回：ns 门控（与写入同权），不强制 admin（agent-core consolidate 用 dashboard badge 调）
            let target_id = args.get("target_id").and_then(|v| v.as_str()).unwrap_or("");
            let ev_ns = args.get("namespace").and_then(|v| v.as_str()).unwrap_or(ns);
            let evolved_context = args
                .get("evolved_context")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if target_id.is_empty() || evolved_context.is_empty() {
                return r#"{"status":"error","message":"missing target_id or evolved_context"}"#
                    .to_string();
            }
            let link_count = args.get("link_count").and_then(|v| v.as_i64());
            let model = args.get("model").and_then(|v| v.as_str()).unwrap_or("");
            let change_type = args
                .get("change_type")
                .and_then(|v| v.as_str())
                .unwrap_or("context_update");
            if !auth::check_ns_access(&_auth, ev_ns) {
                return r#"{"status":"error","message":"ns access denied"}"#.to_string();
            }
            match tools::evolve::evolve_memory(
                &state.pool,
                target_id,
                ev_ns,
                evolved_context,
                link_count,
                model,
                change_type,
            ) {
                Ok(v) => serde_json::to_string(&v)
                    .unwrap_or_else(|_| r#"{"status":"evolved"}"#.to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "evolution_rollback" => {
            let admin_key_val = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, admin_key_val, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            let log_id = args.get("log_id").and_then(|v| v.as_str()).unwrap_or("");
            if log_id.is_empty() {
                return r#"{"status":"error","message":"missing log_id"}"#.to_string();
            }
            match tools::evolve::evolution_rollback(&state.pool, log_id) {
                Ok(v) => serde_json::to_string(&v)
                    .unwrap_or_else(|_| r#"{"status":"rolled_back"}"#.to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "evolution_log_query" => {
            // PR5（P-A 元进化）：只读采样 evolution_log 负样本，供 agent-core 元进化闭环使用。
            let change_types: Vec<String> = args
                .get("change_types")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str().map(|s| s.to_string()))
                        .collect()
                })
                .unwrap_or_default();
            let since = args
                .get("since")
                .and_then(|v| v.as_str())
                .unwrap_or("1970-01-01T00:00:00");
            let limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(500);
            match tools::evolve::evolution_log_query(&state.pool, &change_types, since, limit, ns) {
                Ok(v) => serde_json::to_string(&v)
                    .unwrap_or_else(|_| r#"{"status":"ok","count":0,"items":[]}"#.to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_evolve_auto" => {
            // G2（HY3 硬门）：自包含自动演化触发。ns 门控（与写入同权）。
            let auto_ns = args.get("namespace").and_then(|v| v.as_str()).unwrap_or(ns);
            let auto_limit = args.get("limit").and_then(|v| v.as_i64()).unwrap_or(50);
            if !auth::check_ns_access(&_auth, auto_ns) {
                return r#"{"status":"error","message":"ns access denied"}"#.to_string();
            }
            match tools::evolve::evolve_memory_auto(&state.pool, auto_ns, auto_limit) {
                Ok(v) => serde_json::to_string(&v)
                    .unwrap_or_else(|_| r#"{"status":"auto_evolved"}"#.to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "agent_registry_cleanup" => {
            // G4（HY3 硬门）：保守幂等清理 agent_registry 死行。需 Admin key。
            let admin_key_val = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, admin_key_val, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            match auth::cleanup_agent_registry(&state.auth_pool) {
                Ok((removed, ids)) => serde_json::to_string(&serde_json::json!({
                    "status": "cleaned", "removed": removed, "removed_ids": ids
                }))
                .unwrap_or_else(|_| r#"{"status":"cleaned"}"#.to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "memory_maintenance_normalize" => {
            // Q1（§14.1 Q1）：admin 专属，破坏性操作，调用方须先 memory_backup。
            let admin_key_val = args.get("admin_key").and_then(|v| v.as_str()).unwrap_or("");
            if !crate::permissions::require_admin(&_auth, admin_key_val, &state.admin_key) {
                return r#"{"status":"error","message":"admin required"}"#.to_string();
            }
            match tools::imp_exp::normalize_valid_to(&state.pool) {
                Ok(rep) => serde_json::to_string(&serde_json::json!({
                    "status": "normalized",
                    "updated": rep.updated,
                    "samples": rep.samples,
                }))
                .unwrap_or_else(|_| "{\"status\":\"error\",\"message\":\"serialize\"}".to_string()),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        // ── 暗知识层 A1：夜间巩固哑工具（ns 门控已在 handle_tool_call 完成）──
        "memory_fetch_unconsolidated" => {
            let since = args
                .get("since")
                .and_then(|v| v.as_str())
                .unwrap_or("1970-01-01");
            let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(200) as i64;
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            let mut stmt = match conn.prepare(
                "SELECT id, content, category, created_at FROM memories
                 WHERE namespace = ?1 AND created_at > ?2
                   AND (category = 'observation' OR category IS NULL)
                 ORDER BY created_at ASC LIMIT ?3",
            ) {
                Ok(s) => s,
                Err(e) => return format!(r#"{{"error":"{}"}}"#, e),
            };
            let rows = stmt.query_map(rusqlite::params![ns, since, limit], |r| {
                Ok(serde_json::json!({
                    "id": r.get::<_, String>(0)?,
                    "content": r.get::<_, Option<String>>(1)?,
                    "category": r.get::<_, Option<String>>(2)?,
                    "created_at": r.get::<_, Option<String>>(3)?,
                }))
            });
            let items: Vec<serde_json::Value> = match rows {
                Ok(r) => r.flatten().collect(),
                Err(e) => return format!(r#"{{"error":"{}"}}"#, e),
            };
            serde_json::to_string(
                &serde_json::json!({"status":"ok","count":items.len(),"items":items}),
            )
            .unwrap_or_default()
        }
        "dream_state_get" => {
            let phase = args
                .get("phase")
                .and_then(|v| v.as_str())
                .unwrap_or("consolidate");
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            let row = conn.query_row(
                "SELECT last_run, cursor_ts, runs, items_out FROM dream_state
                 WHERE phase = ?1 AND namespace = ?2",
                rusqlite::params![phase, ns],
                |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?,
                        r.get::<_, Option<String>>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, i64>(3)?,
                    ))
                },
            );
            match row {
                Ok((last_run, cursor_ts, runs, items_out)) => serde_json::to_string(&serde_json::json!({
                    "status":"ok","phase":phase,"namespace":ns,
                    "last_run":last_run,
                    "cursor_ts":cursor_ts.unwrap_or_else(|| "1970-01-01".into()),
                    "runs":runs,"items_out":items_out
                })).unwrap_or_default(),
                // 首跑：无记录，返回 epoch 游标让其处理全量
                Err(rusqlite::Error::QueryReturnedNoRows) => serde_json::to_string(&serde_json::json!({
                    "status":"ok","phase":phase,"namespace":ns,
                    "last_run":serde_json::Value::Null,"cursor_ts":"1970-01-01","runs":0,"items_out":0
                })).unwrap_or_default(),
                Err(e) => format!(r#"{{"error":"{}"}}"#, e),
            }
        }
        "dream_state_update" => {
            let phase = args
                .get("phase")
                .and_then(|v| v.as_str())
                .unwrap_or("consolidate");
            let cursor_ts = args.get("cursor_ts").and_then(|v| v.as_str()).unwrap_or("");
            let items_out = args.get("items_out").and_then(|v| v.as_u64()).unwrap_or(0) as i64;
            let sessions = args
                .get("sessions_processed")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as i64;

            // P1-4 一：cursor_ts 非空校验（防止游标回退到 epoch）
            if cursor_ts.is_empty() {
                return r#"{"status":"error","message":"cursor_ts must be non-empty ISO-8601"}"#
                    .to_string();
            }

            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };

            // P1-4 二：cursor_ts 必须是前进的（比现有游标新）
            let current_cursor: Option<String> = conn
                .query_row(
                    "SELECT cursor_ts FROM dream_state WHERE phase=?1 AND namespace=?2",
                    rusqlite::params![phase, ns],
                    |r| r.get(0),
                )
                .ok()
                .flatten();
            if let Some(ref prev) = current_cursor {
                if cursor_ts <= prev.as_str() {
                    return format!(
                        r#"{{"status":"error","message":"cursor_ts must advance: new '{}' not newer than previous '{}'"}}"#,
                        cursor_ts, prev
                    );
                }
            }

            // P1-4 三：ns 限流（per-(phase,namespace) cooldown，防监听洪流冲库）
            let cooldown_secs = dream_cooldown(phase);
            let ok_to_proceed: bool = conn
                .query_row(
                    "SELECT (julianday('now') - julianday(COALESCE(last_run,'1970-01-01'))) * 86400 >= ?1
                     FROM dream_state WHERE phase=?2 AND namespace=?3",
                    rusqlite::params![cooldown_secs as f64, phase, ns],
                    |r| r.get(0),
                )
                .unwrap_or(true); // 首跑无记录 = 放行
            if !ok_to_proceed {
                return format!(
                    r#"{{"status":"error","message":"rate limited: phase '{}' for ns '{}' requires {}s cooldown"}}"#,
                    phase, ns, cooldown_secs
                );
            }

            // P1-4 四：推进游标（含 sessions_processed 累加）
            match conn.execute(
                "INSERT INTO dream_state(phase, namespace, last_run, cursor_ts, runs, items_out, sessions_processed)
                 VALUES(?1, ?2, datetime('now'), ?3, 1, ?4, ?5)
                 ON CONFLICT(phase, namespace) DO UPDATE SET
                   last_run=datetime('now'),
                   cursor_ts=excluded.cursor_ts,
                   runs=dream_state.runs+1,
                   items_out=dream_state.items_out+excluded.items_out,
                   sessions_processed=dream_state.sessions_processed+excluded.sessions_processed",
                rusqlite::params![phase, ns, cursor_ts, items_out, sessions],
            ) {
                Ok(_) => serde_json::to_string(&serde_json::json!({
                    "status":"ok","phase":phase,"namespace":ns,"cursor_ts":cursor_ts,
                    "runs":"(incremented)","items_out":"(accumulated)"
                })).unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        // ── 知识图谱 B：实体工具 ──
        "entity_upsert" => {
            let default_id = uuid::Uuid::new_v4().to_string();
            let entity_id = args
                .get("entity_id")
                .and_then(|v| v.as_str())
                .unwrap_or(&default_id)
                .to_string();
            let entity_type = args
                .get("entity_type")
                .and_then(|v| v.as_str())
                .unwrap_or("other");
            let name_raw = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let name_trimmed = name_raw.trim();
            if name_trimmed.is_empty() {
                return format!(r#"{{"status":"error","message":"empty entity name rejected"}}"#);
            }
            let name = name_trimmed.to_string();
            let aliases = args.get("aliases").and_then(|v| v.as_str()).unwrap_or("[]");
            let summary = args.get("summary").and_then(|v| v.as_str()).unwrap_or("");
            // Phase A P0-3（WeKnora 吸收）：显式 entity_id = 调用方指定目标实体，尊重之；
            // 自动生成 id 时先做 topic 身份判定——同命名空间内已有实体（含其别名）
            // 的 normalize_topic_key 与新名相同 → 同一主题，合并别名而非再建一行
            // （「门店排班管理」与「门店的排班管理」不再裂成两个实体）。
            let explicit_id = args.get("entity_id").and_then(|v| v.as_str()).is_some();
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            if !explicit_id {
                let nk = tools::cn_topic::normalize_topic_key(&name);
                if !nk.is_empty() {
                    let existing: Vec<(String, String, String)> = conn
                        .prepare("SELECT id, name, aliases FROM entities WHERE namespace = ?1")
                        .and_then(|mut stmt| {
                            stmt.query_map(rusqlite::params![ns], |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                ))
                            })
                            .map(|rows| rows.flatten().collect())
                        })
                        .unwrap_or_default();
                    for (eid, ename, ealiases) in existing {
                        let mut labels: Vec<String> =
                            serde_json::from_str(&ealiases).unwrap_or_default();
                        labels.push(ename);
                        if labels
                            .iter()
                            .any(|l| tools::cn_topic::normalize_topic_key(l) == nk)
                        {
                            labels.pop(); // 去掉刚 push 的 ename
                            let mut alias_list: Vec<String> =
                                serde_json::from_str(&ealiases).unwrap_or_default();
                            if !alias_list.contains(&name) {
                                alias_list.push(name.clone());
                            }
                            let merged = serde_json::to_string(&alias_list)
                                .unwrap_or_else(|_| ealiases.clone());
                            let _ = conn.execute(
                                "UPDATE entities SET aliases = ?1 WHERE id = ?2",
                                rusqlite::params![merged, eid],
                            );
                            return serde_json::to_string(&serde_json::json!({
                                "status": "ok",
                                "entity_id": eid,
                                "merged_by": "topic_key",
                                "alias_added": name,
                            }))
                            .unwrap_or_default();
                        }
                    }
                }
            }
            match conn.execute(
                "INSERT INTO entities(id, namespace, entity_type, name, aliases, summary)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                   name=excluded.name, aliases=excluded.aliases, summary=excluded.summary",
                rusqlite::params![entity_id, ns, entity_type, name, aliases, summary],
            ) {
                Ok(_) => {
                    serde_json::to_string(&serde_json::json!({"status":"ok","entity_id":entity_id}))
                        .unwrap_or_default()
                }
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "entity_add_mention" => {
            let entity_id = args.get("entity_id").and_then(|v| v.as_str()).unwrap_or("");
            let memory_id = args.get("memory_id").and_then(|v| v.as_str()).unwrap_or("");
            let context = args.get("context").and_then(|v| v.as_str()).unwrap_or("");
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            match conn.execute(
                "INSERT INTO entity_mentions(entity_id, memory_id, context, namespace) VALUES(?1, ?2, ?3, ?4)",
                rusqlite::params![entity_id, memory_id, context, ns],
            ) {
                Ok(_) => serde_json::to_string(&serde_json::json!({"status":"ok"})).unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "entity_add_edge" => {
            let source = args
                .get("source_entity_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let target = args
                .get("target_entity_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let rtype = args
                .get("relation_type")
                .and_then(|v| v.as_str())
                .unwrap_or("related_to");
            // P2-3：关系类型受控枚举，拒绝未知类型（防止关系爆炸/垃圾关系污染图谱）
            if !memoria_core::tools::graph::is_valid_relation_type(rtype) {
                return format!(
                    r#"{{"status":"error","message":"invalid relation_type '{}'. allowed: {}"}}"#,
                    rtype,
                    memoria_core::tools::graph::relation_type_list()
                );
            }
            let weight = args.get("weight").and_then(|v| v.as_f64()).unwrap_or(1.0);
            let evidence = args.get("evidence").and_then(|v| v.as_str()).unwrap_or("");
            // P1-5: 可选时序真值区间
            let valid_from = args.get("valid_from").and_then(|v| v.as_str());
            let valid_to = args.get("valid_to").and_then(|v| v.as_str());
            let conn = match state.pool.get() {
                Ok(c) => c,
                Err(e) => return format!(r#"{{"error":"pool: {}"}}"#, e),
            };
            match conn.execute(
                "INSERT INTO entity_edges(namespace, source_entity_id, target_entity_id, relation_type, weight, evidence, valid_from, valid_to)
                 VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(namespace, source_entity_id, target_entity_id, relation_type) DO UPDATE SET
                   weight=excluded.weight, evidence=excluded.evidence",
                rusqlite::params![ns, source, target, rtype, weight, evidence, valid_from, valid_to],
            ) {
                Ok(_) => serde_json::to_string(&serde_json::json!({"status":"ok"})).unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        "entity_search" => {
            let query = args.get("query").and_then(|v| v.as_str()).unwrap_or("");
            let ent_type = args.get("entity_type").and_then(|v| v.as_str());
            let max_results = args
                .get("max_results")
                .and_then(|v| v.as_u64())
                .unwrap_or(20) as i64;
            // P2-3：核心搜索逻辑下放到 tools::graph::search_entities（可测；含 mention context 搜索 + mentions_count）
            match memoria_core::tools::graph::search_entities(
                &state.pool,
                ns,
                query,
                ent_type,
                max_results,
            ) {
                Ok(rows) => serde_json::to_string(
                    &serde_json::json!({"status":"ok","count":rows.len(),"entities":rows}),
                )
                .unwrap_or_default(),
                Err(e) => format!(r#"{{"status":"error","message":"{}"}}"#, e),
            }
        }
        _ => format!(r#"{{"error":"Unknown tool: {}"}}"#, tool),
    }
}

fn truncate(s: &str, max_len: usize) -> String {
    if s.len() <= max_len {
        return s.to_string();
    }
    let mut end = max_len;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}

/// 将不识别的工具调用转发到 A2A Bridge (:9000)
async fn forward_to_bridge(
    state: &Arc<AppState>,
    tool: &str,
    args: &serde_json::Map<String, serde_json::Value>,
) -> String {
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": {
            "name": tool,
            "arguments": args,
        }
    });

    match state
        .http_client
        .post(&state.bridge_url)
        .json(&body)
        .timeout(std::time::Duration::from_secs(120))
        .send()
        .await
    {
        Ok(resp) => match resp.json::<serde_json::Value>().await {
            Ok(val) => val
                .get("result")
                .and_then(|r| serde_json::to_string(r).ok())
                .unwrap_or_else(|| r#"{"error":"empty bridge response"}"#.to_string()),
            Err(e) => format!(r#"{{"error":"bridge parse: {}"}}"#, e),
        },
        Err(e) => format!(
            r#"{{"error":"bridge unreachable ({}): {}"}}"#,
            state.bridge_url, e
        ),
    }
}

/// 检查 memory_id 的记录是否包含所有指定标签
fn matches_memory_tags(pool: &storage::SqlitePool, memory_id: &str, tags: &[String]) -> bool {
    if tags.is_empty() {
        return true;
    }
    let conn = match pool.get() {
        Ok(c) => c,
        Err(_) => return false,
    };
    let tags_str: String = match conn.query_row(
        "SELECT tags FROM memories WHERE id = ?",
        rusqlite::params![memory_id],
        |row| row.get::<_, String>(0),
    ) {
        Ok(t) => t,
        Err(_) => return false, // 无标签记录→不匹配（P2-4 安全加固）
    };
    // tags 存为 JSON 数组 ["a","b"]，检查每个请求标签是否在其中
    tags.iter()
        .all(|tag| tags_str.contains(&format!("\"{}\"", tag)))
}

#[cfg(test)]
mod tests {
    use super::*;

    // #R58 test/low：HyPE 双路经 **dispatch 路径**的实测——build_test_state 恒用空
    // hype_hnsw，Some(&state.hype_hnsw) 的双路合并/去重/归因此前只在引擎级
    // （eval_semantic）间接覆盖。填充双索引（DIM=1024）+ query 缓存后经
    // memory_search dispatch 断言命中被返回（content 回查要求 memories 行存在）。
    #[test]
    fn test_dispatch_memory_search_hype_road() {
        use memoria_core::vector::{DIM, VectorEntry};
        let state = build_test_state();
        // 写 memories 行（hybrid 的 ns 回查/content 回填需要）
        {
            let conn = state.pool.get().unwrap();
            conn.execute(
                "INSERT OR IGNORE INTO memories (id, namespace, content, importance) \
                 VALUES (?1, 'agent/test', ?2, 3)",
                rusqlite::params!["mem_hype_1", "HyPE 双路测试记忆内容"],
            )
            .unwrap();
        }
        // #R59 test/medium：**隔离 HyPE 路**——content 向量 cv 与 query 向量 hv
        // 正交（cv=[0,1,...]，hv=[1,0,...]）：content 路 cosine=0（score<=0 被
        // filter 剔除），只有 hype 路能命中；再断言 results[0].source 含 "hype"
        // （dispatch 的归因字段），双路合并/去重/归因任一坏掉测试即红。此前
        // cv=[1,0] 与 hv=[0.95,...] 的 content 路 cosine≈0.95 也能命中——hype_hnsw
        // 为空或双路逻辑全坏测试照样通过（假覆盖）。
        let mut cv = vec![0.0f32; DIM];
        cv[1] = 1.0; // 与 query 正交
        let mut hv = vec![0.0f32; DIM];
        hv[0] = 1.0;
        // 双路都入索引（content 向量与问句向量不同——HyPE 双路合并的形态）
        state
            .hnsw
            .add(&[VectorEntry { id: "mem_hype_1".into(), vector: cv }])
            .unwrap();
        state
            .hype_hnsw
            .add(&[VectorEntry { id: "mem_hype_1".into(), vector: hv.clone() }])
            .unwrap();
        state.query_cache.put("查询测试", hv.clone());
        let mut args = serde_json::Map::new();
        args.insert("query".into(), serde_json::Value::String("查询测试".into()));
        args.insert(
            "namespace".into(),
            serde_json::Value::String("agent/test".into()),
        );
        args.insert("max_results".into(), serde_json::Value::from(5));
        let auth = AuthResult {
            agent_id: "tester".into(),
            allowed_ns: vec!["agent/test".into()],
            role: "admin".into(),
        };
        let out = dispatch(&state, "memory_search", &args, &auth);
        let v: serde_json::Value =
            serde_json::from_str(&out).expect("memory_search returns valid JSON");
        assert_eq!(v["status"], "ok", "memory_search response: {out}");
        // #R60 test/low：核心断言 = 正确记忆被命中（与 corpus 位置无关的稳定标识）；
        // source 含 "hype" 作为语义通道证据保留——但注意它依赖 fused source 取
        // RRF 合并首信号（temporal/importance 路对新建记忆也有贡献；keyword 路
        // 目前因 unicode61 单 token 不匹配，切 jieba 后可能改变），若未来信号顺序
        // 或分词变化导致 source 非 hype，应先确认 HyPE 路仍工作而非直接判失败。
        assert_eq!(
            v["results"][0]["memory_id"], "mem_hype_1",
            "wrong memory hit through dispatch: {out}"
        );
        // #R61 test/medium：**语义通道确定性证据**——fused source 取 RRF 合并首信号
        // （依赖信号顺序与分词，jieba 落地会假红）；content 向量与 query 正交
        // （cosine=0 被滤），hype 路是语义通道唯一贡献者 → sem_cos ≈ 1.0。
        let sem_cos = v["results"][0]["sem_cos"].as_f64().unwrap_or(0.0);
        assert!(
            (sem_cos - 1.0).abs() < 1e-3,
            "expected hype-road sem_cos ≈ 1.0, got {sem_cos}: {out}"
        );
        // #R66 test/low：**channel_scores/primary_channel 断言**（替代顺序依赖的
        // source）——semantic 通道幅度 > 0 即 hype 路贡献真实可证（归因回归如
        // 恒标 content 路时 semantic 通道缺失会红）。
        let sem_channel = v["results"]
            .as_array()
            .and_then(|arr| arr.first())
            .and_then(|r| r["channel_scores"].as_object())
            .and_then(|m| m.get("semantic"))
            .and_then(|s| s.as_f64())
            .unwrap_or(0.0);
        assert!(
            sem_channel > 0.0,
            "semantic channel missing from results[0]: {out}"
        );
    }

    fn build_test_state() -> Arc<AppState> {
        build_test_state_with_embedding_url("")
    }

    fn build_test_state_with_embedding_url(embedding_url: &str) -> Arc<AppState> {
        // 每个测试用独立的共享内存库名，避免 :memory: 进程级共享导致的配额/数据串扰
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let db_path = format!(
            "file:memoria_mcp_{}_{}?mode=memory&cache=shared",
            std::process::id(),
            seq
        );
        let pool = memoria_core::storage::create_pool(&db_path, 4).expect("pool");
        memoria_core::storage::init_schema(&pool).expect("schema");
        memoria_core::storage::init_core_tables(&pool).expect("core");
        memoria_core::storage::migrate_superseded_by(&pool).expect("migrate superseded_by");
        memoria_core::storage::migrate_event_time(&pool).expect("migrate event_time");
        memoria_core::storage::migrate_temporal(&pool).expect("migrate temporal");
        memoria_core::storage::migrate_extract_fields(&pool).expect("migrate extract fields");
        memoria_core::storage::migrate_evolution(&pool).expect("migrate evolution");
        memoria_core::storage::migrate_phasea_p1(&pool).expect("migrate phasea p1");
        memoria_core::storage::migrate_memory_relation_types(&pool)
            .expect("migrate relation types");
        memoria_core::quota::init_quota_table(&pool).expect("quota table");
        let auth_pool = memoria_core::storage::create_pool(":memory:", 4).expect("auth pool");
        memoria_core::storage::init_schema(&auth_pool).expect("auth schema");
        memoria_core::auth::init_auth_tables(&auth_pool).expect("auth tables");

        // P2-12：测试夹具也需要审计通道；丢弃 receiver（测试不校验审计落库）
        let (audit_tx, _audit_rx) = tokio::sync::mpsc::channel(1024);

        Arc::new(AppState {
            pool,
            auth_pool,
            hnsw: Arc::new(memoria_core::vector::HnswIndex::new()),
            hype_hnsw: Arc::new(memoria_core::vector::HnswIndex::new()),
            hnsw_status: "uninitialized".to_string(),
            query_cache: Arc::new(memoria_core::vector::QueryCache::new()),
            admin_key: "test-admin-key".to_string(),
            bridge_url: "http://127.0.0.1:9000/mcp".to_string(),
            embedding_url: embedding_url.to_string(),
            consolidation_url: String::new(),
            consolidation_model: "qwen3.8-flash".to_string(),
            consolidation_key: String::new(),
            graph_url: "http://127.0.0.1:8779".to_string(),
            http_client: reqwest::Client::new(),
            db_path: ":memory:".to_string(),
            backup_dir: ".".to_string(),
            vec_index_path: ":memory:".to_string(),
            auth_db_path: "audit.db".to_string(),
            audit_tx,
        })
    }

    /// 起一个假 embed 服务：accept 后既不读请求也不回包（连接挂起），并在每次
    /// accept 时递增 `accepted`。线程不 join，测试进程退出即结束。
    fn spawn_hanging_embed_server(
        accepted: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) -> std::net::SocketAddr {
        use std::sync::atomic::Ordering;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().take(64) {
                match stream {
                    Ok(s) => {
                        accepted.fetch_add(1, Ordering::SeqCst);
                        held.push(s);
                    }
                    Err(_) => break,
                }
            }
            std::thread::sleep(std::time::Duration::from_secs(30));
            drop(held);
        });
        addr
    }

    /// 确定性假 embed：accept 后立刻丢弃连接（探活收到 EOF/空响应即判失败），
    /// 不依赖“端口恰好空闲”的竞态。线程不 join，测试进程退出即结束。
    fn spawn_drop_connection_embed_server() -> std::net::SocketAddr {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(s) => drop(s),
                    Err(_) => break,
                }
            }
        });
        addr
    }

    /// 缺陷回归：/health 的同步 embed 探活必须走 spawn_blocking。单 worker 下
    /// 并发 /health 挂起在假 embed 上时，快速请求不能被拖住，且 /health 自身
    /// 要在探活预算内返回（仍返回 200，body 状态 degraded）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_health_route_spawn_blocking_fast_request_not_blocked() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let accepted = Arc::new(AtomicUsize::new(0));
        let embed_addr = spawn_hanging_embed_server(accepted.clone());
        let state =
            build_test_state_with_embedding_url(&format!("http://{}/embed", embed_addr));
        let app = build_app(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let base = format!("http://{}", addr);

        // 并发 4 个 /health（每个都会卡在假 embed 上约 2s）
        let finished = Arc::new(AtomicUsize::new(0));
        let mut health_tasks = Vec::new();
        for _ in 0..4 {
            let c = client.clone();
            let u = format!("{}/health", base);
            let finished = finished.clone();
            health_tasks.push(tokio::spawn(async move {
                let start = Instant::now();
                let resp = c.get(&u).send().await;
                let elapsed = start.elapsed();
                let out = match resp {
                    Ok(r) => {
                        let status = r.status().as_u16();
                        let body: serde_json::Value = r.json().await.unwrap_or_default();
                        (status, body, elapsed)
                    }
                    Err(e) => (
                        0u16,
                        serde_json::json!({ "error": e.to_string() }),
                        elapsed,
                    ),
                };
                finished.fetch_add(1, Ordering::SeqCst);
                out
            }));
        }

        // 等 4 条探活连接都到达假 embed（计数 4）再发快速请求，避免固定 sleep 假通过
        let wait_start = Instant::now();
        while accepted.load(Ordering::SeqCst) < 4 {
            assert!(
                wait_start.elapsed() < Duration::from_secs(10),
                "等待 4 个 /health 探活到达假 embed 超时（accepted={}）",
                accepted.load(Ordering::SeqCst)
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        // 快速请求（GET / → 307 重定向）不应被 /health 探活拖住
        let fast_start = Instant::now();
        let fast_resp = client
            .get(format!("{}/", base))
            .send()
            .await
            .expect("fast request must complete");
        let fast_elapsed = fast_start.elapsed();
        assert_eq!(fast_resp.status().as_u16(), 307, "GET / 应 307 重定向");
        // 结构信号：快速请求完成时 4 个 /health 任务都还没返回
        assert_eq!(
            finished.load(Ordering::SeqCst),
            0,
            "快速请求完成时不应有 /health 任务已返回（结构信号）"
        );
        assert!(
            fast_elapsed < Duration::from_millis(2000),
            "快速请求被 /health 阻塞：{:?}",
            fast_elapsed
        );

        for t in health_tasks {
            let (status, body, elapsed) = t.await.unwrap();
            assert_eq!(status, 200, "/health 必须返回 200: {}", body);
            assert_eq!(
                body["status"], "degraded",
                "embed 挂起时 body.status 应为 degraded: {}",
                body
            );
            assert!(
                elapsed < Duration::from_millis(2500 + 1500),
                "/health 应在探活预算内返回，实际 {:?}",
                elapsed
            );
        }
        server.abort();
    }

    /// 契约钉死：embed 服务不可达（确定性假服务 accept 后立刻断连，探活收到 EOF/空响应
    /// 判失败）时 /health 仍返回 200 且 body.status == "degraded"
    /// （agent-core 只比对状态码；非 200 会在 embed 短暂不可达时误杀 memoria）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn test_health_route_closed_embed_port_returns_200_degraded() {
        let embed_addr = spawn_drop_connection_embed_server();
        let state =
            build_test_state_with_embedding_url(&format!("http://{}/embed", embed_addr));
        let app = build_app(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let resp = client
            .get(format!("http://{}/health", addr))
            .send()
            .await
            .expect("request /health");
        let code = resp.status().as_u16();
        let body: serde_json::Value = resp.json().await.expect("json body");
        server.abort();
        assert_eq!(code, 200, "embed 不可达时 /health 必须仍是 200: {}", body);
        assert_eq!(body["status"], "degraded", "body: {}", body);
        assert_eq!(body["embed"]["status"], "fail", "body: {}", body);
    }

    /// 外层 2500ms timeout：阻塞池被打满（模拟 MCP dispatch 占满生产默认 8 线程）时，
    /// /health 不能无限排队等待，必须在预算内按降级返回（对外仍 200）。
    /// 修复前行为：无外层 timeout，会等占位任务 3s 结束、探活真正跑完才返回
    /// （message 为实际探活错误而非“嵌入探活排队/执行超时”）。
    #[test]
    fn test_health_timeout_when_blocking_pool_queued() {
        use std::time::{Duration, Instant};
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // 占住唯一 blocking 线程 3s（大于外层 2500ms timeout），并确认已开始占用
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                std::thread::sleep(Duration::from_millis(3000));
            });
            started_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("blocking 占位任务应已启动");

            let state = build_test_state_with_embedding_url("http://127.0.0.1:1/embed");
            let start = Instant::now();
            let body = health_check(axum::extract::State(state)).await.0;
            let elapsed = start.elapsed();
            assert_eq!(body["status"], "degraded", "body: {}", body);
            assert_eq!(body["embed"]["status"], "fail", "body: {}", body);
            let msg = body["embed"]["message"].as_str().unwrap_or("");
            assert!(
                msg.contains("嵌入探活排队/执行超时"),
                "应命中外层超时降级（而非等排队完成后返回探活结果），message={:?}, elapsed={:?}",
                msg,
                elapsed
            );
            assert!(
                elapsed >= Duration::from_millis(2400) && elapsed < Duration::from_millis(5000),
                "外层 timeout 应在 2500ms 左右触发，实际 {:?}",
                elapsed
            );
            let duration_ms = body["embed"]["duration_ms"].as_u64().unwrap_or(0);
            assert!(
                duration_ms >= 2400,
                "duration_ms 应为实际耗时（非 0），got {duration_ms}"
            );
        });
    }

    // ── P3-0: embed_query 解析 + 优雅降级验证 ──
    #[tokio::test]
    async fn test_embed_query_parses_mock_response() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        let h = std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut s = stream.unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).unwrap(); // 读掉请求
                let body = r#"{"embeddings":[[0.1,0.2,0.3]],"dim":3,"model":"x"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let client = reqwest::Client::new();
        let v = super::embed_query(&client, &url, "hello", false).await;
        h.join().unwrap();
        assert_eq!(v, Some(vec![0.1f32, 0.2, 0.3]), "应解析出 embeddings[0]");
    }

    #[tokio::test]
    async fn test_embed_query_handles_500_gracefully() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let url = format!("http://{}", addr);
        let h = std::thread::spawn(move || {
            for stream in listener.incoming().take(1) {
                let mut s = stream.unwrap();
                let _ = s.read(&mut [0u8; 4096]).unwrap();
                let resp = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let client = reqwest::Client::new();
        let v = super::embed_query(&client, &url, "hello", false).await;
        h.join().unwrap();
        assert_eq!(v, None, "500 应优雅降级为 None，而非报错");
    }

    #[test]
    fn test_health_full_no_auth_is_forbidden() {
        let state = build_test_state();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let headers = axum::http::HeaderMap::new();
            let res = health_check_full(axum::extract::State(state), headers).await;
            assert!(res.is_err(), "anonymous /health/full must return 403");
        });
    }

    #[test]
    fn test_health_full_legacy_admin_key_ok() {
        let state = build_test_state();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(
                "x-admin-key",
                axum::http::HeaderValue::from_static("test-admin-key"),
            );
            let res = health_check_full(axum::extract::State(state), headers).await;
            assert!(res.is_ok(), "valid admin key must allow /health/full");
        });
    }

    // ── P0-3：profile_bucket 配额（每 ns ≤10/分钟，admin 豁免，见 §14.1 Q3）──
    #[test]
    fn test_profile_bucket_limits_agent_then_exempts_admin() {
        let state = build_test_state();
        memoria_core::quota::init_quota_table(&state.pool).expect("quota table");
        let agent_auth = memoria_core::auth::AuthResult {
            agent_id: "agent/x".to_string(),
            allowed_ns: vec!["agent/x".to_string()],
            role: "read_write".to_string(),
        };
        let ns = serde_json::json!({ "namespace": "agent/x" });

        // 前 10 次 agent 调用放行，第 11 次被 profile_bucket 限流
        let mut allowed = 0;
        let mut denied = 0;
        for _ in 0..11 {
            let args = ns.as_object().unwrap().clone();
            let text = dispatch(&state, "memory_profile", &args, &agent_auth);
            if text.contains(r#""status":"ok""#) {
                allowed += 1;
            } else if text.contains("quota_exceeded") {
                denied += 1;
            } else {
                panic!("unexpected profile response: {}", text);
            }
        }
        assert_eq!(allowed, 10, "agent 前 10 次 profile 应放行");
        assert_eq!(denied, 1, "第 11 次 profile 应被 profile_bucket 限流");

        // admin 角色豁免：再调 5 次均放行
        let admin_auth = memoria_core::auth::AuthResult {
            agent_id: "admin".to_string(),
            allowed_ns: vec!["*".to_string()],
            role: "admin".to_string(),
        };
        for _ in 0..5 {
            let args = ns.as_object().unwrap().clone();
            let text = dispatch(&state, "memory_profile", &args, &admin_auth);
            assert!(
                text.contains(r#""status":"ok""#),
                "admin 应豁免 profile_bucket，但得到: {}",
                text
            );
        }
    }

    #[test]
    fn test_memory_context_returns_prompt_block() {
        let state = build_test_state();
        let auth = memoria_core::auth::AuthResult {
            agent_id: "agent/x".to_string(),
            allowed_ns: vec!["agent/x".to_string()],
            role: "read_write".to_string(),
        };
        let args = serde_json::json!({
            "namespace": "agent/x",
            "query": "测试回忆",
            "include_profile": true
        })
        .as_object()
        .unwrap()
        .clone();
        let text = dispatch(&state, "memory_context", &args, &auth);
        let v: serde_json::Value = serde_json::from_str(&text).expect("valid json");
        assert_eq!(v["status"], "ok", "memory_context response: {}", text);
        assert!(
            v["prompt_block"].is_string(),
            "memory_context 应产出 prompt_block"
        );
        assert!(v["profile"].is_object(), "memory_context 应含 profile 块");
    }

    // ── dispatch 路由补齐（Phase 4 未完成项）：unknown tool / 写路径 roundtrip / ns 默认 ──

    #[test]
    fn test_dispatch_unknown_tool_rejected() {
        let state = build_test_state();
        let auth = memoria_core::auth::AuthResult {
            agent_id: "tester".to_string(),
            allowed_ns: vec!["*".to_string()],
            role: "admin".to_string(),
        };
        let out = dispatch(
            &state,
            "no_such_tool_xyz",
            &serde_json::Map::new(),
            &auth,
        );
        assert!(
            out.contains(r#"error":"Unknown tool: no_such_tool_xyz"#),
            "unknown tool 应返回路由 fallthrough 错误，得到: {}",
            out
        );
    }

    #[test]
    fn test_dispatch_remember_observe_roundtrip() {
        let state = build_test_state();
        let auth = memoria_core::auth::AuthResult {
            agent_id: "tester".to_string(),
            allowed_ns: vec!["agent/test".to_string()],
            role: "admin".to_string(),
        };
        let ns = "agent/test";

        // 1) memory_remember 写路径
        let mut remember_args = serde_json::Map::new();
        remember_args.insert("content".into(), serde_json::Value::String("记忆路由测试独有词元 XYZ42".into()));
        remember_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        remember_args.insert("category".into(), serde_json::Value::String("fact".into()));
        let out = dispatch(&state, "memory_remember", &remember_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("remember returns JSON");
        assert_eq!(v["status"], "remembered", "remember 响应: {}", out);
        let mem_id = v["id"].as_str().expect("remember 应返回 id").to_string();
        assert!(!mem_id.is_empty());

        // 2) memory_observe 写路径
        let mut observe_args = serde_json::Map::new();
        observe_args.insert("dialog".into(), serde_json::Value::String("记忆观察测试独有词元 QRS77".into()));
        observe_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        let out = dispatch(&state, "memory_observe", &observe_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("observe returns JSON");
        assert_eq!(v["status"], "observed", "observe 响应: {}", out);
        let obs_id = v["id"].as_str().expect("observe 应返回 id").to_string();
        assert!(!obs_id.is_empty());

        // 3) 落库实证：两条都进 memories
        {
            let conn = state.pool.get().unwrap();
            let n: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM memories WHERE namespace = ?1",
                    rusqlite::params![ns],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(n >= 2, "memories 应至少 2 行（remember+observe），实际 {}", n);
            let saved: String = conn
                .query_row(
                    "SELECT content FROM memories WHERE id = ?1",
                    rusqlite::params![mem_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert!(
                saved.contains("记忆路由测试独有词元"),
                "content 应原样落库（未压缩），实际: {}",
                saved
            );
        }

        // 4) memory_search 经 dispatch 召回 remember 的记忆
        let mut search_args = serde_json::Map::new();
        search_args.insert("query".into(), serde_json::Value::String("记忆路由测试独有词元".into()));
        search_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        search_args.insert("max_results".into(), serde_json::Value::from(10));
        let out = dispatch(&state, "memory_search", &search_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("search returns JSON");
        assert_eq!(v["status"], "ok", "search 响应: {}", out);
        let hits = v["results"].as_array().expect("results 应为数组");
        assert!(
            hits.iter().any(|r| r["memory_id"].as_str() == Some(mem_id.as_str())),
            "search 应召回 remember 的记忆 {}，实际: {}",
            mem_id,
            out
        );

        // 5) memory_recall 同路由可召回——用 observe 专属词元做 query（与 remember 内容不同，
        //    不依赖 RRF 融合的时序/importance 噪声兜底，直接验证 observe 行可被召回）
        let mut recall_args = serde_json::Map::new();
        recall_args.insert(
            "query".into(),
            serde_json::Value::String("记忆观察测试独有词元".into()),
        );
        recall_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        recall_args.insert("max_results".into(), serde_json::Value::from(10));
        let out = dispatch(&state, "memory_recall", &recall_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("recall returns JSON");
        assert_eq!(v["status"], "ok", "recall 响应: {}", out);
        assert!(
            v["results"]
                .as_array()
                .map(|arr| arr.iter().any(|r| r["memory_id"].as_str() == Some(obs_id.as_str())))
                .unwrap_or(false),
            "recall 应召回 observe 的记忆 {}，实际: {}",
            obs_id,
            out
        );

        // 6) admin 门禁的只读工具经 dispatch 可达（db_stats / memory_health）
        let out = dispatch(&state, "db_stats", &serde_json::Map::new(), &auth);
        assert!(out.contains(r#""status":"ok""#), "db_stats 响应: {}", out);
        let out = dispatch(&state, "memory_health", &serde_json::Map::new(), &auth);
        assert!(out.contains(r#""status":"ok""#), "memory_health 响应: {}", out);
    }

    /// 2026-10-04 审查修复回归：确认状态机守卫——confirm 仅 pending→active；
    /// reject 可 pending/active→rejected；rejected 为终态，confirm 不得复活（409）。
    #[test]
    fn test_confirm_state_machine_guards() {
        let state = build_test_state();
        let auth = memoria_core::auth::AuthResult {
            agent_id: "tester".to_string(),
            allowed_ns: vec!["agent/test".to_string()],
            role: "admin".to_string(),
        };
        let ns = "agent/test";

        let mut pend_args = serde_json::Map::new();
        pend_args.insert(
            "content".into(),
            serde_json::Value::String("守卫测试待确认观察 PENDING99".into()),
        );
        pend_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        pend_args.insert("confirm".into(), serde_json::Value::Bool(false));
        let out = dispatch(&state, "memory_remember", &pend_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("JSON");
        assert_eq!(v["status"], "remembered", "pending 写入: {out}");
        let pend_id = v["id"].as_str().unwrap().to_string();

        let mut act_args = serde_json::Map::new();
        act_args.insert(
            "content".into(),
            serde_json::Value::String("守卫测试已确认事实 ACTIVE88".into()),
        );
        act_args.insert("namespace".into(), serde_json::Value::String(ns.into()));
        let out = dispatch(&state, "memory_remember", &act_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("JSON");
        assert_eq!(v["status"], "remembered", "active 写入: {out}");
        let act_id = v["id"].as_str().unwrap().to_string();

        let mut call = |tool: &str, id: &str| -> serde_json::Value {
            let mut m = serde_json::Map::new();
            m.insert("namespace".into(), serde_json::Value::String(ns.into()));
            m.insert("memory_id".into(), serde_json::Value::String(id.into()));
            let out = dispatch(&state, tool, &m, &auth);
            serde_json::from_str(&out).expect("JSON")
        };

        // active 记忆再 confirm → 409（confirm 仅从 pending 出发）
        let v = call("memory_confirm", &act_id);
        assert_eq!(v["code"], 409, "confirm(active) 应 409: {v}");
        // pending → confirm → ok
        let v = call("memory_confirm", &pend_id);
        assert_eq!(v["status"], "ok", "confirm(pending) 应成功: {v}");
        // 已 active 再 confirm → 409（幂等区分）
        let v = call("memory_confirm", &pend_id);
        assert_eq!(v["code"], 409, "重复 confirm 应 409: {v}");
        // active → reject → ok
        let v = call("memory_reject", &act_id);
        assert_eq!(v["status"], "ok", "reject(active) 应成功: {v}");
        // rejected → confirm 复活 → 409（终态）
        let v = call("memory_confirm", &act_id);
        assert_eq!(v["code"], 409, "rejected 复活应 409: {v}");
        // rejected → 再 reject → 409
        let v = call("memory_reject", &act_id);
        assert_eq!(v["code"], 409, "重复 reject 应 409: {v}");
        // 不存在 → 404
        let v = call("memory_confirm", "deadbeef00000000");
        assert_eq!(v["code"], 404, "不存在应 404: {v}");
    }

    #[test]
    fn test_resolve_update_supersede_no_explicit_adopts_tid() {
        use super::{UpdateSupersedeResolution, resolve_update_supersede};
        assert_eq!(
            resolve_update_supersede("", "synth_tid_b", true),
            UpdateSupersedeResolution::Adopt("synth_tid_b".into())
        );
    }

    #[test]
    fn test_resolve_update_supersede_same_target_adopts_tid() {
        use super::{UpdateSupersedeResolution, resolve_update_supersede};
        assert_eq!(
            resolve_update_supersede("synth_tid_b", "synth_tid_b", true),
            UpdateSupersedeResolution::Adopt("synth_tid_b".into())
        );
    }

    #[test]
    fn test_resolve_update_supersede_conflict_keeps_explicit() {
        use super::{UpdateSupersedeResolution, resolve_update_supersede};
        assert_eq!(
            resolve_update_supersede("synth_tid_a", "synth_tid_b", true),
            UpdateSupersedeResolution::KeepExplicit("synth_tid_a".into())
        );
    }

    #[test]
    fn test_resolve_update_supersede_invalid_tid_is_bad_target() {
        use super::{UpdateSupersedeResolution, resolve_update_supersede};
        assert_eq!(
            resolve_update_supersede("synth_tid_a", "synth_tid_b", false),
            UpdateSupersedeResolution::BadTarget
        );
    }

    #[test]
    fn test_resolve_noop_supersede_empty_drops() {
        use super::{NoopSupersedeResolution, resolve_noop_supersede};
        assert_eq!(resolve_noop_supersede(""), NoopSupersedeResolution::Drop);
    }

    #[test]
    fn test_resolve_noop_supersede_explicit_keeps() {
        use super::{NoopSupersedeResolution, resolve_noop_supersede};
        // 显式目标与 NOOP target 不同，或恰好相同，均不采纳「不落库」判定。
        assert_eq!(
            resolve_noop_supersede("synth_mem_a"),
            NoopSupersedeResolution::KeepExplicit
        );
        assert_eq!(
            resolve_noop_supersede("synth_mem_b"),
            NoopSupersedeResolution::KeepExplicit
        );
    }

    /// 起一个假的 OpenAI 兼容 chat/completions 服务，恒定返回指定 action 与 target_id 的判定。
    fn spawn_consolidation_mock_action(
        target_id: &str,
        action: &str,
    ) -> std::net::SocketAddr {
        use std::io::{Read, Write};
        let target = target_id.to_string();
        let action = action.to_string();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(4) {
                let Ok(mut s) = stream else { continue };
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                loop {
                    let Ok(n) = s.read(&mut tmp) else { break };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        let len = headers
                            .lines()
                            .find_map(|l| {
                                l.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .and_then(|v| v.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        if buf.len() >= pos + 4 + len {
                            break;
                        }
                    }
                }
                let decision = serde_json::json!({
                    "action": action,
                    "target_id": target,
                    "reason": "合成判定理由",
                    "entities": [],
                    "edges": []
                })
                .to_string();
                let body = serde_json::json!({
                    "choices": [{"message": {"content": decision}}]
                })
                .to_string();
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        addr
    }

    /// 原有夹具包装：恒定返回指向 target_id 的 UPDATE 判定。
    fn spawn_consolidation_mock(target_id: &str) -> std::net::SocketAddr {
        spawn_consolidation_mock_action(target_id, "UPDATE")
    }

    /// 调用方显式指定取代 A，整合判定却指向 B：最终必须只取代 A，不能覆盖显式目标。
    #[tokio::test]
    async fn test_consolidation_update_keeps_explicit_supersedes_id() {
        use memoria_core::vector::{DIM, VectorEntry};
        let ns = "agent/synth";
        let id_a = "synth_mem_a";
        let id_b = "synth_mem_b";
        let content = "合成的新事实内容，用于整合判定覆盖测试";

        let addr = spawn_consolidation_mock(id_b);
        let base = build_test_state();
        let mut st = Arc::try_unwrap(base).unwrap_or_else(|_| panic!("unique state"));
        st.consolidation_url = format!("http://{}/v1/chat/completions", addr);
        let state = Arc::new(st);

        let badge = memoria_core::auth::register_agent(
            &state.auth_pool,
            "synth_tester",
            "synthetic",
            &[ns],
            "admin",
        )
        .expect("register agent");
        {
            let conn = state.pool.get().unwrap();
            for (mid, text) in [
                (id_a, "合成的旧事实 A"),
                (id_b, "合成的旧事实 B"),
            ] {
                conn.execute(
                    "INSERT INTO memories (id, namespace, content, importance) VALUES (?1, ?2, ?3, 3)",
                    rusqlite::params![mid, ns, text],
                )
                .unwrap();
            }
        }
        // 检索向量与记忆向量余弦 0.8：HNSW 能召回 A/B，但低于近重复阈值 0.92。
        let mut qv = vec![0.0f32; DIM];
        qv[0] = 1.0;
        let mut mv = vec![0.0f32; DIM];
        mv[0] = 0.8;
        mv[1] = 0.6;
        state
            .hnsw
            .add(&[
                VectorEntry { id: id_a.into(), vector: mv.clone() },
                VectorEntry { id: id_b.into(), vector: mv },
            ])
            .unwrap();
        state.query_cache.put(content, qv);

        let mut arguments = serde_json::Map::new();
        arguments.insert("content".into(), serde_json::Value::String(content.into()));
        arguments.insert("namespace".into(), serde_json::Value::String(ns.into()));
        arguments.insert("supersedes_id".into(), serde_json::Value::String(id_a.into()));
        let mut params = serde_json::Map::new();
        params.insert("name".into(), serde_json::Value::String("memory_remember".into()));
        params.insert("arguments".into(), serde_json::Value::Object(arguments));
        let resp = handle_tool_call(
            &state,
            &params,
            &serde_json::json!(1),
            "synth_tester",
            &badge.badge_token,
            "synth-trace",
        )
        .await;
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text")
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&text).expect("remember returns JSON");
        assert_eq!(v["status"], "remembered", "remember 响应: {text}");
        let new_id = v["id"].as_str().expect("new id").to_string();

        let conn = state.pool.get().unwrap();
        let sup_a: Option<String> = conn
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                rusqlite::params![id_a],
                |r| r.get(0),
            )
            .unwrap();
        let sup_b: Option<String> = conn
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                rusqlite::params![id_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            sup_a.as_deref(),
            Some(new_id.as_str()),
            "显式目标 A 应被取代，响应: {text}"
        );
        assert_eq!(
            sup_b, None,
            "整合目标 B 不应被取代，响应: {text}"
        );
        let log_action: Option<String> = conn
            .query_row(
                "SELECT action FROM consolidation_log ORDER BY rowid DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .ok();
        assert_eq!(
            log_action.as_deref(),
            Some("UPDATE_KEEP_EXPLICIT"),
            "应记录保留显式目标的动作名"
        );
    }

    const SYNTH_NOOP_CONTENT: &str = "合成的新事实内容，用于整合判定 NOOP 回归测试";

    /// NOOP 路径用例的公共夹具：命名空间 agent/synth 插入旧记忆 A/B，
    /// 召回向量与内容向量余弦 0.8（低于近重复阈值 0.92），整合判定服务返回指定 action + target_id。
    fn setup_consolidation_noop_state(action: &str, target_id: &str) -> (Arc<AppState>, String) {
        use memoria_core::vector::{DIM, VectorEntry};
        let ns = "agent/synth";
        let addr = spawn_consolidation_mock_action(target_id, action);
        let base = build_test_state();
        let mut st = Arc::try_unwrap(base).unwrap_or_else(|_| panic!("unique state"));
        st.consolidation_url = format!("http://{}/v1/chat/completions", addr);
        let state = Arc::new(st);
        let badge = memoria_core::auth::register_agent(
            &state.auth_pool,
            "synth_tester",
            "synthetic",
            &[ns],
            "admin",
        )
        .expect("register agent");
        {
            let conn = state.pool.get().unwrap();
            for (mid, text) in [
                ("synth_mem_a", "合成的旧事实 A"),
                ("synth_mem_b", "合成的旧事实 B"),
            ] {
                conn.execute(
                    "INSERT INTO memories (id, namespace, content, importance) VALUES (?1, ?2, ?3, 3)",
                    rusqlite::params![mid, ns, text],
                )
                .unwrap();
            }
        }
        let mut qv = vec![0.0f32; DIM];
        qv[0] = 1.0;
        let mut mv = vec![0.0f32; DIM];
        mv[0] = 0.8;
        mv[1] = 0.6;
        state
            .hnsw
            .add(&[
                VectorEntry { id: "synth_mem_a".into(), vector: mv.clone() },
                VectorEntry { id: "synth_mem_b".into(), vector: mv },
            ])
            .unwrap();
        state.query_cache.put(SYNTH_NOOP_CONTENT, qv);
        (state, badge.badge_token)
    }

    /// 调用方显式指定取代 A，整合判定却为 NOOP 指向 B：不得静默丢弃显式取代请求。
    #[tokio::test]
    async fn test_consolidation_noop_keeps_explicit_supersedes_id() {
        let ns = "agent/synth";
        let id_a = "synth_mem_a";
        let id_b = "synth_mem_b";
        let (state, badge_token) = setup_consolidation_noop_state("NOOP", id_b);

        let mut arguments = serde_json::Map::new();
        arguments.insert("content".into(), serde_json::Value::String(SYNTH_NOOP_CONTENT.into()));
        arguments.insert("namespace".into(), serde_json::Value::String(ns.into()));
        arguments.insert("supersedes_id".into(), serde_json::Value::String(id_a.into()));
        let mut params = serde_json::Map::new();
        params.insert("name".into(), serde_json::Value::String("memory_remember".into()));
        params.insert("arguments".into(), serde_json::Value::Object(arguments));
        let resp = handle_tool_call(
            &state,
            &params,
            &serde_json::json!(1),
            "synth_tester",
            &badge_token,
            "synth-trace",
        )
        .await;
        let text = resp["result"]["content"][0]["text"]
            .as_str()
            .expect("tool text")
            .to_string();
        let v: serde_json::Value = serde_json::from_str(&text).expect("remember returns JSON");
        assert_eq!(v["status"], "remembered", "remember 响应: {text}");
        assert_eq!(v["action"], "superseded_explicit", "remember 响应: {text}");
        let new_id = v["id"].as_str().expect("new id").to_string();
        assert_ne!(new_id, id_a, "新 id 不应等于显式目标 A");
        assert_ne!(new_id, id_b, "新 id 不应等于 NOOP 目标 B");

        let conn = state.pool.get().unwrap();
        let sup_a: Option<String> = conn
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                rusqlite::params![id_a],
                |r| r.get(0),
            )
            .unwrap();
        let sup_b: Option<String> = conn
            .query_row(
                "SELECT superseded_by FROM memories WHERE id = ?1",
                rusqlite::params![id_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sup_a.as_deref(), Some(new_id.as_str()), "显式目标 A 应被取代，响应: {text}");
        assert_eq!(sup_b, None, "NOOP 目标 B 不应被取代，响应: {text}");
        let (log_action, log_target, log_reason): (Option<String>, Option<String>, Option<String>) =
            conn.query_row(
                "SELECT action, target_id, reason FROM consolidation_log ORDER BY rowid DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(log_action.as_deref(), Some("NOOP_KEEP_EXPLICIT"));
        assert_eq!(log_target.as_deref(), Some(id_b));
        assert!(
            log_reason
                .unwrap_or_default()
                .contains(&format!("({})", id_b)),
            "reason 应保留 NOOP 目标与判定理由"
        );
    }

    /// 整合判定 NOOP 且调用方未指定（含空串）显式目标时，沿用不落库行为。
    #[tokio::test]
    async fn test_consolidation_noop_without_explicit_does_not_write() {
        let ns = "agent/synth";
        let id_b = "synth_mem_b";
        let (state, badge_token) = setup_consolidation_noop_state("NOOP", id_b);

        for explicit in [None, Some("")] {
            let mut arguments = serde_json::Map::new();
            arguments.insert("content".into(), serde_json::Value::String(SYNTH_NOOP_CONTENT.into()));
            arguments.insert("namespace".into(), serde_json::Value::String(ns.into()));
            if let Some(e) = explicit {
                arguments.insert("supersedes_id".into(), serde_json::Value::String(e.into()));
            }
            let mut params = serde_json::Map::new();
            params.insert("name".into(), serde_json::Value::String("memory_remember".into()));
            params.insert("arguments".into(), serde_json::Value::Object(arguments));
            let resp = handle_tool_call(
                &state,
                &params,
                &serde_json::json!(1),
                "synth_tester",
                &badge_token,
                "synth-trace",
            )
            .await;
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .expect("tool text")
                .to_string();
            let v: serde_json::Value = serde_json::from_str(&text).expect("remember returns JSON");
            assert_eq!(v["status"], "remembered", "remember 响应: {text}");
            assert_eq!(v["action"], "no_change_consolidated", "remember 响应: {text}");
            assert_eq!(v["id"], id_b, "应返回 NOOP 目标 id，响应: {text}");
        }

        let conn = state.pool.get().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE namespace = ?1",
                rusqlite::params![ns],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 2, "NOOP 且无显式目标时不得落库");
        let (log_action, log_target): (Option<String>, Option<String>) = conn
            .query_row(
                "SELECT action, target_id FROM consolidation_log ORDER BY rowid DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(log_action.as_deref(), Some("NOOP"));
        assert_eq!(log_target.as_deref(), Some(id_b));
    }

    #[test]
    fn test_dispatch_namespace_defaults_to_default() {
        let state = build_test_state();
        let auth = memoria_core::auth::AuthResult {
            agent_id: "tester".to_string(),
            allowed_ns: vec!["*".to_string()],
            role: "admin".to_string(),
        };
        // 不传 namespace → dispatch 应落到 "default"
        let mut remember_args = serde_json::Map::new();
        remember_args.insert("content".into(), serde_json::Value::String("默认命名空间测试独有词元 WX88".into()));
        let out = dispatch(&state, "memory_remember", &remember_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("remember returns JSON");
        assert_eq!(v["status"], "remembered", "remember 响应: {}", out);
        let mem_id = v["id"].as_str().expect("id").to_string();
        {
            let conn = state.pool.get().unwrap();
            let ns_val: String = conn
                .query_row(
                    "SELECT namespace FROM memories WHERE id = ?1",
                    rusqlite::params![mem_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(ns_val, "default", "缺省 ns 应为 default");
        }
        // 不传 namespace 的 search 应能命中同一默认 ns
        let mut search_args = serde_json::Map::new();
        search_args.insert("query".into(), serde_json::Value::String("默认命名空间测试独有词元".into()));
        search_args.insert("max_results".into(), serde_json::Value::from(10));
        let out = dispatch(&state, "memory_search", &search_args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("search returns JSON");
        assert_eq!(v["status"], "ok", "search 响应: {}", out);
        assert!(
            v["results"]
                .as_array()
                .map(|arr| arr.iter().any(|r| r["memory_id"].as_str() == Some(mem_id.as_str())))
                .unwrap_or(false),
            "default ns search 应命中 {}，实际: {}",
            mem_id,
            out
        );
    }

    /// /health 必须如实暴露 hnsw_audit / hype_audit；未完成也算健康。
    #[tokio::test]
    async fn test_health_includes_hnsw_audit_fields() {
        let state = build_test_state();
        let body = health_check(axum::extract::State(state.clone())).await.0;
        assert_ne!(body["status"], "fail", "审计未完成不算健康检查失败: {body}");
        assert_eq!(body["hnsw_audit"]["status"], "not_run", "health: {body}");
        assert_eq!(body["hnsw_audit"]["checked"], 0, "health: {body}");
        assert_eq!(body["hnsw_audit"]["unreachable"], 0, "health: {body}");
        assert_eq!(body["hype_audit"]["status"], "not_run", "health: {body}");

        let audit = state.hnsw.audit_reachability(128, 2048, 1);
        assert_eq!(audit.checked, 0);
        let body2 = health_check(axum::extract::State(state.clone())).await.0;
        assert_ne!(body2["status"], "fail", "health: {body2}");
        assert_eq!(body2["hnsw_audit"]["status"], "done", "health: {body2}");
        assert_eq!(body2["hnsw_audit"]["checked"], 0, "health: {body2}");
    }

    /// memory_import 带回向量的行必须不加重启就进入运行中的 HNSW 索引。
    #[test]
    fn test_dispatch_memory_import_indexes_vectors_live() {
        use base64::Engine as _;
        use memoria_core::vector::DIM;
        let state = build_test_state();
        let auth = AuthResult {
            agent_id: "tester".into(),
            allowed_ns: vec!["agent/import".into()],
            role: "admin".into(),
        };
        let mut vec = vec![0.0f32; DIM];
        vec[0] = 1.0;
        let blob: Vec<u8> = vec.iter().flat_map(|x| x.to_le_bytes()).collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(&blob);
        let jsonl = format!(
            "{{\"memoria_export\":1}}\n{{\"table\":\"memory_vectors\",\"row\":{{\"id\":\"imp_v1\",\"namespace\":\"agent/import\",\"vector\":\"{b64}\",\"updated_at\":\"2027-01-01 00:00:00\"}}}}\n{{\"table\":\"memory_vectors\",\"row\":{{\"id\":\"imp_bad\",\"namespace\":\"agent/import\",\"vector\":\"not-base64!!!\",\"updated_at\":\"2027-01-01 00:00:00\"}}}}\n"
        );
        let mut args = serde_json::Map::new();
        args.insert("namespace".into(), serde_json::Value::String("agent/import".into()));
        args.insert("jsonl".into(), serde_json::Value::String(jsonl));
        let out = dispatch(&state, "memory_import", &args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out).expect("import returns JSON");
        assert_eq!(v["status"], "ok", "import 响应: {out}");
        assert_eq!(v["indexed"], 1, "import 响应: {out}");
        assert_eq!(v["skipped_vectors"], 1, "import 响应: {out}");
        assert_eq!(v["index_skipped_existing"], 0, "import 响应: {out}");
        assert!(v["index_error"].is_null(), "import 响应: {out}");
        // 坏行不得把 status 改成 partial —— memoria_sync.py 依赖 status == "ok"
        assert_eq!(v["status"], "ok", "import 响应: {out}");
        assert!(
            v["errors"]
                .as_array()
                .map(|e| !e.is_empty())
                .unwrap_or(false),
            "坏向量行应计入 errors 而不让导入失败: {out}"
        );
        let hits = state.hnsw.search_with_ef(&vec, 1, 128).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "imp_v1");
        assert!(hits[0].1 < 1e-6, "导入向量距离应为 0: {hits:?}");
    }

    /// on_conflict=replace 命中已有 id 时，HNSW 按 id 去重保留旧向量；
    /// 响应须用 index_skipped_existing 暴露这一已知边界，status 仍为 ok。
    #[test]
    fn test_dispatch_memory_import_replace_reports_index_skipped_existing() {
        use base64::Engine as _;
        use memoria_core::vector::DIM;
        let state = build_test_state();
        let auth = AuthResult {
            agent_id: "tester".into(),
            allowed_ns: vec!["agent/import".into()],
            role: "admin".into(),
        };
        let mut v1 = vec![0.0f32; DIM];
        v1[0] = 1.0;
        let mut v2 = vec![0.0f32; DIM];
        v2[1] = 1.0;
        let b64 = |v: &[f32]| {
            let blob: Vec<u8> = v.iter().flat_map(|x| x.to_le_bytes()).collect();
            base64::engine::general_purpose::STANDARD.encode(&blob)
        };
        let line = |b: &str| {
            format!("{{\"table\":\"memory_vectors\",\"row\":{{\"id\":\"rep_v1\",\"namespace\":\"agent/import\",\"vector\":\"{b}\",\"updated_at\":\"2027-01-01 00:00:00\"}}}}")
        };
        let mut args = serde_json::Map::new();
        args.insert("namespace".into(), serde_json::Value::String("agent/import".into()));
        args.insert("jsonl".into(), serde_json::Value::String(format!("{{\"memoria_export\":1}}\n{}\n", line(&b64(&v1)))));
        let out1 = dispatch(&state, "memory_import", &args, &auth);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&out1).unwrap()["indexed"], 1);

        args.insert("on_conflict".into(), serde_json::Value::String("replace".into()));
        args.insert("jsonl".into(), serde_json::Value::String(format!("{{\"memoria_export\":1}}\n{}\n", line(&b64(&v2)))));
        let out2 = dispatch(&state, "memory_import", &args, &auth);
        let v: serde_json::Value = serde_json::from_str(&out2).expect("replace returns JSON");
        assert_eq!(v["status"], "ok", "import 响应: {out2}");
        assert_eq!(v["inserted"], 1, "import 响应: {out2}");
        assert_eq!(v["indexed"], 0, "import 响应: {out2}");
        assert_eq!(v["index_skipped_existing"], 1, "import 响应: {out2}");
        assert!(v["index_error"].is_null(), "import 响应: {out2}");
    }

    /// N1：成功 memory_health 输出不得含 "error" 子串，否则外层审计把 allowed 记成 0。
    #[test]
    fn test_dispatch_memory_health_has_no_error_key() {
        let state = build_test_state();
        let auth = AuthResult {
            agent_id: "admin".into(),
            allowed_ns: vec!["*".into()],
            role: "admin".into(),
        };
        let out = dispatch(&state, "memory_health", &serde_json::Map::new(), &auth);
        assert!(
            !out.contains(r#""error""#),
            "成功 memory_health 不得含 error 键（否则 allowed=0）: {out}"
        );
        assert_eq!(state.hnsw.audit_health()["status"], "not_run", "{out}");
    }

    /// N1：审计 Failed 状态时 /health 必须如实带 error 字段。
    #[tokio::test]
    async fn test_health_route_failed_audit_exposes_error() {
        let state = build_test_state();
        state.hnsw.audit_failed("probe boom");
        let body = health_check(axum::extract::State(state.clone())).await.0;
        assert_eq!(body["hnsw_audit"]["status"], "failed", "health: {body}");
        assert_eq!(body["hnsw_audit"]["error"], "probe boom", "health: {body}");
    }
}

