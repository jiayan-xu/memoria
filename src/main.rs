//! Memoria 独立二进制入口
//!
//! 环境变量:
//!   MEMORIA_DB_PATH  (default: data/memoria.db)
//!   MEMORIA_PORT     (default: 9003)
//!   MEMORIA_HOST     (default: 127.0.0.1)
//!   MEMORIA_ADMIN_KEY (required — refuse to start if unset/empty)
//!   MEMORIA_BACKUP_DIR (default: data/backups)
//!   MEMORIA_BACKUP_INTERVAL_HOURS (default: 24)
//!   MEMORIA_EMBEDDING_URL (default: http://127.0.0.1:8777/embed — local embed_server.py;
//!                         set to empty ("") to disable HNSW semantic search)

mod consolidation;
mod mcp_server;
mod permissions;

use chrono::Datelike;
use mcp_server::AppState;
use memoria_core::{auth, backup, health, storage, vector::HnswIndex, web_api};
use std::sync::Arc;
use tower_http::services::ServeDir;

/// 联调：tracing 底板（与 agent-core 对齐）。
/// 日志级别：AGENT_CORE_LOG > RUST_LOG > 默认 info。
/// 格式：带 target 的 fmt subscriber。
fn init_tracing() {
    use tracing_subscriber::filter::EnvFilter;
    let filter = EnvFilter::try_from_env("AGENT_CORE_LOG")
        .or_else(|_| EnvFilter::try_from_env("RUST_LOG"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(true)
        .try_init();
}

/// 限制 tokio worker 线程数和 blocking 线程池上限
/// 防止 spawn_blocking 在锁争用时无限创建线程导致 CPU 膨胀
fn build_runtime() -> tokio::runtime::Runtime {
    // 运行时线程数可经 env 覆盖，默认沿用 2026-07-11 现场验证值（4 worker / 8 blocking）
    let worker_threads = std::env::var("MEMORIA_WORKER_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| (1..=32).contains(&n))
        .unwrap_or(4);
    let max_blocking_threads = std::env::var("MEMORIA_MAX_BLOCKING_THREADS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| (1..=256).contains(&n))
        .unwrap_or(8);
    if worker_threads != 4 || max_blocking_threads != 8 {
        eprintln!(
            "[Memoria] Runtime threads: worker={}, max_blocking={} (env override)",
            worker_threads, max_blocking_threads
        );
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(worker_threads)
        .max_blocking_threads(max_blocking_threads)
        .thread_name("memoria")
        .enable_all()
        .build()
        .expect("failed to build tokio runtime")
}

fn main() {
    // 启动分阶段计时起点（stdout 为 LineWriter，每行即时落 svc_mem_<日期>.log）
    let boot_start = std::time::Instant::now();
    // 联调：tracing 底板（与 agent-core 对齐：AGENT_CORE_LOG > RUST_LOG > 默认 info）
    init_tracing();

    // Phase A (OpenClaw 吸收): `memoria-server backup <create|verify|restore>` 子命令。
    // 必须在获取单写者锁之前分发，避免与运行实例双写同一数据库。
    let cli_args: Vec<String> = std::env::args().collect();
    if cli_args.len() >= 2 && cli_args[1] == "backup" {
        match backup::run_backup_cli(&cli_args[2..]) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("[Memoria][backup] ERROR: {}", e);
                std::process::exit(1);
            }
        }
    }

    // Open Ontologies 语义层骨架：`memoria-server ontology <materialize|status>`。
    // 同样在单写者锁之前分发（materialize 只跑外部进程 + 解析，不写 memoria 库；
    // 写回由 MCP/集成层显式调用，避免与运行实例竞态）。
    if cli_args.len() >= 2 && cli_args[1] == "ontology" {
        match memoria_core::ontology::run_ontology_cli(&cli_args[2..]) {
            Ok(out) => {
                println!("{}", out);
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("[Memoria][ontology] ERROR: {}", e);
                std::process::exit(1);
            }
        }
    }

    let runtime = build_runtime();
    // 启动分阶段计时：boot_init 覆盖 tracing 初始化/参数解析/运行时构建，锁单独成段。
    let db_path_for_lock =
        std::env::var("MEMORIA_DB_PATH").unwrap_or_else(|_| "data/memoria.db".to_string());
    let lock_path = single_writer_lock_path(&db_path_for_lock);
    let lock_start = std::time::Instant::now();
    let boot_init_ms = lock_start.duration_since(boot_start).as_millis();
    println!(
        "[Memoria] Boot: boot_init = {}ms (total {}ms)",
        boot_init_ms, boot_init_ms
    );
    // P0-4 单写者守卫：启动早期加锁，防止两个 memoria-server 实例并发写同一数据库（双写损坏）。
    let _single_writer_lock = match acquire_single_writer_lock(&db_path_for_lock) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("[Memoria][ERROR] {}", e);
            std::process::exit(1);
        }
    };
    let lock_done = std::time::Instant::now();
    println!(
        "[Memoria] Boot: single_writer_lock = {}ms (total {}ms)",
        lock_done.duration_since(lock_start).as_millis(),
        lock_done.duration_since(boot_start).as_millis()
    );
    runtime.block_on(async move {
    // 启动分阶段计时（续）：每阶段一行（阶段耗时 + 累计耗时）；健康检查同行附每项摘要。
    let mut boot_mark = lock_done;
    let mut boot_stage = |name: &str, detail: &str| {
        let now = std::time::Instant::now();
        let stage_ms = now.duration_since(boot_mark).as_millis();
        let total_ms = now.duration_since(boot_start).as_millis();
        boot_mark = now;
        if detail.is_empty() {
            println!(
                "[Memoria] Boot: {} = {}ms (total {}ms)",
                name, stage_ms, total_ms
            );
        } else {
            println!(
                "[Memoria] Boot: {} = {}ms (total {}ms) {}",
                name, stage_ms, total_ms, detail
            );
        }
    };
    // ── 诊断入口（默认关闭）──
    // 仅当以 `--features diag` 且 `RUSTFLAGS="--cfg tokio_unstable"` 编译时启用，
    // 通过 tokio-console 客户端（默认连 :6669）暴露任务级栈，定位 busy-loop。
    #[cfg(feature = "diag")]
    let _console_guard = console_subscriber::init();

    let db_path = db_path_for_lock;
    let auth_db_path = std::env::var("MEMORIA_AUTH_DB_PATH").unwrap_or_else(|_| {
        let p = std::path::Path::new(&db_path);
        p.parent().unwrap_or_else(|| std::path::Path::new("."))
            .join("audit.db")
            .to_string_lossy().to_string()
    });
    let backup_dir = std::env::var("MEMORIA_BACKUP_DIR").unwrap_or_else(|_| {
        let p = std::path::Path::new(&db_path);
        p.parent().unwrap_or_else(|| std::path::Path::new("."))
            .join("backups")
            .to_string_lossy().to_string()
    });
    let backup_interval_hours: u64 = std::env::var("MEMORIA_BACKUP_INTERVAL_HOURS")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(24);
    let port: u16 = std::env::var("MEMORIA_PORT")
        .ok().and_then(|s| s.parse().ok()).unwrap_or(9003);
    let host = std::env::var("MEMORIA_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    // P1（审查 2026-07-13）：禁止可预测的 timestamp 自动 key；未设置则拒绝启动。
    let admin_key = match std::env::var("MEMORIA_ADMIN_KEY") {
        Ok(k) if !k.trim().is_empty() => k,
        _ => {
            eprintln!(
                "[Memoria] FATAL: MEMORIA_ADMIN_KEY is required and must be non-empty.\n\
                 [Memoria] Set it in the environment or .env (see .env.example). Refusing to start."
            );
            std::process::exit(1);
        }
    };

    println!("[Memoria] v0.3.0 — standalone MCP server");
    println!("[Memoria] DB: {}", db_path);
    println!("[Memoria] Backup dir: {}", backup_dir);
    println!("[Memoria] Listen: {}:{}", host, port);
    // P0-2 修复：显式暴露到 0.0.0.0 / :: 时告警（远程须走反代 + TLS + auth）
    if is_exposed_bind(&host) {
        eprintln!("[Memoria][WARN] Binding to {} — service is exposed to the network. Use a reverse proxy + TLS + auth for remote access.", host);
    }
    boot_stage("config", "");

    let pool = storage::create_pool(&db_path, 16).expect("pool");
    storage::init_schema(&pool).expect("schema");
    storage::init_core_tables(&pool).expect("core tables");

    // P0: 迁移 — 添加 superseded_by 列
    storage::migrate_superseded_by(&pool).expect("migration: superseded_by");
    // P0+ 吸收 HMS: 添加 event_time 列（事件发生时点，与 valid_from 区分）
    storage::migrate_event_time(&pool).expect("migration: event_time");
    // P0: 迁移 — user_prefs 增加 namespace 列（跨租户隔离，B3 修复）
    storage::migrate_user_prefs_namespace(&pool).expect("migration: user_prefs namespace");
    // 暗知识层 A1: dream_state 升级为 (phase, namespace) 复合 PK + cursor_ts 幂等游标
    storage::migrate_dream_state_ns(&pool).expect("migration: dream_state namespace");
    // P1-5: 三表补充 valid_from/valid_to 列（轻量时序真值 / as_of 查询）
    storage::migrate_temporal(&pool).expect("migration: temporal columns");
    // PR1（Phase B 前置）：memories 增加 actor/memory_type/parent_id/raw_ref 提取元数据列
    storage::migrate_extract_fields(&pool).expect("migration: extract fields");
    storage::migrate_evolution(&pool).expect("migration: evolution");
    // WeKnora 吸收 P1：topic_key（NormalizedKey 主题收敛）+ confirm_status（确认状态机）
    storage::migrate_phasea_p1(&pool).expect("migration: phasea p1");
    // P0/P1: memory_relations CHECK 扩展 updates|extends|derives
    storage::migrate_memory_relation_types(&pool).expect("migration: relation types");
    // 全文索引与同步触发器随 MEMORIA_FTS_TOKENIZE 对齐（一个事务）：开关开 → 切词版索引与
    // 触发器（首次整体重建）；开关关 → 原文索引与旧版触发器（曾开过则整体重建回去）。
    storage::sync_fts_index(&pool).expect("migration: fts index sync");
    // P2-2: 配额计数表（滥用防护，按 ns 限额）
    memoria_core::quota::init_quota_table(&pool).expect("init quota table");
    boot_stage("schema_migrations", "");

    println!("[Memoria] Auth DB: {}", auth_db_path);
    let auth_pool = storage::create_pool(&auth_db_path, 16).expect("auth pool");
    // P0 修复：auth_pool 此前仅调 init_auth_tables，漏掉 init_schema 的 WAL/busy_timeout PRAGMA，
    // 导致 rollback-journal 模式下写操作（register_agent / audit_log）与并发读争用写锁，
    // 且 connection_timeout 等待连接形成 ~20s 卡顿。补 WAL + busy_timeout=5000。
    storage::init_schema(&auth_pool).expect("auth schema (WAL/busy_timeout)");
    auth::init_auth_tables(&auth_pool).expect("auth tables");

    // Bootstrap default admin with known key
    let _ = auth::register_agent(&auth_pool, "admin", "Administrator", &["*"], "admin");
    // Override admin's badge_token with the raw admin_key (authenticate compares directly)
    if let Ok(conn) = auth_pool.get() {
        let _ = conn.execute(
            "UPDATE agent_registry SET badge_token = ? WHERE agent_id = 'admin'",
            rusqlite::params![admin_key],
        );
    }

    // Register default agent and make its badge_token known
    match auth::register_agent(&auth_pool, "default", "Default Agent", &["default"], "read_write") {
        Ok(badge) => {
            let token = &badge.badge_token;
            if !token.is_empty() {
                use std::io::Write;
                // P1-⑤ 修复：release 构建不回显任何 token 片段，仅在 debug 构建打印前缀供本地排错
                #[cfg(debug_assertions)]
                {
                    let end = 16.min(token.len());
                    let _ = writeln!(std::io::stderr(), "[Memoria] Default agent token: {}...", &token[..end]);
                }
                #[cfg(not(debug_assertions))]
                {
                    let _ = writeln!(std::io::stderr(), "[Memoria] Default agent 'default' registered (token omitted in release build)");
                }
            }
        }
        Err(e) => {
            use std::io::Write;
            let _ = writeln!(std::io::stderr(), "[Memoria] Default agent registration failed: {}", e);
        }
    }
    boot_stage("auth_db_init", "");

    let vec_path = std::path::Path::new(&db_path)
        .parent().unwrap_or_else(|| std::path::Path::new("."))
        .join("vector_index").join("hnsw_vectors");
    // 加载 HNSW 索引；损坏/无法加载 → 软失败回退空索引（语义检索降级），不 panic
    let (hnsw, hnsw_status) = if HnswIndex::exists(&vec_path) {
        match HnswIndex::load(&vec_path) {
            Ok(h) => (h, "ok"),
            Err(e) => {
                eprintln!(
                    "[Memoria] WARN: HNSW 索引损坏/无法加载 ({}); 回退空索引, 语义检索降级",
                    e
                );
                (HnswIndex::new(), "corrupted")
            }
        }
    } else {
        (HnswIndex::new(), "uninitialized")
    };
    // ef_search：默认 128（相比原 50 召回候选更多、精度↑；42k 向量下检索仍快）。
    // 可用环境变量 MEMORIA_EF_SEARCH 临时覆盖，免重编译。
    // 解析走 persist::resolve_ef_search 收口（与 lib.rs 的 MemoriaEngine 共用，防入口分叉）。
    let ef_search = memoria_core::vector::persist::resolve_ef_search();
    hnsw.set_ef_search(ef_search);
    println!("[Memoria] HNSW ef_search = {}", ef_search);
    // P1-3：以 memory_vectors 持久表为权威源重建 HNSW（.bin 仅作可选快取）
    if let Err(e) = memoria_core::vector::persist::rebuild_hnsw_from_store(&pool, &hnsw) {
        eprintln!("[Memoria] WARN: HNSW rebuild from memory_vectors: {}", e);
    }
    println!("[Memoria] HNSW vectors: {}", hnsw.len());
    boot_stage("content_hnsw_rebuild", "");

    // V1（2026-08-12）：HyPE 假设问句索引（独立实例，memory_hype_vectors 为权威源）。
    // 与 lib.rs 的 MemoriaEngine 路径共用 build_hype_hnsw_or_default 收口
    // （build + 软降级 + WARN 单一实现，两入口只差日志流）。
    // 计数**恒打印**（0 也打）。#R42：count=0 无法区分"未启用（空表）"与"重建失败
    // （数据损坏）"——后者以构建时的 WARN 行为准（见 build_hype_hnsw_or_default）。
    let (hype_hnsw, hype_count) =
        memoria_core::vector::persist::build_hype_hnsw_or_default(&pool, ef_search);
    println!("[Memoria] HYPE HNSW vectors: {}", hype_count);
    boot_stage("hype_hnsw_rebuild", "");

    // ── P0: 启动健康检查 ──
    println!("[Memoria] Running startup health check...");
    let emb_url = std::env::var("MEMORIA_EMBEDDING_URL").unwrap_or_default();
    // 启动路径用 quick_check（全量 integrity_check 由每日备份负责）
    let report = health::run_startup_health_check(
        &pool,
        &auth_pool,
        &hnsw,
        &db_path,
        hnsw_status,
        &emb_url,
    );
    let checks_detail: String = report
        .hard_checks
        .iter()
        .chain(report.soft_checks.iter())
        .map(|c| format!("{}={}:{}ms", c.name, c.status, c.duration_ms))
        .collect::<Vec<_>>()
        .join(" ");
    boot_stage(
        "startup_health_check",
        &format!("checks: {}", checks_detail),
    );
    match report.overall.as_str() {
        "pass" => println!("[Memoria] Health check: PASS (all checks OK)"),
        "degraded" => {
            println!("[Memoria] Health check: DEGRADED — some soft checks failed:");
            for c in report.soft_checks.iter().filter(|c| c.status != "pass") {
                println!("  ⚠ {} — {} ({})", c.name, c.message, c.status);
            }
        }
        "fail" => {
            eprintln!("[Memoria] Health check: HARD FAIL — refusing to start:");
            for c in report.hard_checks.iter().filter(|c| c.status == "fail") {
                eprintln!("  ✗ {} — {} ({})", c.name, c.message, c.status);
            }
            std::process::exit(1);
        }
        _ => {}
    }

    // P2-12：审计有界通道 + 异步落库 worker（背压，满则丢弃单条）
    let audit_capacity: usize = std::env::var("MEMORIA_AUDIT_CHANNEL_CAPACITY")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1024);
    let (audit_tx, audit_rx) = tokio::sync::mpsc::channel(audit_capacity);
    mcp_server::spawn_audit_worker(auth_pool.clone(), audit_rx);

    let state = Arc::new(AppState {
        pool,
        auth_pool,
        hnsw: Arc::new(hnsw),
        hype_hnsw: Arc::new(hype_hnsw),
        hnsw_status: hnsw_status.to_string(),
        query_cache: Arc::new(memoria_core::vector::QueryCache::new()),
        admin_key,
        bridge_url: std::env::var("MEMORIA_BRIDGE_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:9000/mcp".to_string()),
        // P3-0: 查询时嵌入服务地址。空 = 禁用语义搜索（仅 FTS5+temporal+importance+category）。
        // 默认启用本地嵌入服务（embed_server.py @ 127.0.0.1:8777），让 HNSW 语义检索开箱即用；
        // 显式设为空字符串可关闭（语义信号优雅降级为跳过）。
        embedding_url: std::env::var("MEMORIA_EMBEDDING_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8777/embed".to_string()),
        http_client: reqwest::Client::new(),
        // P1 写入整合（mem0 式）：默认空 = 关闭（哑存储原则不破）。配置后 remember 走 LLM 判定。
        consolidation_url: std::env::var("MEMORIA_CONSOLIDATION_URL").unwrap_or_default(),
        consolidation_model: std::env::var("MEMORIA_CONSOLIDATION_MODEL")
            .unwrap_or_else(|_| "qwen3.8-flash".to_string()),
        consolidation_key: std::env::var("MEMORIA_CONSOLIDATION_API_KEY").unwrap_or_default(),
        // P2 时序图谱 sidecar（Kuzu）
        graph_url: std::env::var("MEMORIA_GRAPH_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8779".to_string()),
        db_path: db_path.clone(),
        backup_dir: backup_dir.clone(),
        vec_index_path: vec_path.to_string_lossy().to_string(),
        auth_db_path: auth_db_path.clone(),
        audit_tx,
    });

    // 0.5.8：HNSW 可达性自检在后台进行，不阻塞启动与服务。
    // 固定种子的 hnsw_rs 层级抽样随插入顺序变化，邻居表满时会挤掉远点（无入边），
    // 审计把这类向量登记进精确兜底通道；审计完成前的短窗口内它们仍搜不到。
    // 配置取索引构造期 env 快照（不重读 env）；spawn 失败或线程 panic 都落 AuditStatus::Failed。
    let audit_cfg = state.hnsw.audit_config();
    if audit_cfg.enabled {
        let content_hnsw = state.hnsw.clone();
        let hype_hnsw = state.hype_hnsw.clone();
        let launched = std::thread::Builder::new()
            .name("hnsw-reach-audit".into())
            .spawn(move || {
                // N2：两段各自 catch_unwind，HyPE 段 panic 只置 hype_hnsw 为 Failed，
                // 不覆写已完成的内容索引状态；每段 println! 也在其自身 catch 范围内。
                let content = content_hnsw.clone();
                run_audit_stage(&content_hnsw, "HNSW", move || {
                    let a = content.audit_reachability_default();
                    println!(
                        "[Memoria] HNSW reachability audit: checked={} probe_misses={} unreachable={} probe_ef={} confirm_ef={} elapsed_ms={}",
                        a.checked, a.probe_misses, a.unreachable,
                        audit_cfg.probe_ef, audit_cfg.confirm_ef, a.elapsed_ms
                    );
                });
                if hype_hnsw.len() > 0 {
                    let hype = hype_hnsw.clone();
                    run_audit_stage(&hype_hnsw, "HYPE", move || {
                        let b = hype.audit_reachability_default();
                        println!(
                            "[Memoria] HYPE HNSW reachability audit: checked={} probe_misses={} unreachable={} probe_ef={} confirm_ef={} elapsed_ms={}",
                            b.checked, b.probe_misses, b.unreachable,
                            audit_cfg.probe_ef, audit_cfg.confirm_ef, b.elapsed_ms
                        );
                    });
                }
            });
        if let Err(e) = launched {
            state.hnsw.audit_failed(&format!("audit thread spawn failed: {e}"));
        }
    }

    let mut app = mcp_server::build_app(state.clone());

    // ── Web API 路由（替换 Python /stats /graph /decay_timeline）──
    {
        let doc_dir = memoria_core::document::resolve_doc_root(&db_path);
        let ws = Arc::new(web_api::WebApiState {
            pool: state.pool.clone(),
            auth_pool: state.auth_pool.clone(),
            doc_dir,
            // P0-1（2026-10-13）：与 AppState 同源——上传文档事后嵌的语义索引 + 嵌入通道
            hnsw: state.hnsw.clone(),
            embedding_url: state.embedding_url.clone(),
            http_client: state.http_client.clone(),
        });
        app = app.merge(web_api::build_web_api_routes(ws));
    }

    // ── Web UI 静态文件 ──
    let web_dir = std::env::var("MEMORIA_WEB_DIR").unwrap_or_else(|_| {
        let base = std::path::Path::new(&db_path)
            .parent().and_then(|p| p.parent())
            .unwrap_or_else(|| std::path::Path::new("."));
        base.join("web").to_string_lossy().to_string()
    });
    if std::path::Path::new(&web_dir).exists() {
        let serve_dir = ServeDir::new(&web_dir).append_index_html_on_directories(true);
        app = app.nest_service("/app", serve_dir);
        println!("[Memoria] Web UI: {} → /app", web_dir);
    } else {
        println!("[Memoria] Web UI not found at {}", web_dir);
    }

    // ── 会话文件监听（替换 Capture Proxy） ──
    let watch_pool = state.pool.clone();
    tokio::spawn(async move {
        memoria_core::session_watcher::watch_sessions_loop(watch_pool).await;
    });

    // ── P0: 自动备份定时任务 ──
    let backup_pool = state.pool.clone();
    let backup_db_path = db_path.clone();
    let backup_dir_clone = backup_dir.clone();
    let backup_vec_path = vec_path.to_string_lossy().to_string();
    let backup_auth_path = auth_db_path.clone();
    tokio::spawn(async move {
        // 启动后先等 60 秒，让服务稳定
        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
        // 首次备份
        match backup::perform_backup(
            &backup_pool,
            &backup_db_path,
            &backup_dir_clone,
            Some(&backup_vec_path),
            Some(&backup_auth_path),
        ) {
            Ok(r) => println!(
                "[Memoria] Auto-backup: {} ({} MB, integrity={}, deleted={}, tier={}, audit={})",
                r.backup_path,
                r.db_size_bytes / 1048576,
                r.integrity_ok,
                r.rotation_deleted,
                r.tier,
                r.audit_backed_up
            ),
            Err(e) => eprintln!("[Memoria] Auto-backup FAILED: {}", e),
        }
        // 定时循环
        let interval = std::time::Duration::from_secs(backup_interval_hours * 3600);
        loop {
            tokio::time::sleep(interval).await;
            match backup::perform_backup(
                &backup_pool,
                &backup_db_path,
                &backup_dir_clone,
                Some(&backup_vec_path),
                Some(&backup_auth_path),
            ) {
                Ok(r) => println!(
                    "[Memoria] Auto-backup: {} ({} MB, integrity={}, deleted={}, tier={}, audit={})",
                    r.backup_path,
                    r.db_size_bytes / 1048576,
                    r.integrity_ok,
                    r.rotation_deleted,
                    r.tier,
                    r.audit_backed_up
                ),
                Err(e) => eprintln!("[Memoria] Auto-backup FAILED: {}", e),
            }
        }
    });

    // ── G2（HY3 硬门）：自动演化定时触发（每6小时 drain 最积压命名空间）──
    let evolve_pool = state.pool.clone();
    tokio::spawn(async move {
        let interval = std::time::Duration::from_secs(6 * 3600);
        loop {
            tokio::time::sleep(interval).await;
            if let Some(ns) = memoria_core::tools::evolve::most_backlogged_namespace(&evolve_pool) {
                match memoria_core::tools::evolve::evolve_memory_auto(&evolve_pool, &ns, 500) {
                    Ok(v) => println!("[Memoria] Auto-evolve({}): {}", ns, v),
                    Err(e) => eprintln!("[Memoria] Auto-evolve FAILED: {}", e),
                }
            }
        }
    });

    // ── P1-1: 审计日志定时清理（每6小时）──
    let cleanup_auth_pool = state.auth_pool.clone();
    tokio::spawn(async move {
        let interval = std::time::Duration::from_secs(6 * 3600);
        loop {
            tokio::time::sleep(interval).await;
            if let Ok(conn) = cleanup_auth_pool.get() {
                // 调用 auth 模块的清理函数
                // cleanup_stale_tables 是私有函数，通过 audit_log 间接触发
                // 这里直接执行 SQL 清理
                let now = chrono::Local::now();
                let cutoff = now - chrono::Duration::days(90);
                let cutoff_week = format!("{}W{:02}", cutoff.format("%G"), cutoff.iso_week().week());
                let tables: Vec<String> = conn
                    .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'audit_log_%'")
                    .and_then(|mut stmt| {
                        stmt.query_map([], |row| row.get::<_, String>(0))
                            .map(|rows| rows.filter_map(|r| r.ok()).collect())
                    })
                    .unwrap_or_default();
                let mut dropped = 0;
                for table in &tables {
                    let week_str = table.trim_start_matches("audit_log_");
                    if week_str <= cutoff_week.as_str() {
                        let _ = conn.execute(&format!("DROP TABLE IF EXISTS {}", table), []);
                        dropped += 1;
                    }
                }
                if dropped > 0 {
                    println!("[Memoria] Audit cleanup: dropped {} partitions (>90 days)", dropped);
                }
            }
        }
    });

    boot_stage("app_build", "");
    let addr = format!("{}:{}", host, port);
    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    boot_stage("bind_listen", "");
    println!(
        "[Memoria] Boot: total startup = {}ms",
        boot_start.elapsed().as_millis()
    );
    println!("[Memoria] Ready on {}", addr);
    axum::serve(listener, app).await.unwrap();
    }); // block_on
    // P0-4：优雅退出时移除单写者锁文件；进程崩溃残留的锁由下次启动的存活检测接管。
    let _ = std::fs::remove_file(&lock_path);
}

// ── P0-2 辅助函数（纯逻辑，便于单测）──

/// P0-2：判断监听地址是否暴露到所有网络接口。
pub fn is_exposed_bind(host: &str) -> bool {
    host == "0.0.0.0" || host == "::" || host == "[::]"
}

/// P0-2：自动生成的 admin key 写入本地受控文件（仅本次启动可查，不回显任何片段）。
/// 返回写入路径。Unix 下设为 0600；Windows 下仅写入数据目录（ACL 模型不同）。
pub fn write_auto_admin_key(db_path: &str, key: &str) -> std::io::Result<std::path::PathBuf> {
    let key_path = std::path::Path::new(db_path)
        .parent()
        .map(|p| p.join("admin_key.secret"))
        .unwrap_or_else(|| std::path::PathBuf::from("admin_key.secret"));
    std::fs::write(&key_path, key)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(key_path)
}

// ── P0-4 单写者守卫（纯 std，零新依赖）──

/// P0-4：返回单写者锁文件路径（与数据库同目录，名为 memoria.pid）。
pub fn single_writer_lock_path(db_path: &str) -> std::path::PathBuf {
    std::path::Path::new(db_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."))
        .join("memoria.pid")
}

/// P0-4：获取单写者锁。成功返回持有锁文件的 File（main 退出时删文件）；
/// 若已有存活实例持有锁，则返回 Err 拒绝启动，避免双写同一数据库。
pub fn acquire_single_writer_lock(db_path: &str) -> Result<std::fs::File, String> {
    let lock_path = single_writer_lock_path(db_path);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&lock_path)
    {
        Ok(mut f) => {
            write_pid(&mut f)?;
            Ok(f)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if let Some(old_pid) = read_pid(&lock_path) {
                if is_process_alive(old_pid) {
                    return Err(format!(
                        "Memoria 已在运行（pid {}）。拒绝启动第二个写者以避免双写同一数据库。\
                        如需强制，请先停止旧进程或删除锁文件：{}",
                        old_pid,
                        lock_path.display()
                    ));
                }
                // 残留锁（旧进程已退出）：接管
                let _ = std::fs::remove_file(&lock_path);
                match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                {
                    Ok(mut f) => {
                        write_pid(&mut f)?;
                        eprintln!(
                            "[Memoria][WARN] 检测到残留锁文件（pid {} 已退出），已接管。",
                            old_pid
                        );
                        Ok(f)
                    }
                    Err(e2) => Err(format!("无法接管锁文件 {}: {}", lock_path.display(), e2)),
                }
            } else {
                // 无法解析旧 PID：强制重建
                let _ = std::fs::remove_file(&lock_path);
                let mut f = std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&lock_path)
                    .map_err(|e| format!("无法创建锁文件 {}: {}", lock_path.display(), e))?;
                write_pid(&mut f)?;
                Ok(f)
            }
        }
        Err(e) => Err(format!("无法创建锁文件 {}: {}", lock_path.display(), e)),
    }
}

fn write_pid(f: &mut std::fs::File) -> Result<(), String> {
    use std::io::Write;
    f.write_all(format!("{}", std::process::id()).as_bytes())
        .map_err(|e| format!("写入 PID 到锁文件失败: {}", e))?;
    f.flush().map_err(|e| format!("flush 锁文件失败: {}", e))
}

fn read_pid(lock_path: &std::path::Path) -> Option<u32> {
    std::fs::read_to_string(lock_path)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(target_os = "linux")]
fn is_process_alive(pid: u32) -> bool {
    std::path::Path::new(&format!("/proc/{}", pid)).exists()
}

/// macOS / BSD 无 /proc；用 `kill -0` 探测（EPERM 也算存活）。
#[cfg(all(unix, not(target_os = "linux")))]
fn is_process_alive(pid: u32) -> bool {
    use std::process::{Command, Stdio};
    match Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
    {
        Ok(s) => s.success(),
        // 无法判定时保守认为存活（拒绝接管）
        Err(_) => true,
    }
}

#[cfg(windows)]
fn is_process_alive(pid: u32) -> bool {
    use std::process::Command;
    if let Ok(out) = Command::new("tasklist")
        .args(["/FI", &format!("PID eq {}", pid), "/NH", "/FO", "CSV"])
        .output()
    {
        // 命中时 CSV 行含该 PID；未命中时输出 "INFO: No tasks..."
        return String::from_utf8_lossy(&out.stdout).contains(&pid.to_string());
    }
    // 无法判定时保守认为存活（拒绝接管，避免误杀健康进程）
    true
}

/// N2：单个审计段的 panic 隔离——只把该段所属索引置 Failed，避免覆写其它索引状态。
fn run_audit_stage<F: FnOnce()>(
    index: &std::sync::Arc<memoria_core::vector::HnswIndex>,
    stage: &str,
    f: F,
) {
    if let Err(p) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        let msg = match p.downcast_ref::<&str>() {
            Some(s) => (*s).to_string(),
            None => match p.downcast_ref::<String>() {
                Some(s) => s.clone(),
                None => "unknown panic".to_string(),
            },
        };
        index.audit_failed(&format!("{stage} audit thread panicked: {msg}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_exposed_bind() {
        assert!(is_exposed_bind("0.0.0.0"));
        assert!(is_exposed_bind("::"));
        assert!(is_exposed_bind("[::]"));
        assert!(!is_exposed_bind("127.0.0.1"));
        assert!(!is_exposed_bind("localhost"));
        assert!(!is_exposed_bind("192.168.1.10"));
    }

    #[test]
    fn test_write_auto_admin_key() {
        let dir = std::env::temp_dir().join(format!("memoria_p02_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("test.db");
        let key = "mem-admin-deadbeefcafe0000";
        let p = write_auto_admin_key(db.to_str().unwrap(), key).unwrap();
        assert_eq!(std::fs::read_to_string(&p).unwrap(), key);
        let _ = std::fs::remove_file(&p);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_single_writer_lock_path() {
        let p = single_writer_lock_path("data/memoria.db");
        assert_eq!(p.file_name().unwrap(), "memoria.pid");
        let p2 = single_writer_lock_path("/abs/path/memoria.db");
        assert_eq!(p2.file_name().unwrap(), "memoria.pid");
    }

    #[test]
    fn test_second_writer_refused_when_alive() {
        let dir = std::env::temp_dir().join(format!("memoria_lock_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let db = dir.join("memoria.db");
        let db_s = db.to_str().unwrap().to_string();
        let f1 = acquire_single_writer_lock(&db_s).expect("first writer should acquire lock");
        // 第二个写者持有相同（存活）PID，应被拒绝
        let res = acquire_single_writer_lock(&db_s);
        assert!(
            res.is_err(),
            "second writer must be refused while first is alive"
        );
        drop(f1);
        let _ = std::fs::remove_file(single_writer_lock_path(&db_s));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// N2：HyPE 审计段 panic 只能把 hype 索引置 Failed，不得覆写已 Done 的内容索引。
    #[test]
    fn test_hype_audit_panic_does_not_overwrite_content_status() {
        use memoria_core::vector::hnsw::AuditStatus;
        use memoria_core::vector::HnswIndex;
        let content = std::sync::Arc::new(HnswIndex::new());
        let hype = std::sync::Arc::new(HnswIndex::new());
        let _ = content.audit_reachability_default();
        assert!(matches!(content.audit_status(), AuditStatus::Done(_)));

        run_audit_stage(&hype, "HYPE", || panic!("hype boom"));
        assert!(
            matches!(content.audit_status(), AuditStatus::Done(_)),
            "内容索引状态被 HyPE panic 覆写: {:?}",
            content.audit_status()
        );
        assert!(
            matches!(hype.audit_status(), AuditStatus::Failed(ref e) if e.contains("hype boom")),
            "HyPE 索引应置 Failed: {:?}",
            hype.audit_status()
        );
    }
}
