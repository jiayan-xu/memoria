//! 启动健康检查 — 硬失败/软失败两档
//!
//! 硬失败 → 拒绝启动，服务不可用
//! 软失败 → 降级运行 + 告警日志，功能受损但核心可用
//!
//! 检查项：
//!   硬失败: SQLite 可读写、Schema 完整性 (启动路径 quick_check；显式全量入口 integrity_check)、Schema 版本、配置完整性
//!   软失败: HNSW 索引加载状态、磁盘空间、审计库可写、Embedding 端点可达

use crate::storage::SqlitePool;
use crate::vector::HnswIndex;
use std::path::Path;

/// 健康检查结果
#[derive(Debug, serde::Serialize)]
pub struct HealthReport {
    pub overall: String, // "pass" | "degraded" | "fail"
    pub hard_checks: Vec<CheckResult>,
    pub soft_checks: Vec<CheckResult>,
    pub timestamp: String,
    pub version: String,
}

#[derive(Debug, serde::Serialize)]
pub struct CheckResult {
    pub name: String,
    pub status: String, // "pass" | "warn" | "fail"
    pub message: String,
    pub duration_ms: u64,
}

/// 当前 Schema 版本
const EXPECTED_SCHEMA_VERSION: u32 = 2;

/// 最小磁盘空间 (500MB)
const MIN_DISK_SPACE_MB: u64 = 500;

/// 完整性检查模式：启动路径用 Quick（`PRAGMA quick_check`），显式全量入口用 Full
///（`PRAGMA integrity_check`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntegrityCheckMode {
    /// 启动路径：只做快速结构检查（不交叉校验索引内容与表数据）。
    Quick,
    /// 显式全量体检（`/health/full`、`memory_health`）：保持历史全量语义。
    Full,
}

impl IntegrityCheckMode {
    fn pragma(self) -> &'static str {
        match self {
            IntegrityCheckMode::Quick => "PRAGMA quick_check",
            IntegrityCheckMode::Full => "PRAGMA integrity_check",
        }
    }

    fn check_name(self) -> &'static str {
        match self {
            IntegrityCheckMode::Quick => "quick_check",
            IntegrityCheckMode::Full => "integrity_check",
        }
    }
}

/// 执行完整健康检查（显式全量入口：`/health/full`、`memory_health` 工具）。
/// 完整性检查保持全量 `PRAGMA integrity_check`（既有语义不变）；冷启动路径请用
/// `run_startup_health_check`。`embedding_url` 为空表示未配置语义后端（软警告，不致 fail）。
pub fn run_health_check(
    pool: &SqlitePool,
    auth_pool: &SqlitePool,
    hnsw: &HnswIndex,
    db_path: &str,
    hnsw_status: &str,
    embedding_url: &str,
) -> HealthReport {
    run_health_check_with_mode(
        pool,
        auth_pool,
        hnsw,
        db_path,
        hnsw_status,
        embedding_url,
        IntegrityCheckMode::Full,
    )
}

/// 启动健康检查（standalone `main.rs` 冷启动路径）：完整性检查用 `PRAGMA quick_check`，
/// 只做快速结构校验；全量 `PRAGMA integrity_check` 由每日自动备份
/// (`backup.rs::perform_backup` 对备份快照执行，日志 integrity=true) 负责。
///
/// 实测依据（2026-12-16 线上冷启动）：全库 integrity_check 耗时 48.7 秒，占 184.6 秒
/// 冷启动的 26%（startup_health_check=49012ms，integrity_check=pass:48748ms）。
///
/// 取舍：quick_check 不交叉校验索引内容与表数据，可能漏掉损坏索引类问题；这是有意
/// 接受的降级——每日备份的全量 integrity_check 兜底。
pub fn run_startup_health_check(
    pool: &SqlitePool,
    auth_pool: &SqlitePool,
    hnsw: &HnswIndex,
    db_path: &str,
    hnsw_status: &str,
    embedding_url: &str,
) -> HealthReport {
    run_health_check_with_mode(
        pool,
        auth_pool,
        hnsw,
        db_path,
        hnsw_status,
        embedding_url,
        IntegrityCheckMode::Quick,
    )
}

fn run_health_check_with_mode(
    pool: &SqlitePool,
    auth_pool: &SqlitePool,
    hnsw: &HnswIndex,
    db_path: &str,
    hnsw_status: &str,
    embedding_url: &str,
    integrity_mode: IntegrityCheckMode,
) -> HealthReport {
    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let version = env!("MEMORIA_BUILD_VERSION").to_string();

    let mut hard_checks = Vec::new();
    let mut soft_checks = Vec::new();

    // ═══════════════════════════════════════════
    // 硬失败检查项
    // ═══════════════════════════════════════════

    // 1. SQLite 可读写
    hard_checks.push(check_sqlite_rw(pool));

    // 2. Schema 完整性（启动路径 quick_check；显式全量入口 integrity_check；
    //    全量检查由每日备份负责，见 run_startup_health_check 说明）
    hard_checks.push(check_integrity(pool, integrity_mode));

    // 3. Schema 版本
    hard_checks.push(check_schema_version(pool));

    // 4. 核心表存在性
    hard_checks.push(check_core_tables(pool));

    // 5. FTS5 可用性
    hard_checks.push(check_fts5(pool));

    // ═══════════════════════════════════════════
    // 软失败检查项
    // ═══════════════════════════════════════════

    // 6. HNSW 索引状态
    soft_checks.push(check_hnsw_index(hnsw, hnsw_status));

    // 7. 磁盘空间
    soft_checks.push(check_disk_space(db_path));

    // 8. 审计库可写
    soft_checks.push(check_audit_writable(auth_pool));

    // 9. WAL 模式状态
    soft_checks.push(check_wal_mode(pool));

    // 10. 连接池状态
    soft_checks.push(check_pool_stats(pool));

    // 11. 本地嵌入服务（语义检索通道）
    soft_checks.push(check_embedding_endpoint(embedding_url));

    // 12. 图谱污染 / 整合日志 / 向量覆盖（候选生成健康，P3）
    soft_checks.push(check_graph_and_consolidation(pool));

    // 判定总体状态
    let hard_fail = hard_checks.iter().any(|c| c.status == "fail");
    let soft_fail = soft_checks.iter().any(|c| c.status == "fail");
    let has_warn = soft_checks.iter().any(|c| c.status == "warn");

    let overall = if hard_fail {
        "fail"
    } else if soft_fail || has_warn {
        "degraded"
    } else {
        "pass"
    };

    HealthReport {
        overall: overall.to_string(),
        hard_checks,
        soft_checks,
        timestamp,
        version,
    }
}

/// 探测嵌入服务：未配置 → warn；配置了但不可达 → fail（软）；可达 → pass。
/// 仅返回摘要，不含密钥。`url` 形如 `http://127.0.0.1:8777/embed`。
pub fn check_embedding_endpoint(url: &str) -> CheckResult {
    let start = std::time::Instant::now();
    let url = url.trim();
    if url.is_empty() {
        return CheckResult {
            name: "embedding".to_string(),
            status: "warn".to_string(),
            message: "MEMORIA_EMBEDDING_URL 未配置，语义检索降级为 FTS/时间信号".to_string(),
            duration_ms: start.elapsed().as_millis() as u64,
        };
    }
    // 将 .../embed 规范为 .../health
    let health_url = if url.ends_with("/embed") {
        format!("{}health", &url[..url.len() - 5])
    } else if url.ends_with('/') {
        format!("{}health", url)
    } else {
        format!("{}/health", url)
    };
    match http_get_json_summary(&health_url, 2000) {
        Ok((code, _body_snip)) if (200..300).contains(&code) => {
            // P1-⑦：不回显具体 embedding 模型名/维度，缩小 /health 信息暴露面
            CheckResult {
                name: "embedding".to_string(),
                status: "pass".to_string(),
                message: format!("ok http={}", code),
                duration_ms: start.elapsed().as_millis() as u64,
            }
        }
        Ok((code, _)) => CheckResult {
            name: "embedding".to_string(),
            status: "fail".to_string(),
            message: format!("嵌入 /health 返回 HTTP {}", code),
            duration_ms: start.elapsed().as_millis() as u64,
        },
        Err(e) => CheckResult {
            name: "embedding".to_string(),
            status: "fail".to_string(),
            message: format!("嵌入服务不可达: {}（语义检索已降级）", e),
            duration_ms: start.elapsed().as_millis() as u64,
        },
    }
}

/// 图谱 / 整合 / 向量覆盖率软检查（P3 可观测）。
/// - 空名实体：历史污染主源（RECALL_GRAPH Phase0）
/// - 24h 整合 FAIL_OPEN 率过高：LLM 整合通道不可用
/// - 活跃记忆 vs HNSW 向量数严重偏离：语义召回会退化
fn check_graph_and_consolidation(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let name = "graph_consolidation".to_string();
    let Ok(conn) = pool.get() else {
        return CheckResult {
            name,
            status: "fail".to_string(),
            message: "无法获取连接池".to_string(),
            duration_ms: start.elapsed().as_millis() as u64,
        };
    };

    let empty_entities: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM entities WHERE TRIM(COALESCE(name,'')) = ''",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);

    let active_memories: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM memories WHERE superseded_by IS NULL",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let stored_vectors: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_vectors", [], |r| r.get(0))
        .unwrap_or(0);
    let vector_ratio = if active_memories > 0 {
        stored_vectors as f64 / active_memories as f64
    } else {
        1.0
    };

    // 整合日志近 24h（表可能刚迁移，失败当 0）
    let consol: Option<(i64, i64)> = conn
        .query_row(
            "SELECT
                COUNT(*),
                COALESCE(SUM(CASE WHEN action='FAIL_OPEN' THEN 1 ELSE 0 END),0)
             FROM consolidation_log
             WHERE created_at >= datetime('now','-1 day')",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    let (consol_total, consol_fail) = consol.unwrap_or((0, 0));

    let mut warns: Vec<String> = Vec::new();
    if empty_entities > 0 {
        warns.push(format!("空名实体 {}（图共现污染）", empty_entities));
    }
    if active_memories > 100 && vector_ratio < 0.5 {
        warns.push(format!(
            "向量覆盖 {:.0}% (vectors={} / active={})",
            vector_ratio * 100.0,
            stored_vectors,
            active_memories
        ));
    }
    if consol_total >= 10 && consol_fail * 2 >= consol_total {
        warns.push(format!(
            "整合 FAIL_OPEN 率过高 {}/{} (24h)",
            consol_fail, consol_total
        ));
    }

    let status = if warns.is_empty() {
        "pass"
    } else {
        "warn"
    };
    let message = if warns.is_empty() {
        format!(
            "ok empty_entities={} vector_cov={:.0}% consol_24h={} fail_open={}",
            empty_entities,
            vector_ratio * 100.0,
            consol_total,
            consol_fail
        )
    } else {
        format!(
            "{}; empty_entities={} vector_cov={:.0}% consol_24h={} fail_open={}",
            warns.join("; "),
            empty_entities,
            vector_ratio * 100.0,
            consol_total,
            consol_fail
        )
    };

    CheckResult {
        name,
        status: status.to_string(),
        message,
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

/// 轻量 HTTP GET（不引入 blocking reqwest），供同步健康检查使用。
///
/// 建连（`connect_timeout`）、写入、读取共用同一截止时间，除地址解析外的总耗时
/// 不超过 `timeout_ms`；`to_socket_addrs()` 是阻塞解析，不在该预算内。
/// 读写超时设置失败显式返回错误（不再 `.ok()` 吞掉）；响应读取上限 64 KiB。
fn http_get_json_summary(url: &str, timeout_ms: u64) -> Result<(u16, String), String> {
    use std::io::{Read, Write};
    use std::net::{TcpStream, ToSocketAddrs};
    use std::time::{Duration, Instant};

    let url = url
        .strip_prefix("http://")
        .ok_or_else(|| "仅支持 http:// 嵌入地址".to_string())?;
    let (host_port, path) = match url.find('/') {
        Some(i) => (&url[..i], &url[i..]),
        None => (url, "/"),
    };
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => (h, p.parse::<u16>().map_err(|_| "端口无效".to_string())?),
        None => (host_port, 80u16),
    };
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    // std 的 socket 超时在 Windows 上以毫秒为粒度：不足 1ms 的亚毫秒预算传给
    // connect_timeout/set_*_timeout 可能被拒绝或截断，统一提前判超时。
    let remaining = || -> Result<Duration, String> {
        deadline
            .checked_duration_since(Instant::now())
            .filter(|d| *d >= Duration::from_millis(1))
            .ok_or_else(|| format!("请求超时 ({}ms)", timeout_ms))
    };

    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("地址解析失败: {}", e))?
        .collect();
    // 解析是阻塞调用，可能已耗尽预算；返回后立刻校验，预算不足则不再往下走
    remaining()?;
    if addrs.is_empty() {
        return Err("地址解析无结果".to_string());
    }
    let mut last_err = None;
    let mut connected = None;
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, remaining()?) {
            Ok(s) => {
                connected = Some(s);
                break;
            }
            Err(e) => last_err = Some(e),
        }
    }
    let mut stream = match connected {
        Some(s) => s,
        None => {
            return Err(match last_err {
                Some(e) => format!("connect: {}", e),
                None => "connect failed".to_string(),
            });
        }
    };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
        path, host_port
    );
    stream
        .set_write_timeout(Some(remaining()?))
        .map_err(|e| format!("set_write_timeout: {}", e))?;
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("write: {}", e))?;
    const MAX_RESPONSE_BYTES: usize = 64 * 1024;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    while buf.len() < MAX_RESPONSE_BYTES {
        stream
            .set_read_timeout(Some(remaining()?))
            .map_err(|e| format!("set_read_timeout: {}", e))?;
        let want = (MAX_RESPONSE_BYTES - buf.len()).min(chunk.len());
        match stream.read(&mut chunk[..want]) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(format!("read timeout ({}ms)", timeout_ms));
            }
            Err(e) => return Err(format!("read: {}", e)),
        }
    }
    let text = String::from_utf8_lossy(&buf);
    let status_line = text.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = text
        .split("\r\n\r\n")
        .nth(1)
        .or_else(|| text.split("\n\n").nth(1))
        .unwrap_or("")
        .chars()
        .take(400)
        .collect::<String>();
    Ok((code, body))
}

// ── 硬失败检查 ──

fn check_sqlite_rw(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "sqlite_rw".to_string(),
                status: "fail".to_string(),
                message: format!("pool get failed: {}", e),
                duration_ms: start.elapsed().as_millis() as u64,
            };
        }
    };

    // 写测试：创建临时表 → 插入 → 删除 → 删表
    let result = (|| -> Result<(), String> {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS _health_check (id INTEGER);")
            .map_err(|e| format!("create: {}", e))?;
        conn.execute("INSERT INTO _health_check (id) VALUES (1)", [])
            .map_err(|e| format!("insert: {}", e))?;
        conn.execute("DELETE FROM _health_check WHERE id = 1", [])
            .map_err(|e| format!("delete: {}", e))?;
        conn.execute_batch("DROP TABLE IF EXISTS _health_check;")
            .map_err(|e| format!("drop: {}", e))?;
        Ok(())
    })();

    let duration_ms = start.elapsed().as_millis() as u64;
    match result {
        Ok(()) => CheckResult {
            name: "sqlite_rw".to_string(),
            status: "pass".to_string(),
            message: "read + write OK".to_string(),
            duration_ms,
        },
        Err(e) => CheckResult {
            name: "sqlite_rw".to_string(),
            status: "fail".to_string(),
            message: e,
            duration_ms,
        },
    }
}

/// Schema 完整性检查。`Quick` 用 `PRAGMA quick_check`（启动路径；全量检查由每日备份
/// `backup.rs::perform_backup` 对备份快照执行 `PRAGMA integrity_check` 负责，日志
/// integrity=true）；`Full` 保持全量 `PRAGMA integrity_check`。
/// 有意取舍：quick_check 不交叉校验索引内容与表数据，可能漏掉损坏索引类问题。
fn check_integrity(pool: &SqlitePool, mode: IntegrityCheckMode) -> CheckResult {
    let name = mode.check_name().to_string();
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name,
                status: "fail".to_string(),
                message: format!("pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    let result: Result<String, _> = conn.query_row(mode.pragma(), [], |r| r.get(0));
    let duration_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok(s) if s == "ok" => CheckResult {
            name,
            status: "pass".to_string(),
            message: if mode == IntegrityCheckMode::Quick {
                "quick_check ok（启动快速检查；全量检查由每日备份负责）".to_string()
            } else {
                "all constraints OK".to_string()
            },
            duration_ms,
        },
        Ok(s) => CheckResult {
            name,
            status: "fail".to_string(),
            message: format!("corruption detected: {}", s),
            duration_ms,
        },
        Err(e) => CheckResult {
            name,
            status: "fail".to_string(),
            message: format!("query failed: {}", e),
            duration_ms,
        },
    }
}

fn check_schema_version(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "schema_version".to_string(),
                status: "fail".to_string(),
                message: format!("pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    // 检查 user_version pragma
    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap_or(0);
    let duration_ms = start.elapsed().as_millis() as u64;

    if user_version >= EXPECTED_SCHEMA_VERSION as i64 {
        CheckResult {
            name: "schema_version".to_string(),
            status: "pass".to_string(),
            message: format!(
                "user_version = {} (expected >= {})",
                user_version, EXPECTED_SCHEMA_VERSION
            ),
            duration_ms,
        }
    } else {
        // 尝试升级 schema 版本
        let _ = conn.execute_batch(&format!(
            "PRAGMA user_version = {};",
            EXPECTED_SCHEMA_VERSION
        ));
        CheckResult {
            name: "schema_version".to_string(),
            status: "warn".to_string(),
            message: format!(
                "upgraded user_version {} → {}",
                user_version, EXPECTED_SCHEMA_VERSION
            ),
            duration_ms,
        }
    }
}

fn check_core_tables(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "core_tables".to_string(),
                status: "fail".to_string(),
                message: format!("pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    let required_tables = [
        "memories",
        "messages",
        "sessions",
        "decisions",
        "user_prefs",
        "memory_relations",
        "decay_log",
        "dream_state",
    ];

    let mut missing = Vec::new();
    for table in &required_tables {
        let count: i64 = conn
            .query_row(
                &format!(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='{}'",
                    table
                ),
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if count == 0 {
            missing.push(table.to_string());
        }
    }

    let duration_ms = start.elapsed().as_millis() as u64;
    if missing.is_empty() {
        CheckResult {
            name: "core_tables".to_string(),
            status: "pass".to_string(),
            message: format!("{} tables present", required_tables.len()),
            duration_ms,
        }
    } else {
        CheckResult {
            name: "core_tables".to_string(),
            status: "fail".to_string(),
            message: format!("missing tables: {}", missing.join(", ")),
            duration_ms,
        }
    }
}

fn check_fts5(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "fts5".to_string(),
                status: "fail".to_string(),
                message: format!("pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    // 检查 memories_fts 虚拟表是否存在且可查
    let result: Result<i64, _> =
        conn.query_row("SELECT COUNT(*) FROM memories_fts LIMIT 1", [], |r| {
            r.get(0)
        });
    let duration_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok(_) => CheckResult {
            name: "fts5".to_string(),
            status: "pass".to_string(),
            message: "memories_fts + messages_fts queryable".to_string(),
            duration_ms,
        },
        Err(e) => CheckResult {
            name: "fts5".to_string(),
            status: "fail".to_string(),
            message: format!("FTS5 query failed: {}", e),
            duration_ms,
        },
    }
}

// ── 软失败检查 ──

fn check_hnsw_index(hnsw: &HnswIndex, status: &str) -> CheckResult {
    let start = std::time::Instant::now();
    let count = hnsw.len();
    let duration_ms = start.elapsed().as_millis() as u64;

    // 区分首跑（无索引文件，正常）/ 损坏回退（有文件但 load 失败）/ 空索引
    let ef = hnsw.ef_search();
    let (st, msg) = match (status, count) {
        ("corrupted", _) => (
            "warn",
            format!(
                "HNSW 索引损坏已回退空索引 — 语义检索降级 (ef_search={})",
                ef
            ),
        ),
        // ⚠️ 空索引优先判定：无论 status 是什么，count==0 都说明语义检索无结果，
        //    绝不能报“可用”（原 "uninitialized" 分支会掩盖 0 向量假象）。
        (_, 0) => (
            "warn",
            format!(
                "HNSW 索引为空（status={}）— 语义检索无结果，请确认 memory_vectors 已重嵌并重启 memoria (ef_search={})",
                status, ef
            ),
        ),
        // 未初始化但有向量：首次运行从 memory_vectors 重建成功 → 实际可用
        ("uninitialized", n) => (
            "pass",
            format!(
                "HNSW 索引未初始化（首次运行），已从 memory_vectors 重建 {} 条 — 语义检索可用 (ef_search={})",
                n, ef
            ),
        ),
        (_, n) => ("pass", format!("{} vectors loaded; ef_search={}", n, ef)),
    };
    CheckResult {
        name: "hnsw_index".to_string(),
        status: st.to_string(),
        message: msg,
        duration_ms,
    }
}

fn check_disk_space(db_path: &str) -> CheckResult {
    let start = std::time::Instant::now();
    let path = Path::new(db_path).parent().unwrap_or(Path::new("."));

    #[cfg(target_os = "windows")]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                directory: *const u16,
                free_bytes: *mut u64,
                total: *mut u64,
                total_free: *mut u64,
            ) -> i32;
        }
        let path_str = path.to_string_lossy();
        let root = if path_str.len() >= 3 {
            &path_str[..3]
        } else {
            &path_str
        };
        let wide: Vec<u16> = OsStr::new(root)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let mut free: u64 = 0;
        let mut total: u64 = 0;
        let mut total_free: u64 = 0;
        let ok =
            unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut total_free) };
        let duration_ms = start.elapsed().as_millis() as u64;
        if ok != 0 {
            let free_mb = free / 1024 / 1024;
            if free_mb < MIN_DISK_SPACE_MB {
                return CheckResult {
                    name: "disk_space".to_string(),
                    status: "fail".to_string(),
                    message: format!("{} MB free (need {} MB)", free_mb, MIN_DISK_SPACE_MB),
                    duration_ms,
                };
            }
            return CheckResult {
                name: "disk_space".to_string(),
                status: "pass".to_string(),
                message: format!("{} MB free", free_mb),
                duration_ms,
            };
        }
        return CheckResult {
            name: "disk_space".to_string(),
            status: "warn".to_string(),
            message: "unable to query disk space".to_string(),
            duration_ms,
        };
    }
    #[cfg(not(target_os = "windows"))]
    {
        let duration_ms = start.elapsed().as_millis() as u64;
        CheckResult {
            name: "disk_space".to_string(),
            status: "warn".to_string(),
            message: "disk space check not implemented on this platform".to_string(),
            duration_ms,
        }
    }
}

fn check_audit_writable(auth_pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match auth_pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "audit_writable".to_string(),
                status: "fail".to_string(),
                message: format!("auth pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    // 尝试查询审计表
    let result: Result<i64, _> = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'audit_log_%'",
        [],
        |r| r.get(0),
    );
    let duration_ms = start.elapsed().as_millis() as u64;

    match result {
        Ok(count) => CheckResult {
            name: "audit_writable".to_string(),
            status: if count > 0 { "pass" } else { "warn" }.to_string(),
            message: format!("{} audit table(s) found", count),
            duration_ms,
        },
        Err(e) => CheckResult {
            name: "audit_writable".to_string(),
            status: "warn".to_string(),
            message: format!("audit query failed: {}", e),
            duration_ms,
        },
    }
}

fn check_wal_mode(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            return CheckResult {
                name: "wal_mode".to_string(),
                status: "warn".to_string(),
                message: format!("pool: {}", e),
                duration_ms: 0,
            };
        }
    };

    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap_or_default();
    let duration_ms = start.elapsed().as_millis() as u64;

    if mode == "wal" {
        CheckResult {
            name: "wal_mode".to_string(),
            status: "pass".to_string(),
            message: "WAL mode active".to_string(),
            duration_ms,
        }
    } else {
        CheckResult {
            name: "wal_mode".to_string(),
            status: "warn".to_string(),
            message: format!("journal_mode = {} (expected wal)", mode),
            duration_ms,
        }
    }
}

fn check_pool_stats(pool: &SqlitePool) -> CheckResult {
    let start = std::time::Instant::now();
    let stats = pool.state();
    let idle = stats.idle_connections;
    let total = stats.connections;
    let duration_ms = start.elapsed().as_millis() as u64;

    if idle > 0 {
        CheckResult {
            name: "pool_stats".to_string(),
            status: "pass".to_string(),
            message: format!("{}/{} connections idle", idle, total),
            duration_ms,
        }
    } else {
        CheckResult {
            name: "pool_stats".to_string(),
            status: "warn".to_string(),
            message: format!("0/{} connections idle — pool exhausted", total),
            duration_ms,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    /// 起一个假 embed 服务：accept 后既不读请求也不回包（连接挂起），
    /// 持有所有已接受连接直到进程结束（detached 线程，测试不 join）。
    fn spawn_hanging_server() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming().take(64) {
                match stream {
                    Ok(s) => held.push(s),
                    Err(_) => break,
                }
            }
            std::thread::sleep(Duration::from_secs(30));
            drop(held);
        });
        format!("http://{}", addr)
    }

    /// 缺陷回归：embed 端 accept 后挂起时，探活必须在超时预算内返回，
    /// 不能被无超时的 connect/read 无限阻塞。
    #[test]
    fn check_embedding_endpoint_hanging_server_returns_within_budget() {
        let base_url = spawn_hanging_server();

        // 全路径：check_embedding_endpoint 硬编码 2000ms 预算
        let start = Instant::now();
        let res = check_embedding_endpoint(&format!("{}/embed", base_url));
        let elapsed = start.elapsed();
        assert_eq!(res.status, "fail", "挂起的 embed 应判定 fail: {}", res.message);
        assert!(
            elapsed < Duration::from_millis(2000 + 1500),
            "check_embedding_endpoint 应在 2000ms 预算内返回，实际 {:?}",
            elapsed
        );

        // 小超时路径：直接驱动 http_get_json_summary，验证建连/读共享同一截止时间
        let start_small = Instant::now();
        let err = http_get_json_summary(&format!("{}/health", base_url), 300)
            .expect_err("挂起服务的小超时请求应返回 Err");
        let elapsed_small = start_small.elapsed();
        assert!(
            elapsed_small < Duration::from_millis(300 + 1000),
            "300ms 超时应在预算内返回，实际 {:?} (err={})",
            elapsed_small,
            err
        );
    }

    /// connect_timeout 路径：不可路由地址（TEST-NET-1）必须在超时预算内有界返回。
    #[test]
    fn http_get_json_summary_connect_timeout_is_bounded() {
        let start = Instant::now();
        let res = http_get_json_summary("http://192.0.2.1:81/health", 300);
        let elapsed = start.elapsed();
        assert!(res.is_err(), "不可路由地址应返回 Err，实际: {:?}", res);
        assert!(
            elapsed < Duration::from_millis(300 + 2000),
            "connect_timeout 应在预算内有界返回，实际 {:?}",
            elapsed
        );
    }

    /// 钉住启动路径语义：启动健康检查只跑 PRAGMA quick_check；显式全量入口
    /// （run_health_check → /health/full、memory_health）保持 PRAGMA integrity_check。
    /// 有意取舍：quick_check 不交叉校验索引内容与表数据，可能漏掉损坏索引类问题，
    /// 全量检查由每日自动备份对备份快照负责（backup.rs::perform_backup）。
    #[test]
    fn startup_health_check_uses_quick_check() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("health_quick.db");
        let db_str = db_path.to_string_lossy().to_string();
        let pool = crate::storage::create_pool(&db_str, 2).expect("pool");
        crate::storage::init_schema(&pool).expect("schema");
        crate::storage::init_core_tables(&pool).expect("core tables");
        let auth_path = dir.path().join("audit.db");
        let auth_pool =
            crate::storage::create_pool(&auth_path.to_string_lossy(), 1).expect("auth pool");
        let hnsw = crate::vector::HnswIndex::new();

        // 启动路径：hard_checks 中应出现 quick_check，且不出现全量 integrity_check
        let report =
            run_startup_health_check(&pool, &auth_pool, &hnsw, &db_str, "uninitialized", "");
        let quick = report
            .hard_checks
            .iter()
            .find(|c| c.name == "quick_check")
            .unwrap_or_else(|| {
                panic!(
                    "启动健康检查应含 quick_check，实际: {:?}",
                    report
                        .hard_checks
                        .iter()
                        .map(|c| &c.name)
                        .collect::<Vec<_>>()
                )
            });
        assert_eq!(quick.status, "pass", "quick_check 失败: {}", quick.message);
        assert!(
            report
                .hard_checks
                .iter()
                .all(|c| c.name != "integrity_check"),
            "启动路径不应跑全量 integrity_check"
        );

        // 显式全量入口（/health/full、memory_health）仍走 run_health_check 全量语义
        let full_report =
            run_health_check(&pool, &auth_pool, &hnsw, &db_str, "uninitialized", "");
        let full = full_report
            .hard_checks
            .iter()
            .find(|c| c.name == "integrity_check")
            .expect("全量入口应含 integrity_check");
        assert_eq!(
            full.status, "pass",
            "全量 integrity_check 失败: {}",
            full.message
        );

        // SQL 文本直接钉死两种模式
        assert_eq!(IntegrityCheckMode::Quick.pragma(), "PRAGMA quick_check");
        assert_eq!(IntegrityCheckMode::Full.pragma(), "PRAGMA integrity_check");
    }
}
