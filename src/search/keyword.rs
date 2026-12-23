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
/// 阈值 `MEMORIA_KW_SHORT_CHARS`（默认 240，非正数按默认；章节目录块实测 139–201 字，
/// 240 是把目录块清出第 1 位的最小档位——彩排 160 → 5 条、200 → 1 条、240 → 0 条）。
/// FTS5 的 bm25() 长度归一参数固定（b=0.75），章节目录这类只列小节标题的短块在关键词通道占优；
/// 打开后正文长度在「阈值一半」到「阈值」之间的块，分数按「字符数 / 阈值」线性缩小（分数是负的，
/// 缩小即更靠后）；不足阈值一半的块按笔记对待、不降权（见 `penalize_short`）。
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
                .unwrap_or(240),
        )
    })
}

/// 短块降权：正文长度在「阈值一半」到「阈值」之间时，分数乘以「字符数 / 阈值」；达到阈值、或不足一半，原样。
///
/// 不足一半的块按笔记对待、不降权。个人记忆区里几十字的一条短笔记往往是最准的命中，按长度线性压到
/// 接近 0 会把它埋掉（彩排实测：一条 42 字的笔记原始 bm25 排第 1，降权后排到第 171）；而要压的目录
/// 指针块（只列小节标题的索引块）实测 113–387 字、中位 171，落在被降权的区间里。
/// 空正文例外：没有可读内容的命中乘以 0（与降权前的行为一致）。
fn penalize_short(score: f64, char_count: i64, threshold: Option<u32>) -> f64 {
    match threshold {
        None => score,
        Some(t) => {
            let n = char_count.max(0);
            let t = t as i64;
            if n == 0 {
                score * 0.0
            } else if n.saturating_mul(2) < t || n >= t {
                score
            } else {
                score * (n as f64 / t as f64)
            }
        }
    }
}

/// LIKE 精确命中的幅度（取负即 score）。索引切词打开后 BM25 的量级整体抬高（本库实测
/// 24–38，原文索引时约 16–20），固定 -20 会被泛化召回的 FTS 命中压过——查询整句能在正文里
/// 原样找到是最强证据，应排在关键词通道最前。切词打开时取「本批 FTS 最高幅度 + 1」（不低于 20），
/// 使精确命中在 kw_n 归一化里仍是满分；切词关闭时保持原值 -20，行为与 0.4.x 一致。
fn like_magnitude(fts_top: f64, segmented: bool) -> f64 {
    if segmented {
        (fts_top + 1.0).max(20.0)
    } else {
        20.0
    }
}

/// Keyword signal: search all FTS5 tables and return ranked results.
pub fn keyword_search(
    pool: &SqlitePool,
    query: &str,
    namespace: &str,
    limit: u32,
) -> Result<Vec<SignalResult>, String> {
    keyword_search_with(
        pool,
        query,
        namespace,
        limit,
        short_penalty_chars(),
        fts5::fts_tokenize_enabled(),
    )
}

/// 可注入短块降权阈值与「索引是否切词」的实现（单测用：两者都是进程级缓存，测试里切不了）。
/// 返回顺序恒为 LIKE 精确命中在前（按 rowid），FTS 命中在后；短块降权只作用于 FTS 命中
/// （精确子串匹配不因块短而减分），打开时 FTS 命中按调整分重排，关闭时保持 rank 原顺序。
pub(crate) fn keyword_search_with(
    pool: &SqlitePool,
    query: &str,
    namespace: &str,
    limit: u32,
    short: Option<u32>,
    segmented: bool,
) -> Result<Vec<SignalResult>, String> {
    let conn = pool.get().map_err(|e| format!("pool: {}", e))?;
    let tokens = fts5::tokenize_for_fts(query);

    let mut results = Vec::new();
    let mut like_rows: Vec<SignalResult> = Vec::new();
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
                    // score 先占位，收尾时按本批 FTS 最高幅度统一定值（见 like_magnitude）。
                    // 必须为强负值：rrf.rs 对 keyword 通道取 mag = -score 作为 BM25 幅度
                    // （FTS5 rank 本身为负）。若给正数（如 0.5）则 mag=-0.5，two_stage_rerank
                    // 的 kw_n 归一化后为负，反而惩罚精确命中的目标（2026-08-01 召回率修复）。
                    Ok(SignalResult {
                        memory_id: row.get::<_, String>(1)?,
                        content: row.get(2)?,
                        score: -20.0,
                        source: "like_fallback".to_string(),
                    })
                })
            {
                for row in rows.flatten() {
                    if seen_ids.insert(row.memory_id.clone()) {
                        like_rows.push(row);
                    }
                }
            }
        }
    }

    if tokens.is_empty() {
        let mag = like_magnitude(0.0, segmented);
        return Ok(like_rows
            .into_iter()
            .map(|mut r| {
                r.score = -mag;
                r
            })
            .collect());
    }

    // FTS5 主召回：jieba 切词 + 代码符号拆子 token（对齐索引拆存），OR 宽召回。
    // 实测：对「自然语言 + 代码符号」类 query，拆词后 ground truth 召回 rank 1~11（6/7 进 top-10）。
    //
    // 短块降权打开时先把候选取宽到 3 倍再重排：降权只把分数往小调，若按原始 bm25 截到 limit
    // 再重排，原始名次在 limit 之外、降权后本该靠前的块就被截掉了（前排被目录块占满时正是这种情形）。
    let fetch: u32 = if short.is_some() {
        limit.saturating_mul(3).min(600).max(limit)
    } else {
        limit
    };
    let mem_sql = "
        SELECT m.rowid, m.id, m.content, f.rank, length(m.content)
        FROM memories_fts f
        JOIN memories m ON f.rowid = m.rowid
        WHERE memories_fts MATCH ? AND m.namespace = ?
        ORDER BY f.rank
        LIMIT ?";
    let mut fts_rows: Vec<SignalResult> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(mem_sql) {
        if let Ok(rows) = stmt.query_map(rusqlite::params![tokens, namespace, fetch], |row| {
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
                    fts_rows.push(row);
                }
            }
        }
    }

    // 短块降权打开时 FTS 命中按调整分重排（稳定排序：同分保持 rank 原顺序），再截回 limit；
    // 关闭时不变。
    if short.is_some() {
        fts_rows.sort_by(|a, b| {
            a.score
                .partial_cmp(&b.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        fts_rows.truncate(limit.max(1) as usize);
    }

    let fts_top = fts_rows.iter().map(|r| -r.score).fold(0.0f64, f64::max);
    let mag = like_magnitude(fts_top, segmented);
    results.extend(like_rows.into_iter().map(|mut r| {
        r.score = -mag;
        r
    }));
    results.extend(fts_rows);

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

    fn put(pool: &SqlitePool, id: &str, content: impl AsRef<str>) {
        pool.get()
            .unwrap()
            .execute(
                "INSERT INTO memories(id, namespace, content) VALUES(?1, 'ns', ?2)",
                rusqlite::params![id, content.as_ref()],
            )
            .unwrap();
    }

    fn ids(results: &[SignalResult]) -> Vec<&str> {
        results.iter().map(|r| r.memory_id.as_str()).collect()
    }

    #[test]
    fn like_magnitude_follows_segmentation_switch() {
        assert_eq!(like_magnitude(24.2, true), 25.2, "切词开：压过本批 FTS 最高分");
        assert_eq!(like_magnitude(10.0, true), 20.0, "切词开但不低于原值");
        assert_eq!(like_magnitude(38.1, false), 20.0, "切词关：保持 0.4.x 的 -20");
    }

    #[test]
    fn penalty_off_keeps_legacy_order_and_scores() {
        let (_dir, pool) = bootstrap("kw_short_off");
        put(&pool, "m-short", "给水 处理");
        put(&pool, "m-long", format!("给水 {}", "运行 规程 ".repeat(60).trim_end()));
        // 两条都含「给水」→ 都是 LIKE 精确命中，按 rowid 在前；FTS 重复命中不重复计入
        let rs = keyword_search_with(&pool, "给水", "ns", 10, None, false).expect("search");
        assert_eq!(ids(&rs), vec!["m-short", "m-long"]);
        assert!(rs.iter().all(|r| r.score == -20.0));
        assert!(rs.iter().all(|r| r.source == "like_fallback"));
    }

    #[test]
    fn like_hits_are_exempt_from_penalty_and_stay_first() {
        let (_dir, pool) = bootstrap("kw_like_exempt");
        put(&pool, "m-short", "给水 处理");
        put(&pool, "m-long", format!("给水 {}", "运行 规程 ".repeat(60).trim_end()));
        for segmented in [false, true] {
            let rs = keyword_search_with(&pool, "给水", "ns", 10, Some(200), segmented).expect("search");
            // 短的精确命中不被降权：仍是 -20、仍排最前
            assert_eq!(ids(&rs), vec!["m-short", "m-long"], "segmented={segmented}");
            assert_eq!(rs[0].score, -20.0, "segmented={segmented}");
        }
    }

    /// 落在降权区间（阈值 200 的一半到阈值之间）的块：两个查询词各出现一次，与长块只差长度。
    fn band_chunk(repeat: usize) -> String {
        format!("给水 处理 {}", "运行 规程 ".repeat(repeat).trim_end())
    }

    #[test]
    fn fts_only_hits_are_demoted_by_length() {
        let (_dir, pool) = bootstrap("kw_fts_demote");
        let band = band_chunk(16);
        assert!((100..200).contains(&band.chars().count()), "{}", band.chars().count());
        let long = band_chunk(60);
        put(&pool, "m-band", band);
        put(&pool, "m-long", long);
        // 查询词连写，正文里「给水 处理」带空格 → LIKE 匹配不到，只剩 FTS 通道
        let off = keyword_search_with(&pool, "给水处理", "ns", 10, None, false).expect("off");
        assert!(off.iter().all(|r| r.source == "fts5_keyword"), "{:?}", ids(&off));
        assert_eq!(ids(&off), vec!["m-band", "m-long"], "关闭时按 bm25，较短的块在前");
        let on = keyword_search_with(&pool, "给水处理", "ns", 10, Some(200), true).expect("on");
        assert_eq!(ids(&on), vec!["m-long", "m-band"], "打开后区间内的短块排后");
        // score 为负、越靠前越负：长块保持原幅度，短块被缩小后更接近 0
        assert!(on[0].score < on[1].score, "on={:?}", on.iter().map(|r| r.score).collect::<Vec<_>>());
        assert!((on[1].score - off[0].score * 0.505).abs() < 1e-9, "按「字符数 / 阈值」缩小");
    }

    #[test]
    fn notes_shorter_than_half_threshold_are_not_demoted() {
        let (_dir, pool) = bootstrap("kw_note_exempt");
        let long = band_chunk(60);
        put(&pool, "m-note", "给水 处理");
        put(&pool, "m-long", long);
        let off = keyword_search_with(&pool, "给水处理", "ns", 10, None, false).expect("off");
        assert_eq!(ids(&off), vec!["m-note", "m-long"], "关闭时短笔记按 bm25 在前");
        for t in [200u32, 240] {
            let on = keyword_search_with(&pool, "给水处理", "ns", 10, Some(t), true).expect("on");
            assert_eq!(ids(&on), vec!["m-note", "m-long"], "threshold={t}：不足阈值一半的笔记不降权");
            assert_eq!(on[0].score, off[0].score, "threshold={t}：分数与关闭时一致");
        }
    }

    #[test]
    fn penalty_boundary_and_zero_length() {
        assert_eq!(penalize_short(-20.0, 200, Some(200)), -20.0);
        assert_eq!(penalize_short(-20.0, 201, Some(200)), -20.0);
        assert!((penalize_short(-20.0, 100, Some(200)) + 10.0).abs() < 1e-9, "一半：乘 0.5");
        assert!((penalize_short(-20.0, 150, Some(200)) + 15.0).abs() < 1e-9);
        assert_eq!(penalize_short(-20.0, 99, Some(200)), -20.0, "不足一半：笔记不降权");
        assert_eq!(penalize_short(-20.0, 42, Some(240)), -20.0, "不足一半：笔记不降权");
        assert_eq!(penalize_short(-20.0, 120, Some(240)), -10.0, "240 的一半：乘 0.5");
        assert_eq!(penalize_short(-20.0, 100, Some(201)), -20.0, "奇数阈值 201：100 不足一半");
        assert!((penalize_short(-20.0, 101, Some(201)) + 20.0 * 101.0 / 201.0).abs() < 1e-9);
        assert_eq!(penalize_short(-20.0, 0, Some(200)), 0.0, "空正文：乘 0");
        assert_eq!(penalize_short(-7.5, 10, None), -7.5, "关闭时原样");
    }

    #[test]
    fn penalty_widens_the_candidate_pool_before_reranking() {
        let (_dir, pool) = bootstrap("kw_widen");
        // 三条落在降权区间的块按原始 bm25 占满前排（limit=2 只取得到它们），长块原始名次第 4
        let long = band_chunk(60);
        for i in 1..=3 {
            put(&pool, &format!("b{i}"), format!("{} {}", band_chunk(16), i));
        }
        put(&pool, "m-long", long);
        let off = keyword_search_with(&pool, "给水处理", "ns", 2, None, false).expect("off");
        assert_eq!(ids(&off), vec!["b1", "b2"], "关闭时按原始 bm25 截到 limit，长块进不来");
        let on = keyword_search_with(&pool, "给水处理", "ns", 2, Some(200), true).expect("on");
        assert_eq!(ids(&on), vec!["m-long", "b1"], "打开时先取宽再重排：不被降权的长块回到第 1 位，结果仍截到 limit");
    }

    #[test]
    fn like_hit_outranks_fts_hits_and_is_not_penalized() {
        let (_dir, pool) = bootstrap("kw_like_top");
        // m-1 同时是 LIKE 命中和 FTS 命中（去重后只算精确命中）；另两条只在 FTS 通道。
        // 查询「给水 给水」对三条都 LIKE 命中、按 rowid 只取到 m-1。
        put(&pool, "m-1", "给水 给水");
        put(&pool, "m-2", format!("给水 {}", "运行 规程 ".repeat(60).trim_end()));
        put(&pool, "m-3", format!("给水 {}", "事故 处理 ".repeat(60).trim_end()));
        let rs = keyword_search_with(&pool, "给水 给水", "ns", 3, Some(200), true).expect("search");
        assert_eq!(rs.len(), 3, "1 条精确命中 + 2 条 FTS 命中");
        assert_eq!(rs[0].source, "like_fallback");
        assert_eq!(rs[0].memory_id, "m-1");
        assert!(rs[1..].iter().all(|r| r.source == "fts5_keyword"));
        let fts_top = rs[1..].iter().map(|r| -r.score).fold(0.0f64, f64::max);
        assert!(
            (rs[0].score + like_magnitude(fts_top, true)).abs() < 1e-9,
            "精确命中幅度 = max(20, 本批 FTS 最高幅度 + 1)：like={} fts_top={}",
            rs[0].score,
            fts_top
        );
        assert!(rs[1..].iter().all(|r| r.score > rs[0].score), "精确命中幅度最大");
    }

    #[test]
    fn fts_hits_are_penalized_too() {
        let (_dir, pool) = bootstrap("kw_short_fts");
        // 查询不带 CJK → 不走 LIKE，只剩 FTS 通道；两条都含 token boiler，短的落在降权区间（100–200 字符）
        let band = format!("{}{}", "boiler feed pump ", "water pipe ".repeat(8));
        let band = band.trim_end().to_string();
        assert!((100..200).contains(&band.chars().count()), "{}", band.chars().count());
        put(&pool, "m-ft-band", band);
        put(&pool, "m-ft-long", format!("boiler {}", "feedwater pump ".repeat(40).trim_end()));
        let off = keyword_search_with(&pool, "boiler", "ns", 10, None, false).expect("search off");
        assert_eq!(off[0].source, "fts5_keyword");
        assert_eq!(ids(&off), vec!["m-ft-band", "m-ft-long"], "关闭时按 bm25，较短的块在前");
        let on = keyword_search_with(&pool, "boiler", "ns", 10, Some(200), true).expect("search on");
        assert_eq!(ids(&on), vec!["m-ft-long", "m-ft-band"], "打开后区间内的短块排后");
        assert!(on[1].score > on[0].score);
        assert!(on.iter().all(|r| r.source == "fts5_keyword"));
    }
}
