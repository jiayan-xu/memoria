//! Rust memory_remember implementation.
//! Phase 2.5: SQLite INSERT with SHA-256 dedup (compatible with Python side).
//! Phase P0: 近义重复检测 — HNSW cosine > 0.92 → 旧记忆标记 superseded_by（显式 supersedes_id 时跳过）。
//! Returns the memory ID (existing or new).

use crate::storage::SqlitePool;
use crate::tools::compress::distill;
use crate::vector::{HnswIndex, QueryCache, VectorEntry};
use rusqlite::Connection;
use sha2::{Digest, Sha256};

/// 近义去重开关 / 阈值 / top-k 均可通过环境变量覆盖（P1-3 可配）。
/// 默认：开近义、余弦阈值 0.92、HNSW 候选 top-k 10。
fn near_dup_enabled() -> bool {
    match std::env::var("MEMORIA_NEAR_DUP_ENABLED") {
        Ok(v) => !(v == "0" || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off")),
        Err(_) => true,
    }
}

fn near_dup_threshold() -> f32 {
    std::env::var("MEMORIA_NEAR_DUP_THRESHOLD")
        .ok()
        .and_then(|v| v.parse::<f32>().ok())
        .unwrap_or(0.92)
}

fn near_dup_topk() -> usize {
    std::env::var("MEMORIA_NEAR_DUP_TOPK")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(10)
}

/// Remember result with dedup info
#[derive(Debug, Default)]
pub struct RememberResult {
    pub id: String,
    pub action: String, // "created" | "updated_exact" | "superseded_near_dup" | "superseded_explicit"
    pub superseded_ids: Vec<String>,
    pub similarities: Vec<f32>,
}

/// §9.1（PR3 双时态补洞）：supersede 时计算旧行 valid_to（stamp_to）。
///
/// 统一更新路径：旧 tip 的失效点 = 新事实的生效起点（new_valid_from，即 DESIGN Profile
/// 「旧 valid_to = 新 valid_from」），而非墙钟 `now` —— 否则 `as_of=now` 仍会命中已被
/// 取代的旧事实（端点闭合导致旧 tip 在 `now` 时刻仍“有效”）。
/// 边界规则：
/// - 提供 new_valid_from（非空）→ 以它为候选边界；
/// - 旧 valid_to 已存在且早于候选边界（旧事实本就更早结束）→ 保留旧值，不回拨/不扩展；
/// - 否则 → stamp 为候选边界（new_valid_from 或 `now` 兜底）。
/// 语义：旧事实在「新事实开始生效」那一刻停止为真，且绝不把旧事实有效期拉长或回拨。
pub fn compute_stamp_to_boundary(
    old_valid_to: Option<&str>,
    now: &str,
    new_valid_from: Option<&str>,
) -> String {
    let boundary = match new_valid_from {
        Some(b) if !b.is_empty() => b,
        _ => now,
    };
    match old_valid_to {
        Some(ovt) if !ovt.is_empty() && ovt < boundary => ovt.to_string(),
        _ => boundary.to_string(),
    }
}

/// 归一记忆边 relation（snake_case）；显式 supersede 默认 updates。
fn normalize_memory_relation(raw: Option<&str>) -> Result<&'static str, String> {
    let s = raw.unwrap_or("updates").trim().to_ascii_lowercase();
    match s.as_str() {
        "updates" | "update" => Ok("updates"),
        "extends" | "extend" => Ok("extends"),
        "derives" | "derive" => Ok("derives"),
        "same_entity" => Ok("same_entity"),
        "chronological" => Ok("chronological"),
        "semantic_related" => Ok("semantic_related"),
        other => Err(format!(
            "400: invalid relation '{}'; allowed: updates|extends|derives|same_entity|chronological|semantic_related",
            other
        )),
    }
}

/// 校验 supersedes_id 目标：存在 / 同 ns / tip / 非自指。
fn validate_supersede_target(
    conn: &Connection,
    target_id: &str,
    namespace: &str,
    new_id: &str,
) -> Result<(), String> {
    if target_id == new_id {
        return Err("409: self-referencing supersede".to_string());
    }
    let target: Option<(String, Option<String>)> = conn
        .query_row(
            "SELECT namespace, superseded_by FROM memories WHERE id = ?",
            rusqlite::params![target_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    match target {
        None => Err(format!("404: supersede target not found: {}", target_id)),
        Some((t_ns, t_sup)) => {
            if t_ns != namespace {
                return Err(format!(
                    "403: supersede cross-namespace: {} not in {}",
                    target_id, namespace
                ));
            }
            if t_sup.is_some() {
                return Err(format!(
                    "409: supersede target not tip (already superseded): {}",
                    target_id
                ));
            }
            Ok(())
        }
    }
}

/// 事务内 stamp 旧 tip：superseded_by + tier=cold + §9.1 valid_to，并写记忆边。
/// `new_valid_from`：新事实的生效起点；旧 tip 的 valid_to 据此边界关闭（PR3 双时态补洞）。
fn apply_supersede_in_tx(
    conn: &Connection,
    new_id: &str,
    target_id: &str,
    namespace: &str,
    now: &str,
    relation_type: &str,
    evidence: &str,
    new_valid_from: Option<&str>,
) -> Result<(), String> {
    let old_vt: Option<String> = conn
        .query_row(
            "SELECT valid_to FROM memories WHERE id = ?",
            rusqlite::params![target_id],
            |r| r.get(0),
        )
        .unwrap_or(None);
    let stamp_to = compute_stamp_to_boundary(old_vt.as_deref(), now, new_valid_from);
    conn.execute(
        "UPDATE memories SET superseded_by = ?, tier = 'cold', valid_to = ? WHERE id = ?",
        rusqlite::params![new_id, stamp_to, target_id],
    )
    .map_err(|e| format!("supersede update: {}", e))?;
    conn.execute(
        "INSERT INTO memory_relations (namespace, source_id, target_id, relation_type, weight, evidence)
         VALUES (?, ?, ?, ?, 1.0, ?)",
        rusqlite::params![namespace, target_id, new_id, relation_type, evidence],
    )
    .map_err(|e| format!("supersede relation insert ({}): {}", relation_type, e))?;
    Ok(())
}

/// Remember a durable memory with SHA-256 dedup (compatible with Python).
/// 原始接口 — 不做近义检测，向后兼容。
pub fn remember(
    pool: &SqlitePool,
    content: &str,
    category: &str,
    importance: i64,
    source: &str,
    namespace: &str,
    tags: &str,
    valid_from: Option<&str>,
    valid_to: Option<&str>,
) -> Result<String, String> {
    let result = remember_with_dedup(
        pool, content, category, importance, source, namespace, tags, None, None, valid_from,
        valid_to, None, None, None, None, None, None,
    )?;
    Ok(result.id)
}

/// **Deprecated (O2)**：不再作为 P0 写入主路径。保留函数以免外部调用方编译断裂；
/// 调用方应改用 tags `occurred:YYYY-MM-DD`。本函数仍写旧列（只读兼容遗留数据），
/// 但 MCP `memory_remember` 已不再调用。
pub fn set_event_time(pool: &SqlitePool, memory_id: &str, event_time: &str) -> Result<(), String> {
    eprintln!(
        "[Memoria] WARN: set_event_time deprecated (O2); prefer tags occurred:YYYY-MM-DD (id={})",
        memory_id
    );
    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;
    let _ = conn.execute(
        "UPDATE memories SET event_time = ? WHERE id = ?",
        rusqlite::params![event_time, memory_id],
    );
    Ok(())
}

/// 三路统一的向量持久化+索引 helper（此前复制粘贴的 if/else-if 链让失败语义
/// 漂移，抽单点防未来只改一路）：put 失败短路 add（防 memory-only 向量）；
/// add 失败记录并注明重启 rebuild 自愈。
/// #R69 documentation/medium（自相矛盾注释重写）：本函数返回 `bool`（put 是否
/// 成功）——调用方据此门控 semantic_related 边（#R67/#R68 契约：**以持久向量
/// 存在为准**，put 成功即建边，add 失败由重启 rebuild 对齐；此前注释残留
/// "返回 ()"与 "返回 put+add 是否都成功" 均不准确）。created 路径用返回值
/// 跳过 edge_refresh 的冗余存在性探测（刚 put 过必存在，见 #R69 perf/medium）。
/// P0-1（2026-10-13）：`pub(crate)` —— 文档 ingestion（document.rs）事后嵌复用
/// 本 helper（manifest + 每块 remember 返回 id 后嵌 body → put + add），
/// 与 MCP 写入侧共享同一失败语义（put 失败短路 add、失败可见）。
pub(crate) fn persist_and_index(
    pool: &SqlitePool,
    hnsw: &HnswIndex,
    id: &str,
    ns: &str,
    qv: &[f32],
) -> bool {
    let put_ok = match crate::vector::persist::put_stored_vector(pool, id, ns, qv) {
        Ok(()) => true,
        Err(e) => {
            eprintln!("[remember] put_stored_vector failed for {id}: {e}");
            false
        }
    };
    if put_ok
        && let Err(e) = hnsw.add(&[VectorEntry {
            id: id.to_string(),
            vector: qv.to_vec(),
        }])
    {
        // put 成功 add 失败：向量已持久化但内存索引缺失；外层
        // stored_vector_exists 守卫会让后续 remember 跳过 add（发散到重启，
        // #R65：长期运行服务可能持续缺失——重启 rebuild 对齐权威表自愈）。
        eprintln!("[remember] hnsw add failed for {id}: {e} (index rebuild at next start reconciles)");
    }
    put_ok
}

/// #R66：semantic_related 边的**幂等刷新**——is_none 守卫之外统一调用（已存在
/// 向量的记忆也应重算邻接，删除旧出边 + 按当前 HNSW 邻域重算）；失败可见。
/// #R67/#R68 门控契约：**以持久向量存在为准**——put 失败（无持久向量）跳过建边
/// （防 dangling edges）；put 成功但 add 失败（向量持久、内存索引缺失）仍建边
/// （add 失败由下次启动 rebuild 对齐；此时边基于持久向量邻域，重启后一致）。
fn edge_refresh(
    pool: &SqlitePool,
    hnsw: &HnswIndex,
    id: &str,
    ns: &str,
    qv: &[f32],
) {
    // #R69 performance/low：轻量存在性探测（SELECT 1 + length，不解码全向量）
    // ——此前 get_stored_vector 拉 BLOB + 解码成 DIM 长 Vec<f32> 只为判存在；
    // 此路径在 near_dup_enabled 且存在候选向量时每 remember_with_dedup 都执行。
    // #R69 bug/medium：**Result 三态**——Ok(false)（无行/损坏行）跳过建边并
    // 指明原因；Err（pool/DB 瞬态故障，内部已节流 WARN）同样跳过建边但**不
    // 误诊为"put/add 失败"**——错误消息区分，运维可归因（此前 bool 折叠后
    // 一律打印 "no persisted vector (put/add failed earlier)"，静默丢边）。
    match crate::vector::persist::stored_vector_exists(pool, id) {
        Ok(true) => {}
        Ok(false) => {
            eprintln!(
                "[remember] edge_refresh skipped for {id}: no persisted vector (put/add failed earlier or corrupt row)"
            );
            return;
        }
        Err(e) => {
            eprintln!("[remember] edge_refresh skipped for {id}: existence probe unavailable ({e}); edges may lag until next remember");
            return;
        }
    }
    if let Err(e) = crate::search::semantic_edges::upsert_semantic_edges_for(pool, hnsw, id, ns, qv)
    {
        eprintln!("[remember] upsert_semantic_edges failed for {id}: {e}");
    }
}

/// 带近义重复检测的 remember
///
/// `supersedes_id`：显式取代目标；与 INSERT 同事务，失败 ROLLBACK。
/// `relation`：记忆边类型，默认 `updates`（P1 枚举）。
pub fn remember_with_dedup(
    pool: &SqlitePool,
    content: &str,
    category: &str,
    importance: i64,
    source: &str,
    namespace: &str,
    tags: &str,
    hnsw: Option<&HnswIndex>,
    query_cache: Option<&QueryCache>,
    valid_from: Option<&str>,
    valid_to: Option<&str>,
    supersedes_id: Option<&str>,
    relation: Option<&str>,
    actor: Option<&str>,
    memory_type: Option<&str>,
    parent_id: Option<&str>,
    raw_ref: Option<&str>,
) -> Result<RememberResult, String> {
    remember_with_dedup_ex(
        pool,
        content,
        category,
        importance,
        source,
        namespace,
        tags,
        hnsw,
        query_cache,
        valid_from,
        valid_to,
        supersedes_id,
        relation,
        actor,
        memory_type,
        parent_id,
        raw_ref,
        WriteExtras::default(),
    )
}

/// WeKnora 吸收 P1 新增写入参数（收结构体避免 18+ 位置参数继续膨胀；
/// 既有调用方经 [`remember_with_dedup`] 走默认值，行为不变）。
#[derive(Default)]
pub struct WriteExtras<'a> {
    /// 主题身份键（自然语言，如「生产数据库」）。**显式提供才参与收敛**：
    /// 归一（词序无关 token 集合）后同 ns 同 key 的旧 tip 在本事务内自动
    /// supersede。与 cosine 近重复互补：key 抓「同主题不同值」，向量抓
    /// 「同句不同措辞」。
    pub topic_key: Option<&'a str>,
    /// `Some(false)` → 写入为 pending（默认召回不可见，待 memory_confirm）；
    /// 其余值 → active。`memory_reject` 置 rejected（软删除）。
    pub confirm: Option<bool>,
}

pub fn remember_with_dedup_ex(
    pool: &SqlitePool,
    content: &str,
    category: &str,
    importance: i64,
    source: &str,
    namespace: &str,
    tags: &str,
    hnsw: Option<&HnswIndex>,
    query_cache: Option<&QueryCache>,
    valid_from: Option<&str>,
    valid_to: Option<&str>,
    supersedes_id: Option<&str>,
    relation: Option<&str>,
    actor: Option<&str>,
    memory_type: Option<&str>,
    parent_id: Option<&str>,
    raw_ref: Option<&str>,
    extras: WriteExtras<'_>,
) -> Result<RememberResult, String> {
    let relation_type = normalize_memory_relation(relation)?;

    // Phase A P0-1（WeKnora 吸收）：写路径第一道脱敏。记忆会被每轮召回重发到
    // 模型，凭据落库即持续外发。在 content_hash 之前执行——同一密文两次写入
    // 仍落同一 id，去重语义不因脱敏漂移。memory_type=document 的文档分块不经
    // 此门：文档是用户自有文件（raw_ref 旁路保真原件），按需召回而非每轮注入，
    // 且 40+ 高熵规则会搅碎正常技术文档（代码块/长哈希），召回质量损失大于收益。
    let redacted_content: std::borrow::Cow<'_, str> =
        if crate::tools::redact::redact_enabled() && memory_type != Some("document") {
            let (redacted, changed) = crate::tools::redact::redact_sensitive(content);
            if changed {
                eprintln!(
                    "[remember] sensitive content redacted on write (ns={namespace}, type={})",
                    memory_type.unwrap_or("memory")
                );
                // 仅对「真的被剥过」的内容做占位符拒绝——短记忆本身合法
                //（near_dup 等测试用「句子A」三级内容），不能因长度误杀。
                if crate::tools::redact::is_mostly_redacted(&redacted) {
                    return Err(
                        "400: content_redacted_to_placeholder: 内容几乎全部命中敏感信息规则，\
                         拒绝写入占位符记忆（可拆分非敏感部分重试）"
                            .to_string(),
                    );
                }
            }
            std::borrow::Cow::Owned(redacted)
        } else {
            std::borrow::Cow::Borrowed(content)
        };
    let content: &str = &redacted_content;

    // P1-a：显式 topic_key 归一后参与主题收敛；未提供/空白 → 不参与（默认行为不变）。
    let topic_key_norm: Option<String> = extras
        .topic_key
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| crate::tools::cn_topic::normalize_memory_key(k, content));
    // P1-b：确认状态。默认 active；显式 confirm=false → pending（默认召回不可见）。
    let confirm_status_val = if extras.confirm == Some(false) {
        "pending"
    } else {
        "active"
    };

    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;

    // SHA-256 hash matching Python's hashlib.sha256(content.encode()).hexdigest()[:16]
    let mut hasher = Sha256::new();
    hasher.update(content.as_bytes());
    let content_hash = format!("{:x}", hasher.finalize())[..16].to_string();
    let mem_id = content_hash.clone();

    let candidate_vector: Option<Vec<f32>> = if let (Some(qc), Some(_h)) = (query_cache, hnsw) {
        qc.get(content)
            .or_else(|| crate::vector::persist::get_stored_vector(pool, &mem_id))
    } else {
        None
    };

    let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let tags_safe = if tags.is_empty() || tags == "[]" {
        "[]".to_string()
    } else {
        tags.to_string()
    };
    // P2.2c：写入前把确定性 text_signals 落到 tags（O2：occurred 仍走 tags，不写 event_time 列）
    let occurred_for_signals = crate::tools::ledger::parse_occurred_tag(&tags_safe);
    let tags_safe = crate::search::text_signals::merge_signal_tags(
        &tags_safe,
        content,
        occurred_for_signals.as_deref(),
    );

    // Check if already exists (exact duplicate)
    let existing: Result<String, _> = conn.query_row(
        "SELECT id FROM memories WHERE id = ?",
        rusqlite::params![mem_id],
        |row| row.get(0),
    );

    if let Ok(_existing_id) = existing {
        // 精确重复：仍须处理 supersedes_id，禁止静默跳过
        if let Some(target_id) = supersedes_id {
            validate_supersede_target(&conn, target_id, namespace, &mem_id)?;
            let tx = conn
                .unchecked_transaction()
                .map_err(|e| format!("begin tx: {}", e))?;
            tx.execute(
                "UPDATE memories SET importance = MAX(importance, ?), confidence = MAX(confidence, 0.8),
                 recall_count = recall_count + 1, last_recalled = ? WHERE id = ?",
                rusqlite::params![importance, now, mem_id],
            )
            .map_err(|e| format!("update: {}", e))?;
            if tags_safe != "[]" {
                let _ = tx.execute(
                    "UPDATE memories SET tags = ? WHERE id = ? AND (tags = '[]' OR tags = '')",
                    rusqlite::params![tags_safe, mem_id],
                );
            }
            apply_supersede_in_tx(
                &tx,
                &mem_id,
                target_id,
                namespace,
                &now,
                relation_type,
                "explicit_supersede_exact",
                valid_from,
            )?;
            tx.commit().map_err(|e| format!("commit: {}", e))?;

            if near_dup_enabled() {
                if let (Some(hnsw_idx), Some(qv)) = (hnsw, &candidate_vector) {
                    // #R69 performance/medium：**统一轻量存在探测**——此前 guard 用
                    // get_stored_vector（拉全 BLOB + 解码 DIM 长 Vec<f32> 只为判
                    // 存在），与 edge_refresh 的 stored_vector_exists 是两个不同
                    // 谓词：corrupt/partial 行（长度≠DIM）在 get_stored_vector 下
                    // 返回 None（触发重新 persist），在 stored_vector_exists 下
                    // 返回 true（跳过）——同一"持久向量是否存在"的决策随探测点
                    // 分歧。统一为 stored_vector_exists（#R69 bug/medium：DIM 感知
                    // 后 corrupt 行返回 Ok(false)，写路径重新 persist 治愈——恢复
                    // R41 谓词统一时丢失的自愈行为；损坏行对 HNSW rebuild 的
                    // skipped_dim 防御永久跳过、却仍被 edge_refresh 建边 → 图与
                    // 索引分歧，正是旧 get_stored_vector 语义已消除的问题）。
                    // Err（DB 瞬态故障）跳过 persist——故障期不做写操作，下次
                    // remember 重试；错误已由探测内部节流 WARN 可见。
                    match crate::vector::persist::stored_vector_exists(pool, &mem_id) {
                        Ok(false) => {
                            // #R63 maintainability/medium：**与 updated 路径同款失败
                            // 处理**——put 失败短路 add（瞬态 BUSY 留 memory-only 向量、
                        // 重启后消失）；失败可见（低频异常直接 eprintln）。
                        // #R65：共享 helper（put 失败短路 add）。
                        persist_and_index(pool, hnsw_idx, &mem_id, namespace, qv);
                        }
                        // Ok(true)：已存在有效向量，无需重复 persist。
                        // Err：DB 瞬态故障——跳过 persist（故障期不做写操作，
                        // 下次 remember 重试；探测内部已节流 WARN）。
                        Ok(true) | Err(_) => {}
                    }
                    // #R66 bug/medium：edge 刷新在 is_none 守卫**之外**——已存在
                    // 向量的记忆也需重算邻接（幂等维护）；移入 helper 且只在
                    // is_none 内调用会让存量记忆的边永不刷新。
                    edge_refresh(pool, hnsw_idx, &mem_id, namespace, qv);
                }
            }

            return Ok(RememberResult {
                id: mem_id,
                action: "superseded_explicit".to_string(),
                superseded_ids: vec![target_id.to_string()],
                similarities: vec![],
            });
        }

        // 无 supersedes_id：常规精确去重 boost
        conn.execute(
            "UPDATE memories SET importance = MAX(importance, ?), confidence = MAX(confidence, 0.8),
             recall_count = recall_count + 1, last_recalled = ?, confirm_status = ? WHERE id = ?",
            rusqlite::params![importance, now, confirm_status_val, mem_id],
        )
        .map_err(|e| format!("update: {}", e))?;
        if tags_safe != "[]" {
            let _ = conn.execute(
                "UPDATE memories SET tags = ? WHERE id = ? AND (tags = '[]' OR tags = '')",
                rusqlite::params![tags_safe, mem_id],
            );
        }
        if near_dup_enabled() {
            if let (Some(hnsw_idx), Some(qv)) = (hnsw, &candidate_vector) {
                // #R69 performance/medium：统一轻量存在探测（同 superseded 路，
                // 见上——单一谓词 + 热路径免全量解码）。
                match crate::vector::persist::stored_vector_exists(pool, &mem_id) {
                    Ok(false) => {
                        // #R61 maintainability/medium：**失败可见**（put 失败短路 add，
                        // 见 persist_and_index doc）；#R65：共享 helper。
                        // Ok(false) 含 corrupt/partial 行（DIM 感知）——写路径
                        // 重新 persist 治愈（#R69 bug/medium，同 superseded 路）。
                        persist_and_index(pool, hnsw_idx, &mem_id, namespace, qv);
                    }
                    Ok(true) | Err(_) => {}
                }
                // #R66：edge 刷新在 is_none 之外（幂等维护，同 superseded 路）。
                edge_refresh(pool, hnsw_idx, &mem_id, namespace, qv);
            }
        }

        return Ok(RememberResult {
            id: mem_id,
            action: "updated_exact".to_string(),
            ..Default::default()
        });
    }

    // ── 新写入：显式 supersede 时先校验再开事务，失败不留脏 tip ──
    if let Some(target_id) = supersedes_id {
        validate_supersede_target(&conn, target_id, namespace, &mem_id)?;
    }

    let valid_from_val = valid_from.unwrap_or(&now);
    let valid_to_val = valid_to;

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("begin tx: {}", e))?;

    let (content_to_store, raw_ref_to_store) = match raw_ref {
        Some(r) => (content.to_string(), Some(r.to_string())),
        None => distill(content),
    };
    tx.execute(
        "INSERT INTO memories (id, namespace, source, content, category, confidence,
         recall_count, created_at, tier, importance, decay_factor, tags, valid_from, valid_to,
         actor, memory_type, parent_id, raw_ref, topic_key, confirm_status)
         VALUES (?, ?, ?, ?, ?, 0.8, 0, ?, 'hot', ?, 1.0, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        rusqlite::params![
            mem_id,
            namespace,
            source,
            content_to_store,
            category,
            now,
            importance,
            tags_safe,
            valid_from_val,
            valid_to_val,
            actor,
            memory_type,
            parent_id,
            raw_ref_to_store,
            topic_key_norm,
            confirm_status_val
        ],
    )
    .map_err(|e| format!("insert: {}", e))?;

    let mut superseded_ids = Vec::new();
    let mut similarities = Vec::new();
    let mut explicit_superseded = false;
    let mut topic_superseded = false;

    // 近义重复检测（同事务内 stamp，边写 updates）
    // 2026-12-29 生产实证：调用方显式指定 supersedes_id 时若仍跑近重复自动取代，
    // 与新记忆高相似但未被指定的其他现行记录会被连带标成 superseded_by（evidence=near_dup_detection）。
    // 显式取代语义应按调用方指定目标精确应用，故整段跳过近重复检测。
    if near_dup_enabled() && supersedes_id.is_none() {
        if let (Some(hnsw_idx), Some(_qc)) = (hnsw, query_cache) {
            let query_vector: Option<Vec<f32>> = candidate_vector.clone();
            if let Some(qv) = query_vector {
                let threshold = near_dup_threshold();
                let topk = near_dup_topk();
                if let Ok(results) = hnsw_idx.search(&qv, topk) {
                    for (candidate_id, distance) in &results {
                        if *candidate_id == mem_id {
                            continue;
                        }
                        let similarity = 1.0 - distance;
                        if similarity > threshold {
                            let valid: Option<(String, Option<String>)> = tx
                                .query_row(
                                    "SELECT id, superseded_by FROM memories WHERE id = ? AND namespace = ?",
                                    rusqlite::params![candidate_id, namespace],
                                    |row| Ok((row.get(0)?, row.get(1)?)),
                                )
                                .ok();
                            if let Some((cid, existing_superseded)) = valid {
                                if existing_superseded.is_none() {
                                    // 若显式 supersedes_id 已指向同一 id，跳过以免重复边
                                    if supersedes_id == Some(cid.as_str()) {
                                        continue;
                                    }
                                    let old_vt: Option<String> = tx
                                        .query_row(
                                            "SELECT valid_to FROM memories WHERE id = ?",
                                            rusqlite::params![cid],
                                            |r| r.get(0),
                                        )
                                        .unwrap_or(None);
                                    let stamp_to = compute_stamp_to_boundary(
                                        old_vt.as_deref(),
                                        &now,
                                        Some(valid_from_val),
                                    );
                                    tx.execute(
                                        "UPDATE memories SET superseded_by = ?, tier = 'cold', valid_to = ?
                                         WHERE id = ?",
                                        rusqlite::params![mem_id, stamp_to, cid],
                                    )
                                    .map_err(|e| format!("near_dup supersede: {}", e))?;
                                    let weight = (similarity * 100.0).round() / 100.0;
                                    tx.execute(
                                        "INSERT INTO memory_relations (namespace, source_id, target_id, relation_type, weight, evidence)
                                         VALUES (?, ?, ?, 'updates', ?, 'near_dup_detection')",
                                        rusqlite::params![namespace, cid, mem_id, weight],
                                    )
                                    .map_err(|e| format!("near_dup relation insert: {}", e))?;
                                    superseded_ids.push(cid);
                                    similarities.push(similarity);
                                }
                            }
                        } else {
                            break;
                        }
                    }
                }
            }
        }
    }

    // 显式 supersedes_id（同事务）
    if let Some(target_id) = supersedes_id {
        // 并发：事务内再验 tip（可能刚被他人取代）
        validate_supersede_target(&tx, target_id, namespace, &mem_id)?;
        apply_supersede_in_tx(
            &tx,
            &mem_id,
            target_id,
            namespace,
            &now,
            relation_type,
            "explicit_supersede",
            Some(valid_from_val),
        )?;
        superseded_ids.push(target_id.to_string());
        explicit_superseded = true;
    }

    // P1-a（WeKnora §3.5 吸收）：NormalizedKey 主题收敛——同 ns 同 key 的旧 tip
    // 在本事务内自动 supersede，读路径零模型调用。仅显式传 topic_key 时生效；
    // 与上方 cosine 近重复互补（key 抓「同主题不同值」，向量抓「同句异措辞」）。
    if let Some(nk) = &topic_key_norm {
        let tips: Vec<String> = {
            let mut stmt = tx
                .prepare(
                    "SELECT id FROM memories
                     WHERE namespace = ?1 AND topic_key = ?2 AND superseded_by IS NULL
                       AND id != ?3",
                )
                .map_err(|e| format!("topic tips prepare: {}", e))?;
            stmt.query_map(rusqlite::params![namespace, nk, mem_id], |r| r.get(0))
                .map(|rows| rows.flatten().collect())
                .unwrap_or_default()
        };
        for cid in tips {
            if supersedes_id == Some(cid.as_str()) {
                continue; // 显式 supersede 已覆盖同一目标，防重复边
            }
            apply_supersede_in_tx(
                &tx,
                &mem_id,
                &cid,
                namespace,
                &now,
                "updates",
                "topic_key_normalized",
                Some(valid_from_val),
            )?;
            superseded_ids.push(cid);
            topic_superseded = true;
        }
    }

    tx.commit().map_err(|e| format!("commit: {}", e))?;

    // 向量持久化在事务外（非 tip 权威）；失败不回滚记忆写入
    // #R64 maintainability/medium：创建路径与 exact/superseded 路径同款失败处理
    // （put 失败短路 add；edge upsert 仅 put 成功时跑——无向量的记忆不该有
    // 图边，且失败可见）。
    if near_dup_enabled() {
        if let (Some(hnsw_idx), Some(qv)) = (hnsw, candidate_vector.as_ref()) {
            // #R65：共享 helper（put 失败短路 add）。
            // #R69 performance/medium：**created 路径跳过冗余探测**——
            // persist_and_index 刚 put 过（created 无存量向量、同线程无其他
            // 写者），edge_refresh 的 stored_vector_exists 探测必真——直接用
            // 返回值门控建边，省一次 SELECT 1；put 失败（false）与 edge_refresh
            // 探测失败同语义（无持久向量不建边）。失败仍可见（eprintln）。
            if persist_and_index(pool, hnsw_idx, &mem_id, namespace, qv) {
                if let Err(e) = crate::search::semantic_edges::upsert_semantic_edges_for(
                    pool,
                    hnsw_idx,
                    &mem_id,
                    namespace,
                    qv,
                ) {
                    eprintln!("[remember] upsert_semantic_edges failed for {mem_id}: {e}");
                }
            }
        }
    }

    let action = if superseded_ids.is_empty() {
        "created".to_string()
    } else if explicit_superseded {
        "superseded_explicit".to_string()
    } else if topic_superseded {
        "superseded_topic_key".to_string()
    } else {
        "superseded_near_dup".to_string()
    };

    Ok(RememberResult {
        id: mem_id,
        action,
        superseded_ids,
        similarities,
    })
}

/// 查询被 superseded 的记忆链
pub fn get_supersession_chain(
    pool: &SqlitePool,
    memory_id: &str,
) -> Result<Vec<serde_json::Value>, String> {
    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;
    let mut stmt = conn
        .prepare(
            "SELECT id, content, category, tier, superseded_by, created_at
             FROM memories WHERE superseded_by = ? ORDER BY created_at DESC",
        )
        .map_err(|e| format!("prepare: {}", e))?;

    let rows: Vec<serde_json::Value> = stmt
        .query_map(rusqlite::params![memory_id], |row| {
            Ok(serde_json::json!({
                "id": row.get::<_, String>(0)?,
                "content": row.get::<_, String>(1)?,
                "category": row.get::<_, String>(2)?,
                "tier": row.get::<_, String>(3)?,
                "superseded_by": row.get::<_, Option<String>>(4)?,
                "created_at": row.get::<_, String>(5)?,
            }))
        })
        .map_err(|e| format!("query: {}", e))?
        .flatten()
        .collect();

    Ok(rows)
}

/// 手动合并两条近义记忆（管理员操作）
pub fn merge_memories(pool: &SqlitePool, keep_id: &str, merge_id: &str) -> Result<(), String> {
    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;
    let now = chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();

    let tx = conn
        .unchecked_transaction()
        .map_err(|e| format!("begin tx: {}", e))?;

    let old_vt: Option<String> = tx
        .query_row(
            "SELECT valid_to FROM memories WHERE id = ?",
            rusqlite::params![merge_id],
            |r| r.get(0),
        )
        .unwrap_or(None);
    // 保留事实（keep_id）的生效起点作为被合并事实的失效边界：合并即「旧事实在 keep 生效时失效」。
    let keep_vf: Option<String> = tx
        .query_row(
            "SELECT valid_from FROM memories WHERE id = ?",
            rusqlite::params![keep_id],
            |r| r.get(0),
        )
        .unwrap_or(None);
    let stamp_to = compute_stamp_to_boundary(old_vt.as_deref(), &now, keep_vf.as_deref());

    tx.execute(
        "UPDATE memories SET superseded_by = ?, tier = 'cold', valid_to = ? WHERE id = ?",
        rusqlite::params![keep_id, stamp_to, merge_id],
    )
    .map_err(|e| format!("update: {}", e))?;

    let recall: i64 = tx
        .query_row(
            "SELECT recall_count FROM memories WHERE id = ?",
            rusqlite::params![merge_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    if recall > 0 {
        tx.execute(
            "UPDATE memories SET recall_count = recall_count + ? WHERE id = ?",
            rusqlite::params![recall, keep_id],
        )
        .map_err(|e| format!("recall merge: {}", e))?;
    }

    let ns: String = tx
        .query_row(
            "SELECT namespace FROM memories WHERE id = ?",
            rusqlite::params![keep_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "default".to_string());

    tx.execute(
        "INSERT INTO memory_relations (namespace, source_id, target_id, relation_type, weight, evidence)
         VALUES (?, ?, ?, 'updates', 1.0, 'manual_merge')",
        rusqlite::params![ns, merge_id, keep_id],
    )
    .map_err(|e| format!("merge relation insert: {}", e))?;

    tx.commit().map_err(|e| format!("commit: {}", e))?;
    Ok(())
}
