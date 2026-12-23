//! FTS5 keyword search signal (S1).
//! Searches memories_fts, messages_fts, and decisions_fts via jieba-rs tokenization.

use crate::storage::{SqlitePool, fts5};
use std::sync::OnceLock;

/// A single search result from any signal.
#[derive(Debug, Clone)]
pub struct SignalResult {
    pub memory_id: String,
    pub content: String,
    pub score: f64,
    pub source: String,
}

/// 关键词通道短块降权的阈值（字符数）；`None` = 关闭。
/// 开关 `MEMORIA_KW_SHORT_PENALTY`（未设 / 0 / false / off → 关，默认关），
/// 阈值 `MEMORIA_KW_SHORT_CHARS`（默认 200，非正数按默认）。
/// FTS5 的 bm25() 长度归一参数固定（b=0.75），章节目录这类只列小节标题的短块在关键词通道占优；
/// 打开后正文不足阈值的块，分数按「字符数 / 阈值」线性缩小（分数是负的，缩小即更靠后）。
fn short_penalty_chars() -> Option<u32> {
    static CFG: OnceLock<Option<u32>> = OnceLock::new();
    *CFG.get_or_init(|| {
        if !fts5::env_flag_on("MEMORIA_KW_SHORT_PENALTY") {
            return None;
        }
        Some(
            std::env::var("MEMORIA_KW_SHORT_CHARS")
                .ok()
                .and_then(|v| v.trim().parse::<u32>().ok())
                .filter(|n| *n > 0)
                .unwrap_or(200),
        )
    })
}

/// 短块降权：正文不足 `threshold` 字符时，分数乘以「字符数 / 阈值」；否则原样。
fn penalize_short(score: f64, char_count: i64, threshold: Option<u32>) -> f64 {
    match threshold {
        None => score,
        Some(t) => {
            let n = char_count.max(0) as f64;
            let t = t as f64;
            if n >= t {
                score
            } else {
                score * (n / t)
            }
        }
    }
}

/// Keyword signal: search all FTS5 tables and return ranked results.
pub fn keyword_search(
    pool: &SqlitePool,
    query: &str,
    namespace: &str,
    limit: u32,
) -> Result<Vec<SignalResult>, String> {
    keyword_search_with(pool, query, namespace, limit, short_penalty_chars())
}

/// 可注入短块降权阈值的实现（单测用：开关是进程级缓存，测试里切不了）。
pub(crate) fn keyword_search_with(
    pool: &SqlitePool,
    query: &str,
    namespace: &str,
    limit: u32,
    short: Option<u32>,
) -> Result<Vec<SignalResult>, String> {
    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;
    let tokens = fts5::tokenize_for_fts(query);

    let mut results = Vec::new();
    let mut seen_ids: std::collections::HashSet<String> = std::collections::HashSet::new();

    // LIKE 兜底（2026-08-01 召回率根因修复）：
    // 连续 CJK 文本在 FTS 里常被索引为单个整块 token，jieba 切词产生的词 token 无法
    // MATCH（如 '[pattern] 前端改版...' 整句是一个 token）。
    // 对中文查询 FTS 常返回空/泛化噪音，旧版（memoria 0.2.x）用 LIKE 子串兜底 recall=1.00。
    // 此处恢复并**前置**：LIKE 是精确子串匹配，其命中应优先于 FTS OR 泛化召回（RRF 按 rank
    // 加权，前置可确保目标进入高权重位置）。仅对纯英文/代码查询（无 CJK）跳过，避免噪音。
    // 注意：须在 tokens.is_empty() 早退之前执行——单 CJK 字查询（如「钱」）会被
    // tokenize_for_fts 的 all_cjk && len<2 过滤导致 tokens 为空，此时 LIKE 兜底是唯一通道。
    let has_cjk = query
        .chars()
        .any(|c| (0x4E00..=0x9FFF).contains(&(c as u32)));
    if has_cjk && !query.trim().is_empty() {
        let mut like_q = query.trim();
        // 去掉 [pattern] 前缀标记（非内容词）
        let stripped = like_q.strip_prefix("[pattern]").unwrap_or(like_q).trim();
        like_q = stripped;
        // 安全截断到 24 字符（char 边界，避免 UTF-8 字节切片 panic）
        let truncated: String = like_q.chars().take(24).collect();
        let like_q = truncated.as_str();
        // 转义顺序：先 \ 再 % _（ESCAPE 字符自身须优先转义）
        let escaped = like_q
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let like_pattern = format!("%{}%", escaped);
        let like_sql = "SELECT rowid, id, content FROM memories \
                        WHERE content LIKE ? ESCAPE '\\' AND namespace = ? \
                        ORDER BY rowid LIMIT ?";
        if let Ok(mut stmt) = conn.prepare(like_sql) {
            if let Ok(rows) =
                stmt.query_map(rusqlite::params![like_pattern, namespace, limit], |row| {
                    let content: String = row.get(2)?;
                    // score 必须为强负值：rrf.rs 对 keyword 通道取 mag = -score 作为
                    // BM25 幅度（FTS5 rank 本身为负）。若给正数（如 0.5）则 mag=-0.5，
                    // two_stage_rerank 的 kw_n 归一化后为负，反而惩罚精确命中的目标。
                    // -20 高于库内典型 FTS BM25 幅度（约 -16 左右），使 LIKE 精确命中
                    // 在 kw_n 归一化中接近满分（2026-08-01 召回率修复）。
                    let score = penalize_short(
                        -20.0,
                        content.chars().count() as i64,
                        short,
                    );
                    Ok(SignalResult {
                        memory_id: row.get::<_, String>(1)?,
                        content,
                        score,
                        source: "like_fallback".to_string(),
                    })
                })
            {
                for row in rows.flatten() {
                    if seen_ids.insert(row.memory_id.clone()) {
                        results.push(row);
                    }
                }
            }
        }
    }

    if tokens.is_empty() {
        return Ok(results);
    }

    // FTS5 主召回：jieba 切词 + 代码符号拆子 token（对齐索引拆存），OR 宽召回。
    // 实测：对「自然语言 + 代码符号」类 query，拆词后 ground truth 召回 rank 1~11（6/7 进 top-10）。
    let mem_sql = "
        SELECT m.rowid, m.id, m.content, f.rank, length(m.content)
        FROM memories_fts f
        JOIN memories m ON f.rowid = m.rowid
        WHERE memories_fts MATCH ? AND m.namespace = ?
        ORDER BY f.rank
        LIMIT ?";
    if let Ok(mut stmt) = conn.prepare(mem_sql) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![tokens, namespace, limit], |row| {
            let rank: f64 = row.get(3)?;
            let char_count: i64 = row.get(4)?;
            Ok(SignalResult {
                memory_id: row.get::<_, String>(1)?,
                content: row.get::<_, String>(2)?,
                score: penalize_short(rank, char_count, short),
                source: "fts5_keyword".to_string(),
            })
        }) {
            for row in rows.flatten() {
                if seen_ids.insert(row.memory_id.clone()) {
                    results.push(row);
                }
            }
        }
    }

    // 短块降权打开时按调整分重排（稳定排序：同分保持 LIKE 优先、FTS 按 rank 的原顺序）；
    // 关闭时保持原顺序不变。
    if short.is_some() {
        results.sort_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }

    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{create_pool, init_core_tables, init_schema};

    fn bootstrap(tag: &str) -> (tempfile::TempDir, SqlitePool) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join(format!("{tag}.db")).to_string_lossy().to_string();
        let pool = create_pool(&db_path, 2).expect("create_pool");
        init_schema(&pool).expect("init_schema");
        init_core_tables(&pool).expect("init_core_tables");
        (dir, pool)
    }

    /// 一短一长两条，都含「给水」；短块先插入（rowid 小），关闭降权时它排在前。
    fn seed(pool: &SqlitePool) -> (String, String) {
        let short = "给水 处理".to_string();
        let long = format!("给水 {}", "运行 规程 ".repeat(60).trim_end());
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content) VALUES('m-short', 'ns', ?1)",
            rusqlite::params![short],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content) VALUES('m-long', 'ns', ?1)",
            rusqlite::params![long],
        )
        .unwrap();
        (short, long)
    }

    fn ids(results: &[SignalResult]) -> Vec<&str> {
        results.iter().map(|r| r.memory_id.as_str()).collect()
    }

    #[test]
    fn penalty_off_keeps_legacy_order_and_scores() {
        let (_dir, pool) = bootstrap("kw_short_off");
        let (short, long) = seed(&pool);
        let rs = keyword_search_with(&pool, "给水", "ns", 10, None).expect("search");
        assert_eq!(ids(&rs), vec!["m-short", "m-long"]);
        assert!(rs.iter().all(|r| r.score == -20.0));
        assert_eq!(rs[0].content, short);
        assert_eq!(rs[1].content, long);
    }

    #[test]
    fn penalty_on_demotes_short_chunk_by_length() {
        let (_dir, pool) = bootstrap("kw_short_on");
        let (short, _) = seed(&pool);
        let rs = keyword_search_with(&pool, "给水", "ns", 10, Some(200)).expect("search");
        // 短块 5 字 → 系数 0.025 → -0.5；长块 ≥ 200 字 → 不变 -20，排到前面
        assert_eq!(ids(&rs), vec!["m-long", "m-short"]);
        assert_eq!(rs[0].score, -20.0);
        let expected = -20.0 * (short.chars().count() as f64) / 200.0;
        assert!((rs[1].score - expected).abs() < 1e-9, "got {}", rs[1].score);
        assert!(rs[1].score > rs[0].score, "短块调整后应更靠后");
    }

    #[test]
    fn penalty_boundary_and_zero_length() {
        assert_eq!(penalize_short(-20.0, 200, Some(200)), -20.0);
        assert_eq!(penalize_short(-20.0, 201, Some(200)), -20.0);
        assert!((penalize_short(-20.0, 100, Some(200)) + 10.0).abs() < 1e-9);
        assert_eq!(penalize_short(-20.0, 0, Some(200)), 0.0);
        assert_eq!(penalize_short(-7.5, 10, None), -7.5, "关闭时原样");
    }

    #[test]
    fn fts_hits_are_penalized_too() {
        let (_dir, pool) = bootstrap("kw_short_fts");
        // 查询不带 CJK → 不走 LIKE，只剩 FTS 通道；两条都含 token boiler
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content) VALUES('m-ft-short', 'ns', 'boiler feed')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content) VALUES('m-ft-long', 'ns', ?1)",
            rusqlite::params![format!("boiler {}", "feedwater pump ".repeat(40).trim_end())],
        )
        .unwrap();
        let off = keyword_search_with(&pool, "boiler", "ns", 10, None).expect("search off");
        assert_eq!(off[0].source, "fts5_keyword");
        assert_eq!(ids(&off), vec!["m-ft-short", "m-ft-long"], "关闭时按 bm25，短块在前");
        let on = keyword_search_with(&pool, "boiler", "ns", 10, Some(200)).expect("search on");
        assert_eq!(ids(&on), vec!["m-ft-long", "m-ft-short"], "打开后短块排后");
        assert!(on[1].score > on[0].score);
        assert!(on.iter().all(|r| r.source == "fts5_keyword"));
    }
}
