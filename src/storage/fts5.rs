//! FTS5 full-text search operations (delegated to search::keyword).
//! Phase 1.4: FTS5 query logic lives in search/keyword.rs.
//! This module provides only tokenize() for search/keyword.rs.
#![allow(dead_code)]

use jieba_rs::Jieba;
use std::sync::OnceLock;

static JIEBA: OnceLock<Jieba> = OnceLock::new();

fn jieba() -> &'static Jieba {
    JIEBA.get_or_init(|| Jieba::new())
}

/// FTS 索引侧切词开关（`MEMORIA_FTS_TOKENIZE`）：未设 / 0 / false / off → 关（默认关）。
/// 结果进程内缓存：触发器与迁移都会读，热路径不必每次写都查环境。
pub fn fts_tokenize_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED
        .get_or_init(|| parse_tokenize_flag(std::env::var("MEMORIA_FTS_TOKENIZE").ok().as_deref()))
}

fn parse_tokenize_flag(raw: Option<&str>) -> bool {
    match raw {
        Some(v) => {
            let t = v.trim().to_ascii_lowercase();
            !(t.is_empty() || t == "0" || t == "false" || t == "off")
        }
        None => false,
    }
}

/// 同形环境开关的统一读法（供其它模块复用）：未设 / 0 / false / off → 关。不缓存，由调用方缓存。
pub(crate) fn env_flag_on(name: &str) -> bool {
    parse_tokenize_flag(std::env::var(name).ok().as_deref())
}

/// FTS 索引侧切词：开关关 → 原样返回；开 → jieba 全部 token（含单字与标点，不过滤）空格连接。
/// 与查询侧 `tokenize_for_fts` 有意不同：索引侧丢弃单字/标点会让查询词找不到索引 token，
/// 故这里不过滤、不拆子 token，只做空格分隔。
pub fn index_text(text: &str) -> String {
    index_text_with(fts_tokenize_enabled(), text)
}

fn index_text_with(enabled: bool, text: &str) -> String {
    if !enabled {
        return text.to_string();
    }
    jieba().cut(text, true).join(" ")
}

/// 注册 SQLite 标量函数 `mem_seg(TEXT) -> TEXT`（入参 NULL 返回 NULL，否则 `index_text`）。
/// 这是唯一注册入口：r2d2 连接池在 `create_pool` 的 with_init 里调用，所有不走池的
/// `Connection::open` 也须在打开后调用。
pub fn register_sql_functions(conn: &rusqlite::Connection) -> rusqlite::Result<()> {
    register_sql_functions_with(conn, fts_tokenize_enabled())
}

/// 可注入开关的注册实现（单测用：不改进程级环境变量即可分别验证开/关两种索引行为）。
pub(crate) fn register_sql_functions_with(
    conn: &rusqlite::Connection,
    enabled: bool,
) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "mem_seg",
        1,
        rusqlite::functions::FunctionFlags::SQLITE_UTF8
            | rusqlite::functions::FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            let text: Option<String> = ctx.get(0)?;
            Ok(text.map(|t| index_text_with(enabled, &t)))
        },
    )
}

/// Tokenize Chinese text with jieba, returning space-separated tokens.
/// Always uses jieba (handles mixed Chinese/English correctly).
pub fn tokenize(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let words = jieba().cut(text, true);
    words.join(" ")
}

/// Tokenize a query for FTS5 `MATCH`.
///
/// 根因（多次迭代定位）：
/// 1. 索引用 jieba 分词（「权限」作为整体 token 入索引），故查询也必须用 jieba，不能用 unicode61 的逐字切分。
/// 2. 本机 FTS5 构建中，**空格分隔的多个 term 被当作 AND**（实测 `MATCH 'agent 权限'` ≈ 仅「权限」命中、
///    而 `MATCH 'agent OR 权限'` = 39953），导致原 `tokenize()` 用空格连接多词时几乎恒为空。
///    → 用 jieba 切词后以显式 ` OR ` 连接，得到「或」宽召回。
/// 3. **带连字符/标点的 token 会破坏 FTS5 查询语法**：`MATCH 'agent-core'` 直接报
///    `no such column: core`（FTS5 把 `-` 后的 `core` 当列名解析），导致整条 FTS 查询失败、
///    keyword 通道恒空。→ 对每个 jieba token 用双引号包裹（`"agent-core"`），
///    FTS5 将其当作字符串字面量（phrase）安全匹配；嵌入的 `"` 用 `""` 转义。
/// 4. **代码符号 token 与索引拆存错配（2026-07-24 定位，keyword 通道 0% 召回根因）**：
///    jieba-rs 把 `RUST_REWRITE_PLAN.md` / `FEISHU_ALLOW_GROUPS` / `_sync_exceptions.py` /
///    `agent.core.Agent.run` 等当作**整体 token** 保留 → 生成 `"RUST_REWRITE_PLAN.md"` 短语；
///    但 FTS **索引**把这些符号按 `_`/`.`/`/`/`-` 拆开存储（rust/rewrite/plan/md）。
///    DB 实测：`MATCH '"RUST_REWRITE_PLAN.md"'` → 0 命中；`MATCH '"RUST" OR "REWRITE" OR "PLAN" OR "md"'` → 命中。
///    → 对含 `_`/`.`/`/`/`-` 的 token，**额外拆出子 token**（保留整体短语 + 拆词），使查询 token 与索引拆存对齐。
///    FTS5 MATCH 对 ASCII 大小写不敏感，子 token 大小写无关。
pub fn tokenize_for_fts(text: &str) -> String {
    if text.trim().is_empty() {
        return String::new();
    }
    let mut out: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    // 判断 token 是否值得作为 FTS OR 项：
    // - 丢弃纯分隔符/标点（. _ / - [ ] ( ) * : 等）与空串；
    //   [pattern] 前缀被 jieba 切成 '[' 'pattern' ']' —— 方括号是全库 [pattern] 记忆
    //   共有的泛化 token，OR 宽召回下 1240 条同质记忆全部命中，目标 BM25 rank 被挤出
    //   keyword 通道 limit，导致 kw_bm25=None 融合被碾压（2026-08-01 召回率根因定位）。
    // - 丢弃单 CJK 字（jieba-rs 对未登录词会拆成单字，噪声爆棚，淹没有区分度词）；
    // - 其余（≥2 字符的中文/英文/数字/混合）保留。
    let keep = |t: &str| -> bool {
        let t = t.trim();
        if t.is_empty() {
            return false;
        }
        // [pattern] 前缀的残留英文 token：jieba 切出 '[' 'pattern' ']'，标点已被上面过滤，
        // 但 'pattern' 是英文词会漏过——它是全库 [pattern] 记忆共有的泛化 token，
        // OR 宽召回下让同质记忆互相淹没（2026-08-01 召回率根因）。
        if t.eq_ignore_ascii_case("pattern") {
            return false;
        }
        if t.chars().all(|c| {
            c == '_'
                || c == '.'
                || c == '/'
                || c == '-'
                || c == '['
                || c == ']'
                || c == '('
                || c == ')'
                || c == '*'
                || c == ':'
                || c == '|'
                || c == '，'
                || c == '。'
                || c == '、'
                || c == '：'
                || c == '（'
                || c == '）'
                || c == '“'
                || c == '”'
                || c == '；'
                || c == '!'
                || c == '？'
                || c == '％'
                || c == '%'
        }) {
            return false; // 纯标点/分隔符
        }
        let chars: Vec<char> = t.chars().collect();
        let all_cjk = chars
            .iter()
            .all(|c| (0x4E00..=0x9FFF).contains(&(*c as u32)));
        if all_cjk && chars.len() < 2 {
            return false; // 单 CJK 字噪声
        }
        true
    };
    let push = |out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, tok: &str| {
        let t = tok.trim();
        if !keep(t) {
            return;
        }
        let q = format!("\"{}\"", t.replace('"', "\"\"")); // 引号包裹避免连字符/标点破坏 FTS5 语法
        if seen.insert(q.clone()) {
            out.push(q);
        }
    };
    for w in jieba().cut(text, true) {
        let w = w.to_string();
        if w.trim().is_empty() {
            continue;
        }
        // 先保留整体短语（兼容索引中仍以整体存在的 token）
        push(&mut out, &mut seen, &w);
        // 代码符号额外拆子 token，对齐索引拆存；拆出的子 token 仍经 keep() 过滤
        if w.contains('_') || w.contains('.') || w.contains('/') || w.contains('-') {
            for sub in w.split(|c| c == '_' || c == '.' || c == '/' || c == '-') {
                push(&mut out, &mut seen, sub);
            }
        }
    }
    out.join(" OR ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenize_flag_parsing_defaults_off() {
        assert!(!parse_tokenize_flag(None));
        assert!(!parse_tokenize_flag(Some("0")));
        assert!(!parse_tokenize_flag(Some("false")));
        assert!(!parse_tokenize_flag(Some(" OFF ")));
        assert!(!parse_tokenize_flag(Some("")));
        assert!(parse_tokenize_flag(Some("1")));
        assert!(parse_tokenize_flag(Some("true")));
        assert!(parse_tokenize_flag(Some("on")));
    }

    #[test]
    fn index_text_is_identity_when_disabled() {
        let s = "水冷壁管损坏应急处置";
        assert_eq!(index_text_with(false, s), s);
    }

    #[test]
    fn index_text_segments_when_enabled() {
        let s = "水冷壁管损坏应急处置";
        let out = index_text_with(true, s);
        assert_ne!(out, s, "开关开应被切词");
        assert!(out.contains(' '), "连续中文应被空格切开: {out}");
        // 不过滤：所有 token 拼回原文与原文逐字一致
        let joined: String = out.split(' ').collect();
        assert_eq!(joined, s);
        // 单字保留
        assert_eq!(index_text_with(true, "的"), "的");
        assert_eq!(index_text_with(true, ""), "");
    }

    #[test]
    fn mem_seg_sql_function_passes_null_and_text() {
        let conn = rusqlite::Connection::open_in_memory().expect("in-memory conn");
        register_sql_functions_with(&conn, false).expect("register off");
        let same: Option<String> = conn
            .query_row("SELECT mem_seg('连续中文')", [], |r| r.get(0))
            .expect("mem_seg off");
        assert_eq!(same.as_deref(), Some("连续中文"));
        let null: Option<String> = conn
            .query_row("SELECT mem_seg(NULL)", [], |r| r.get(0))
            .expect("mem_seg null");
        assert_eq!(null, None);

        let conn2 = rusqlite::Connection::open_in_memory().expect("in-memory conn");
        register_sql_functions_with(&conn2, true).expect("register on");
        let seg: String = conn2
            .query_row("SELECT mem_seg('水冷壁管损坏')", [], |r| r.get(0))
            .expect("mem_seg on");
        assert!(seg.contains(' '), "开关开应切词: {seg}");
        assert_eq!(seg.replace(' ', ""), "水冷壁管损坏");
    }
}
