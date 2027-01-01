//! HNSW vector index with save/load via flat vector store.
//!
//! Since hnsw_rs has lifetime constraints that complicate serde,
//! we save vectors as a flat binary file and rebuild the HNSW
//! graph on load. For ~10k dim vectors this takes ~1-2s.

use hnsw_rs::hnsw::Hnsw;
use hnsw_rs::prelude::*;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, RwLock};
use std::time::Instant;

pub const DIM: usize = 1024;
const DEFAULT_M: usize = 16;
const DEFAULT_EF_C: usize = 200;
const DEFAULT_EF_S: usize = 128;
const MAX_CAPACITY: usize = 1_000_000;

/// A vector entry: String ID + dim embedding.
#[derive(Debug, Clone)]
pub struct VectorEntry {
    pub id: String,
    pub vector: Vec<f32>,
}

/// 一次全量可达性自检的结果。
#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct ReachAudit {
    pub checked: usize,
    pub probe_misses: usize,
    pub unreachable: usize,
    pub elapsed_ms: u64,
}

/// 审计状态机：NotRun | Running | Done(ReachAudit)。
#[derive(Debug, Clone)]
pub enum AuditStatus {
    NotRun,
    Running,
    Done(ReachAudit),
    Failed(String),
}

impl AuditStatus {
    pub fn phase(&self) -> &'static str {
        match self {
            Self::NotRun => "not_run",
            Self::Running => "running",
            Self::Done(_) => "done",
            Self::Failed(_) => "failed",
        }
    }

    pub fn metrics(&self) -> ReachAudit {
        match self {
            Self::Done(a) => *a,
            _ => ReachAudit::default(),
        }
    }

    /// /health 用固定字段结构（status/checked/probe_misses/unreachable/elapsed_ms）；
    /// `error` 键**仅**在 `Failed` 时出现——`mcp_server.rs` 的 dispatch 审计用
    /// `!text.contains("\"error\"")` 判 allowed，成功路径带 `"error":null` 会污染拒绝审计。
    pub fn health_json(&self) -> serde_json::Value {
        let m = self.metrics();
        let mut obj = serde_json::json!({
            "status": self.phase(),
            "checked": m.checked,
            "probe_misses": m.probe_misses,
            "unreachable": m.unreachable,
            "elapsed_ms": m.elapsed_ms,
        });
        if let Self::Failed(e) = self {
            obj.as_object_mut()
                .expect("health_json object")
                .insert("error".into(), serde_json::Value::String(e.clone()));
        }
        obj
    }
}

/// Thread-safe HNSW index with ID mapping and disk persistence.
///
/// **全局锁序（所有方法必须遵守，杜绝读写锁环等待死锁）**：
/// `inner → id_map → id_to_seq → vectors → fallback → audit_state`。
/// `ef_search` 独立使用，不与上述任何锁嵌套；`audit_guard` 只串行化全量审计，
/// 在触达链内任何锁之前获取，不参与锁环。
pub struct HnswIndex {
    inner: RwLock<Hnsw<'static, f32, DistCosine>>,
    id_map: RwLock<Vec<String>>,
    id_to_seq: RwLock<HashMap<String, usize>>,
    ef_search: RwLock<usize>,
    /// All vectors saved for rebuild on load
    vectors: RwLock<Vec<VectorEntry>>,
    /// 精确兜底通道：图不可达的向量（按 id 去重）。
    fallback: RwLock<Vec<VectorEntry>>,
    /// 审计状态（供 /health 读）；按锁序位于最后。
    audit_state: RwLock<AuditStatus>,
    /// 全量审计互斥：两次 audit_reachability 串行，避免互相覆盖兜底。
    audit_guard: Mutex<()>,
    /// 构造期解析一次的审计配置（env 边界）；运行期不重读 env。
    audit_config: super::persist::ReachAuditConfig,
}

/// 与 anndists 0.1.5 `DistCosine` 同一公式：f32 乘积转 f64 累加，
/// `1 - dot / (|a|·|b|)` 负数钳到 0，零向量距离记 0。
/// 兜底通道必须与图搜索用同一距离公式，否则合并排序会失真。
fn cosine_distance(a: &[f32], b: &[f32]) -> f32 {
    let (dot, na, nb) = a.iter().zip(b.iter()).fold(
        (0.0f64, 0.0f64, 0.0f64),
        |(d, x, y), (&p, &q)| {
            (
                d + (p * q) as f64,
                x + (p * p) as f64,
                y + (q * q) as f64,
            )
        },
    );
    if na > 0.0 && nb > 0.0 {
        (1.0 - dot / (na * nb).sqrt()).max(0.0) as f32
    } else {
        0.0
    }
}

fn is_self_hit(results: &[(String, f32)], id: &str) -> bool {
    results
        .first()
        .map(|(hit_id, _)| hit_id == id)
        .unwrap_or(false)
}

// SAFETY (P2-9): `HnswIndex` 的所有字段都包裹在 `RwLock` 内
// （inner, id_map, id_to_seq, ef_search, vectors, fallback, audit_state），
// 对内部的访问一律经由 `RwLock` 的独占/共享锁进行，不存在跨线程数据竞争。
// 被包裹的 `Hnsw<'static, f32, DistCosine>` 本身不要求 `Send`/`Sync`，
// 但本类型的并发安全性完全由上述 `RwLock` 保证，因此可安全显式实现 `Send` + `Sync`。
unsafe impl Send for HnswIndex {}
unsafe impl Sync for HnswIndex {}

impl HnswIndex {
    pub fn new() -> Self {
        let hnsw =
            Hnsw::<f32, DistCosine>::new(DEFAULT_M, MAX_CAPACITY, 16, DEFAULT_EF_C, DistCosine);
        Self {
            inner: RwLock::new(hnsw),
            id_map: RwLock::new(Vec::new()),
            id_to_seq: RwLock::new(HashMap::new()),
            ef_search: RwLock::new(DEFAULT_EF_S),
            vectors: RwLock::new(Vec::new()),
            fallback: RwLock::new(Vec::new()),
            audit_state: RwLock::new(AuditStatus::NotRun),
            audit_guard: Mutex::new(()),
            audit_config: super::persist::resolve_reach_audit_config(),
        }
    }

    /// 构造期解析一次的审计配置（供启动日志与手动重跑使用）。
    pub fn audit_config(&self) -> super::persist::ReachAuditConfig {
        self.audit_config
    }

    /// 用构造期配置跑一次审计；`enabled=false` 时不跑、状态保持 NotRun，不重读 env。
    pub fn audit_reachability_default(&self) -> ReachAudit {
        let cfg = self.audit_config;
        if !cfg.enabled {
            return ReachAudit::default();
        }
        self.audit_reachability(cfg.probe_ef, cfg.confirm_ef, cfg.threads)
    }

    /// 审计中止：如实落 `AuditStatus::Failed` 并 WARN，不改 fallback。
    pub fn audit_failed(&self, reason: &str) {
        if let Ok(mut st) = self.audit_state.write() {
            *st = AuditStatus::Failed(reason.to_string());
        }
        eprintln!("[Memoria] WARN: HNSW reachability audit aborted: {reason}");
    }

    /// 兜底条目数（供 /health 与测试观测）。
    pub fn fallback_len(&self) -> usize {
        self.fallback.read().map(|f| f.len()).unwrap_or(0)
    }

    /// 当前审计状态。
    pub fn audit_status(&self) -> AuditStatus {
        self.audit_state
            .read()
            .map(|s| s.clone())
            .unwrap_or(AuditStatus::NotRun)
    }

    /// /health JSON 片段。
    pub fn audit_health(&self) -> serde_json::Value {
        self.audit_status().health_json()
    }

    /// 全量自检索可达性审计：probe_ef 快筛，未命中再用 confirm_ef（生产宽度 2048）复核；
    /// 结果**整体替换** fallback（不是追加，重复审计收敛）。
    ///
    /// `vectors` 按 128 条分片短暂持读锁克隆，避免审计期间阻塞 `add()`；
    /// 搜索只用 `inner`/`id_map` 读锁（hnsw_rs 的 search 是 `&self` 且并发安全），
    /// 绝不在持有任何写锁时搜索。审计期间并发 `add()` 新登记的兜底条目按 id 保留。
    pub fn audit_reachability(
        &self,
        probe_ef: usize,
        confirm_ef: usize,
        threads: usize,
    ) -> ReachAudit {
        let start = Instant::now();
        // 两次审计串行；guard 在触达链内任何锁之前获取。
        let _guard = match self.audit_guard.lock() {
            Ok(g) => g,
            Err(e) => {
                self.audit_failed(&format!("audit_guard poisoned: {e}"));
                return ReachAudit::default();
            }
        };
        let mut abort: Option<String> = None;
        match self.audit_state.write() {
            Ok(mut st) => *st = AuditStatus::Running,
            Err(e) => {
                // N7：audit_state 写失败不得静默
                eprintln!(
                    "[Memoria] WARN: HNSW reachability audit: audit_state write failed: {e}"
                );
            }
        }
        // N7：直接读 vectors 判长度；锁中毒时走 abort → Failed，
        // 不能像 self.len() 那样把中毒吞成 0 并写出 Done(checked:0)。
        let n = match self.vectors.read() {
            Ok(v) => v.len(),
            Err(e) => {
                abort = Some(format!("vectors read: {e}"));
                0
            }
        };
        let mut unreachable: Vec<VectorEntry> = Vec::new();
        let mut snapshot_ids: HashSet<String> = HashSet::new();
        let mut probe_misses = 0usize;

        if n > 0 && abort.is_none() {
            const CHUNK: usize = 128;
            let next = AtomicUsize::new(0);
            let workers = threads.max(1);
            let parts: Result<Vec<_>, String> = std::thread::scope(|scope| {
                let handles: Vec<_> = (0..workers)
                    .map(|_| {
                        scope.spawn(|| -> Result<(usize, Vec<VectorEntry>, Vec<String>), String> {
                            let mut misses = 0usize;
                            let mut local: Vec<VectorEntry> = Vec::new();
                            let mut ids: Vec<String> = Vec::new();
                            loop {
                                let begin = next.fetch_add(CHUNK, Ordering::Relaxed);
                                if begin >= n {
                                    break;
                                }
                                let end = (begin + CHUNK).min(n);
                                let chunk: Vec<VectorEntry> = self
                                    .vectors
                                    .read()
                                    .map_err(|e| format!("vectors read: {e}"))?[begin..end]
                                    .to_vec();
                                for e in chunk {
                                    ids.push(e.id.clone());
                                    let probe = self
                                        .search_graph(&e.vector, 1, probe_ef)
                                        .map_err(|err| format!("probe {}: {err}", e.id))?;
                                    if !is_self_hit(&probe, &e.id) {
                                        misses += 1;
                                        let confirm = self
                                            .search_graph(&e.vector, 1, confirm_ef)
                                            .map_err(|err| format!("confirm {}: {err}", e.id))?;
                                        if !is_self_hit(&confirm, &e.id) {
                                            local.push(e);
                                        }
                                    }
                                }
                            }
                            Ok((misses, local, ids))
                        })
                    })
                    .collect();
                let mut out = Vec::with_capacity(workers);
                for h in handles {
                    match h.join() {
                        Ok(Ok(p)) => out.push(p),
                        Ok(Err(e)) => return Err(e),
                        Err(_) => return Err("audit worker panicked".to_string()),
                    }
                }
                Ok(out)
            });
            match parts {
                Ok(parts) => {
                    for (misses, local, ids) in parts {
                        probe_misses += misses;
                        unreachable.extend(local);
                        snapshot_ids.extend(ids);
                    }
                }
                Err(e) => abort = Some(e),
            }
        }

        // 单次 fallback.write() 内原子完成「过滤旧值 + 合并新不可达 + 按 id 去重」，
        // 消灭 read 释放 → write 获取之间 self_check_new_entries 追加被抹掉的窗口。
        // 保留审计开始后由 add() 新登记的条目（其 id 不在本次快照中）。
        if abort.is_none() {
            let mut fresh: Vec<VectorEntry> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for e in unreachable {
                if seen.insert(e.id.clone()) {
                    fresh.push(e);
                }
            }
            match self.fallback.write() {
                Ok(mut fb) => {
                    for e in fb.iter() {
                        if !snapshot_ids.contains(&e.id) && seen.insert(e.id.clone()) {
                            fresh.push(e.clone());
                        }
                    }
                    *fb = fresh;
                    let unreachable_count = fb.len();
                    if n >= 1000 && unreachable_count * 100 > n * 5 {
                        eprintln!(
                            "[Memoria] WARN: HNSW reachability audit: {}/{} ({:.1}%) vectors unreachable via graph; exact fallback active",
                            unreachable_count,
                            n,
                            unreachable_count as f64 * 100.0 / n as f64
                        );
                    }
                    let audit = ReachAudit {
                        checked: n,
                        probe_misses,
                        unreachable: unreachable_count,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    };
                    if let Ok(mut st) = self.audit_state.write() {
                        *st = AuditStatus::Done(audit);
                    }
                    return audit;
                }
                Err(e) => abort = Some(format!("fallback write: {e}")),
            }
        }
        self.audit_failed(
            &abort.unwrap_or_else(|| "unknown audit failure".to_string()),
        );
        ReachAudit {
            elapsed_ms: start.elapsed().as_millis() as u64,
            ..Default::default()
        }
    }

    /// 对本次新加入的条目做 probe → confirm 自检，不可达的追加进兜底（按 id 去重）。
    /// 条目少于 64 时单线程，否则按 `audit_config.threads` 分片并行；
    /// 搜索 Err 跳过并 WARN，绝不把 Err 当「不可达」登记。
    fn self_check_new_entries(&self, entries: &[VectorEntry]) {
        if !self.audit_config.enabled || entries.is_empty() {
            return;
        }
        let cfg = self.audit_config;
        let workers = if entries.len() < 64 {
            1
        } else {
            cfg.threads.max(1)
        };
        let next = AtomicUsize::new(0);
        let parts: Vec<Vec<VectorEntry>> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    scope.spawn(|| {
                        let mut local = Vec::new();
                        loop {
                            let i = next.fetch_add(1, Ordering::Relaxed);
                            if i >= entries.len() {
                                break;
                            }
                            let e = &entries[i];
                            let probe = match self.search_graph(&e.vector, 1, cfg.probe_ef) {
                                Ok(r) => r,
                                Err(err) => {
                                    eprintln!(
                                        "[Memoria] WARN: HNSW add self-check probe {}: {err}",
                                        e.id
                                    );
                                    continue;
                                }
                            };
                            if is_self_hit(&probe, &e.id) {
                                continue;
                            }
                            let confirm = match self.search_graph(&e.vector, 1, cfg.confirm_ef) {
                                Ok(r) => r,
                                Err(err) => {
                                    eprintln!(
                                        "[Memoria] WARN: HNSW add self-check confirm {}: {err}",
                                        e.id
                                    );
                                    continue;
                                }
                            };
                            if !is_self_hit(&confirm, &e.id) {
                                local.push(e.clone());
                            }
                        }
                        local
                    })
                })
                .collect();
            handles
                .into_iter()
                .filter_map(|h| match h.join() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        eprintln!("[Memoria] WARN: HNSW add self-check worker panicked");
                        None
                    }
                })
                .collect()
        });
        let mut unreachable = Vec::new();
        for part in parts {
            unreachable.extend(part);
        }
        if unreachable.is_empty() {
            return;
        }
        match self.fallback.write() {
            Ok(mut fb) => {
                let mut seen: HashSet<String> = fb.iter().map(|e| e.id.clone()).collect();
                for e in unreachable {
                    if seen.insert(e.id.clone()) {
                        fb.push(e);
                    }
                }
            }
            Err(e) => {
                eprintln!("[Memoria] WARN: HNSW add self-check fallback write failed: {e}");
            }
        }
    }

    #[cfg(test)]
    pub fn register_fallback_for_test(&self, entries: &[VectorEntry]) {
        if let Ok(mut fb) = self.fallback.write() {
            let mut seen: HashSet<String> = fb.iter().map(|e| e.id.clone()).collect();
            for e in entries {
                if seen.insert(e.id.clone()) {
                    fb.push(e.clone());
                }
            }
        }
    }

    #[cfg(test)]
    pub fn with_audit_disabled(mut self) -> Self {
        self.audit_config.enabled = false;
        self
    }

    #[cfg(test)]
    pub fn with_audit_enabled(mut self, enabled: bool) -> Self {
        self.audit_config.enabled = enabled;
        self
    }

    /// 插入新条目并返回实际插入数；新条目经 probe → confirm 自检（除非审计关闭）。
    pub fn add(&self, entries: &[VectorEntry]) -> Result<usize, String> {
        let new_entries = self.insert_entries(entries)?;
        self.self_check_new_entries(&new_entries);
        Ok(new_entries.len())
    }

    /// 启动批量重建专用：只插入图，不做逐条自检（紧随其后的全量可达性审计会覆盖）。
    /// 避免 28k 条启动重建阻塞启动线程。
    pub(crate) fn add_bulk(&self, entries: &[VectorEntry]) -> Result<usize, String> {
        Ok(self.insert_entries(entries)?.len())
    }

    /// 图插入的唯一实现：严格按全局锁序 `inner → id_map → id_to_seq → vectors` 拿写锁，
    /// 返回本次实际插入的条目（跳过维度错/退化/重复 id），调用方在释放所有锁后再自检。
    /// 拿任何写锁**之前**先整体校验条目，坏条目跳过并计数；Err 只剩锁中毒。
    fn insert_entries(&self, entries: &[VectorEntry]) -> Result<Vec<VectorEntry>, String> {
        let mut skipped_dim = 0usize;
        let mut skipped_degenerate = 0usize;
        let valid: Vec<&VectorEntry> = entries
            .iter()
            .filter(|entry| {
                if entry.vector.len() != DIM {
                    skipped_dim += 1;
                    return false;
                }
                // P0 防御：跳过退化（零向量 / 非有限）向量。历史嵌入失败会在 memory_vectors
                // 留下全 0 / NaN 向量，DistCosine 对零向量返回 distance≈0 → semantic_search
                // 误判为「完美匹配」(sem_cos=1.0)，污染语义召回把真正的 gold 挤出 top-k。
                let norm_sq: f32 = entry.vector.iter().map(|x| x * x).sum();
                if !norm_sq.is_finite() || norm_sq == 0.0 {
                    skipped_degenerate += 1;
                    false
                } else {
                    true
                }
            })
            .collect();
        if skipped_dim + skipped_degenerate > 0 {
            eprintln!(
                "[hnsw] WARN: skipped {} invalid vector(s) (dim mismatch {}, degenerate {})",
                skipped_dim + skipped_degenerate,
                skipped_dim,
                skipped_degenerate
            );
        }

        let inner = self.inner.write().map_err(|e| format!("inner: {}", e))?;
        let mut id_map = self.id_map.write().map_err(|e| format!("id_map: {}", e))?;
        let mut id_to_seq = self
            .id_to_seq
            .write()
            .map_err(|e| format!("id_to_seq: {}", e))?;
        let mut vectors = self
            .vectors
            .write()
            .map_err(|e| format!("vectors: {}", e))?;

        let mut inserted = Vec::new();
        for entry in valid {
            if id_to_seq.contains_key(&entry.id) {
                continue;
            }
            let seq = id_map.len();
            id_map.push(entry.id.clone());
            id_to_seq.insert(entry.id.clone(), seq);
            inner.insert_slice((&entry.vector, seq));
            vectors.push(entry.clone());
            inserted.push(entry.clone());
        }
        Ok(inserted)
    }

    /// 纯图搜索（不含兜底通道）：probe/confirm 自检必须用纯图结果，
    /// 否则上一轮登记的兜底会掩盖新审计中的不可达点。
    fn search_graph(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> Result<Vec<(String, f32)>, String> {
        let inner = self.inner.read().map_err(|e| format!("inner: {}", e))?;
        let id_map = self.id_map.read().map_err(|e| format!("id_map: {}", e))?;
        let results = inner.search(query, k, ef);
        Ok(results
            .iter()
            .map(|n| {
                let id = id_map
                    .get(n.get_origin_id())
                    .cloned()
                    .unwrap_or_else(|| format!("<unknown:{}>", n.get_origin_id()));
                (id, n.get_distance())
            })
            .collect())
    }

    /// 合并精确兜底结果：图结果按原顺序在先，兜底条目按 id 去重后追加，
    /// 再**只按距离**做稳定排序并截断到 k。图内平局保持 hnsw_rs 原序
    ///（`remember.rs` 近重复检测、`semantic_edges.rs` 补边依赖），
    /// 兜底与图平局时排在图结果之后，撞 id 保留图结果。
    fn merge_fallback(
        &self,
        mut results: Vec<(String, f32)>,
        query: &[f32],
        k: usize,
    ) -> Result<Vec<(String, f32)>, String> {
        if k == 0 {
            return Ok(Vec::new());
        }
        {
            let fallback = self.fallback.read().map_err(|e| format!("fallback: {}", e))?;
            if fallback.is_empty() {
                return Ok(results);
            }
            if query.len() == DIM {
                let mut seen: HashSet<String> =
                    results.iter().map(|(id, _)| id.clone()).collect();
                for e in fallback.iter() {
                    if e.vector.len() != DIM || seen.contains(&e.id) {
                        continue;
                    }
                    let d = cosine_distance(query, &e.vector);
                    if d.is_finite() {
                        seen.insert(e.id.clone());
                        results.push((e.id.clone(), d));
                    }
                }
            }
        }
        results.sort_by(|a, b| a.1.total_cmp(&b.1));
        results.truncate(k);
        Ok(results)
    }

    pub fn search(&self, query: &[f32], k: usize) -> Result<Vec<(String, f32)>, String> {
        let ef = *self.ef_search.read().map_err(|e| format!("ef: {}", e))?;
        self.search_with_ef(query, k, ef)
    }

    /// 与 `search` 同，但允许调用方显式指定搜索宽度 `ef`（覆盖全局 `ef_search`）。
    /// 用于语义检索的「过取」：全局 HNSW 索引无 namespace 维度，需先按大窗口取全局候选、
    /// 再按 ns 过滤，避免跨 ns 向量占满 top-k 把目标 ns 内高排名的 gold 砍掉。
    pub fn search_with_ef(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> Result<Vec<(String, f32)>, String> {
        let graph = self.search_graph(query, k, ef)?;
        self.merge_fallback(graph, query, k)
    }

    pub fn len(&self) -> usize {
        self.vectors.read().map(|v| v.len()).unwrap_or(0)
    }

    pub fn set_ef_search(&self, ef: usize) {
        if let Ok(mut e) = self.ef_search.write() {
            *e = ef;
        }
    }

    /// 当前 ef_search（用于 /health 可观测）。
    pub fn ef_search(&self) -> usize {
        self.ef_search.read().map(|g| *g).unwrap_or(DEFAULT_EF_S)
    }

    /// Save vectors + id_map to disk.
    /// Format: binary flat file — [n_vectors][for each: id_len(u32), id_bytes, DIM×f32]
    /// Plus: JSON index file for fast loading.
    /// The HNSW graph is NOT saved — rebuilt on load.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), String> {
        // 全局锁序：id_map 在 vectors 之前
        let id_map = self.id_map.read().map_err(|e| format!("id_map: {}", e))?;
        let vectors = self.vectors.read().map_err(|e| format!("vectors: {}", e))?;

        // Ensure directory exists
        if let Some(parent) = path.as_ref().parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir: {}", e))?;
        }

        // Save vectors as binary
        let bin_path = path.as_ref().with_extension("bin");
        let mut buf: Vec<u8> = Vec::with_capacity(vectors.len() * (4 + 64 + DIM * 4));
        let n: u32 = vectors.len() as u32;
        buf.extend_from_slice(&n.to_le_bytes());
        for v in vectors.iter() {
            let id_bytes = v.id.as_bytes();
            let len: u32 = id_bytes.len() as u32;
            buf.extend_from_slice(&len.to_le_bytes());
            buf.extend_from_slice(id_bytes);
            for &val in &v.vector {
                buf.extend_from_slice(&val.to_le_bytes());
            }
        }
        std::fs::write(&bin_path, &buf).map_err(|e| format!("write: {}", e))?;

        // Save ID map as JSON for fast lookup
        let json_path = path.as_ref().with_extension("json");
        let json_data: Vec<&str> = id_map.iter().map(|s| s.as_str()).collect();
        let json_str = serde_json::to_string(&json_data).map_err(|e| format!("json: {}", e))?;
        std::fs::write(&json_path, &json_str).map_err(|e| format!("write json: {}", e))?;

        Ok(())
    }

    /// Load vectors from disk and rebuild HNSW graph.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let bin_path = path.as_ref().with_extension("bin");
        let data = std::fs::read(&bin_path).map_err(|e| format!("read: {}", e))?;

        let mut offset = 0;
        if data.len() < 4 {
            return Err("truncated file".to_string());
        }
        let n = u32::from_le_bytes(
            data[0..4]
                .try_into()
                .map_err(|_| "bad header slice".to_string())?,
        ) as usize;
        offset += 4;

        let mut id_map: Vec<String> = Vec::with_capacity(n);
        let mut id_to_seq: HashMap<String, usize> = HashMap::with_capacity(n);
        let mut vectors: Vec<VectorEntry> = Vec::with_capacity(n);

        for seq in 0..n {
            if offset + 4 > data.len() {
                return Err("truncated at ID length".to_string());
            }
            let id_len = u32::from_le_bytes(
                data[offset..offset + 4]
                    .try_into()
                    .map_err(|_| "bad id-len slice".to_string())?,
            ) as usize;
            offset += 4;
            if offset + id_len + DIM * 4 > data.len() {
                return Err("truncated at vector data".to_string());
            }
            let id = String::from_utf8(data[offset..offset + id_len].to_vec())
                .map_err(|_| "invalid UTF-8 in ID")?;
            offset += id_len;
            let mut vector = Vec::with_capacity(DIM);
            for _ in 0..DIM {
                let val = f32::from_le_bytes(
                    data[offset..offset + 4]
                        .try_into()
                        .map_err(|_| "bad vector slice".to_string())?,
                );
                vector.push(val);
                offset += 4;
            }
            id_map.push(id.clone());
            id_to_seq.insert(id, seq);
            vectors.push(VectorEntry {
                id: id_map.last().unwrap().clone(),
                vector,
            });
        }

        // Rebuild HNSW graph
        let hnsw =
            Hnsw::<f32, DistCosine>::new(DEFAULT_M, MAX_CAPACITY, 16, DEFAULT_EF_C, DistCosine);
        for entry in &vectors {
            hnsw.insert_slice((&entry.vector, id_to_seq[&entry.id]));
        }

        Ok(Self {
            inner: RwLock::new(hnsw),
            id_map: RwLock::new(id_map),
            id_to_seq: RwLock::new(id_to_seq),
            ef_search: RwLock::new(DEFAULT_EF_S),
            vectors: RwLock::new(vectors),
            fallback: RwLock::new(Vec::new()),
            audit_state: RwLock::new(AuditStatus::NotRun),
            audit_guard: Mutex::new(()),
            audit_config: super::persist::resolve_reach_audit_config(),
        })
    }

    /// Check if saved vector store exists on disk.
    pub fn exists(path: impl AsRef<Path>) -> bool {
        path.as_ref().with_extension("bin").exists()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Mutex;

    /// N3：全测试模块共用一把 env 锁，所有写 MEMORIA_HNSW_AUDIT 的测试串行，
    /// 并包住这些测试里 HnswIndex::new() 的构造期 env 解析。
    static AUDIT_ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn load_corrupted_bin_returns_err_not_panic() {
        let dir = std::env::temp_dir().join("memoria_hnsw_test_corrupt");
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join("hnsw_vectors.bin");
        let mut f = std::fs::File::create(&p).unwrap();
        f.write_all(&[1u8, 2, 3]).unwrap(); // len < 4 → 截断错误，不应 panic
        drop(f);
        let res = HnswIndex::load(&p);
        assert!(res.is_err(), "corrupted bin must return Err, not panic");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_index_is_empty() {
        assert_eq!(HnswIndex::new().len(), 0);
    }

    #[test]
    fn concurrent_search_stable() {
        let h = std::sync::Arc::new(HnswIndex::new());
        // i+1：避开 i=0 的全零向量（add 的 P0 防御会跳过零向量，导致返回 19 而非 20）
        let entries: Vec<VectorEntry> = (0..20)
            .map(|i| VectorEntry {
                id: format!("v{}", i),
                vector: vec![(i as f32 + 1.0) / 20.0; DIM],
            })
            .collect();
        assert_eq!(h.add(&entries).expect("add"), 20);

        // 20 路并发 search（读锁），全部完成不得 panic / 死锁
        let mut handles = Vec::new();
        for _ in 0..20 {
            let h2 = h.clone();
            handles.push(std::thread::spawn(move || {
                let _ = h2.search(&vec![0.5f32; DIM], 5);
            }));
        }
        for handle in handles {
            handle.join().expect("thread must not panic");
        }
    }

    /// P1-A 锁序反转死锁压力：search_with_ef / add / save 并发约 2 秒，
    /// 看门狗 10 秒内收不齐全部完成信号即 panic（死锁触发）。
    /// 只建一个 HnswIndex（每个实例约 2.8 GiB 提交内存）。
    #[test]
    fn concurrent_search_add_save_no_deadlock() {
        use std::sync::mpsc;
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let h = Arc::new(HnswIndex::new());
        let q = vec![0.25f32; DIM];
        let stop = Instant::now() + Duration::from_secs(2);
        let (tx, rx) = mpsc::channel();
        let mut total = 0usize;

        let barrier = Arc::new(std::sync::Barrier::new(8));
        // 4 路并发 search_with_ef
        for t in 0..4 {
            let h2 = h.clone();
            let tx2 = tx.clone();
            let bar = barrier.clone();
            let q2 = q.clone();
            total += 1;
            std::thread::spawn(move || {
                bar.wait();
                let mut i = 0usize;
                while Instant::now() < stop {
                    let _ = h2.search_with_ef(&q2, 5, 64);
                    i += 1;
                }
                let _ = tx2.send(format!("search{t}:{i}"));
            });
        }
        // 3 路并发 add
        for t in 0..3 {
            let h2 = h.clone();
            let tx2 = tx.clone();
            let bar = barrier.clone();
            total += 1;
            std::thread::spawn(move || {
                bar.wait();
                let mut i = 0usize;
                while Instant::now() < stop {
                    let mut v = vec![0.0f32; DIM];
                    v[(i + t * 7) % DIM] = 1.0;
                    let _ = h2.add(&[VectorEntry {
                        id: format!("s{t}_{i}"),
                        vector: v,
                    }]);
                    i += 1;
                }
                let _ = tx2.send(format!("add{t}:{i}"));
            });
        }
        // 1 路反复 save 到临时路径
        {
            let h2 = h.clone();
            let tx2 = tx.clone();
            let bar = barrier.clone();
            total += 1;
            let p = std::env::temp_dir().join(format!(
                "memoria_lock_order_stress_{}_{}.bin",
                std::process::id(),
                0x5EED
            ));
            std::thread::spawn(move || {
                bar.wait();
                let mut i = 0usize;
                while Instant::now() < stop {
                    let _ = h2.save(&p);
                    i += 1;
                }
                let _ = std::fs::remove_file(&p);
                let _ = std::fs::remove_file(p.with_extension("json"));
                let _ = tx2.send(format!("save:{i}"));
            });
        }
        // 看门狗：10 秒内收不齐 total 个完成信号即 panic
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut done = Vec::new();
        while done.len() < total {
            let left = deadline.saturating_duration_since(Instant::now());
            assert!(
                !left.is_zero(),
                "锁序死锁看门狗触发：{}/{} 个线程在 10s 内未汇合，已完成: {:?}",
                done.len(),
                total,
                done
            );
            match rx.recv_timeout(left) {
                Ok(msg) => done.push(msg),
                Err(_) => {
                    panic!(
                        "锁序死锁看门狗触发：{}/{} 个线程在 10s 内未汇合，已完成: {:?}",
                        done.len(),
                        total,
                        done
                    );
                }
            }
        }
    }

    // ── 0.5.8 HNSW 可达性自检 + 精确兜底通道 ──

    fn lcg(state: &mut u64) -> f32 {
        *state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        ((*state >> 40) as f32) / ((1u64 << 24) as f32) * 2.0 - 1.0
    }

    /// 固定种子的分离聚类 + 远离簇的离群点。
    /// 簇内向量有充分间隔（避免近重复互相挤占 top-1）；离群点各占互不相交的维度块，
    /// 彼此正交且与所有簇距离≈1，插入图时会被邻居表淘汰（无入边）。
    fn clustered_with_outliers(
        n_clusters: usize,
        per_cluster: usize,
        n_outliers: usize,
        seed: u64,
    ) -> Vec<VectorEntry> {
        let mut rng = seed;
        let mut out = Vec::with_capacity(n_clusters * per_cluster + n_outliers);
        let noise_start = 32;
        for c in 0..n_clusters {
            for _ in 0..per_cluster {
                let mut noise = vec![0.0f32; DIM];
                let mut norm_sq = 0.0f64;
                for slot in noise.iter_mut().take(DIM).skip(noise_start) {
                    let x = lcg(&mut rng);
                    *slot = x;
                    norm_sq += (x as f64) * (x as f64);
                }
                let inv = 1.0 / (norm_sq.sqrt() as f32);
                let mut v = vec![0.0f32; DIM];
                v[c] = 1.0;
                for d in noise_start..DIM {
                    v[d] = 0.35 * noise[d] * inv;
                }
                let norm = v.iter().map(|x| (*x as f64) * (*x as f64)).sum::<f64>().sqrt();
                for x in &mut v {
                    *x /= norm as f32;
                }
                out.push(VectorEntry {
                    id: format!("c{}", out.len()),
                    vector: v,
                });
            }
        }
        let block = ((DIM - noise_start) / n_outliers.max(1)).max(1);
        for i in 0..n_outliers {
            let mut v = vec![0.0f32; DIM];
            let start = noise_start + i * block;
            let end = (start + block).min(DIM);
            let mut norm_sq = 0.0f64;
            for slot in v.iter_mut().take(end).skip(start) {
                let x = lcg(&mut rng);
                *slot = x;
                norm_sq += (x as f64) * (x as f64);
            }
            if norm_sq > 0.0 {
                let inv = 1.0 / (norm_sq.sqrt() as f32);
                for x in &mut v {
                    *x *= inv;
                }
            }
            out.push(VectorEntry {
                id: format!("o{}", i),
                vector: v,
            });
        }
        out
    }

    /// P3：生产与测试共用同一个 is_self_hit（top-1 id 命中），
    /// 测试要求的精确距离另行断言，不污染生产谓词。

    /// P2-D / P2-9：审计中止状态必须如实落到 /health（status=failed + error），
    /// 而不是伪装成 not_run / done。
    #[test]
    fn audit_failed_status_reports_failed_in_health() {
        let h = HnswIndex::new().with_audit_disabled();
        h.audit_failed("boom");
        assert!(matches!(h.audit_status(), AuditStatus::Failed(ref e) if e == "boom"));
        let health = h.audit_health();
        assert_eq!(health["status"], "failed", "health: {health}");
        assert_eq!(health["error"], "boom", "health: {health}");
    }

    /// N7：`vectors` 锁中毒时审计不得跳过并写出 Done(checked:0)，必须 Failed。
    #[test]
    fn audit_reachability_poisoned_vectors_reports_failed() {
        let h = HnswIndex::new().with_audit_disabled();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = h.vectors.write().unwrap();
            panic!("poison vectors");
        }));
        let a = h.audit_reachability(128, 2048, 1);
        assert_eq!(a.checked, 0);
        assert!(
            matches!(h.audit_status(), AuditStatus::Failed(ref e) if e.contains("vectors")),
            "vectors 锁中毒必须落 Failed，实际 {:?}",
            h.audit_status()
        );
        assert_eq!(h.audit_health()["status"], "failed");
        assert!(h.audit_health()["error"].as_str().is_some());
    }

    /// P3：MEMORIA_HNSW_AUDIT 严格解析；关闭时 audit_reachability_default 不改状态。
    #[test]
    fn audit_config_strict_env_parsing_and_default_noop_when_disabled() {
        let _guard = AUDIT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("MEMORIA_HNSW_AUDIT").ok();
        for (val, expected) in [
            ("OFF", false),
            ("false", false),
            ("no", false),
            ("0", false),
            ("YES", true),
            ("true", true),
            ("on", true),
            ("1", true),
            ("", true),
            ("maybe", true),
        ] {
            // SAFETY: AUDIT_ENV_LOCK 串行化本模块对 MEMORIA_HNSW_AUDIT 的测试写
            unsafe { std::env::set_var("MEMORIA_HNSW_AUDIT", val) };
            let h = HnswIndex::new();
            assert_eq!(
                h.audit_config().enabled,
                expected,
                "MEMORIA_HNSW_AUDIT={val:?} 解析结果"
            );
            if !expected {
                let a = h.audit_reachability_default();
                assert_eq!(a.checked, 0);
                assert!(matches!(h.audit_status(), AuditStatus::NotRun));
            }
        }
        match prev {
            Some(v) => unsafe { std::env::set_var("MEMORIA_HNSW_AUDIT", v) },
            None => unsafe { std::env::remove_var("MEMORIA_HNSW_AUDIT") },
        }
    }

    #[test]
    fn cosine_distance_matches_hnsw_dist_cosine() {
        let mut rng = 0xABCD_EF01u64;
        for _ in 0..10 {
            let a: Vec<f32> = (0..DIM).map(|_| lcg(&mut rng)).collect();
            let b: Vec<f32> = (0..DIM).map(|_| lcg(&mut rng)).collect();
            assert_eq!(
                cosine_distance(&a, &b),
                DistCosine.eval(&a, &b),
                "兜底距离公式必须与 hnsw_rs 的 DistCosine 逐位一致"
            );
        }
        assert_eq!(cosine_distance(&vec![0.0; DIM], &vec![1.0; DIM]), 0.0);
    }

    /// P2-F：图结果按原顺序在先、兜底去重后追加，再只按距离稳定排序；
    /// 图内平局保持 hnsw_rs 原序（remember.rs / semantic_edges.rs 依赖），
    /// 兜底与图平局时排在图结果之后，撞 id 保留图结果。
    #[test]
    fn fallback_merge_preserves_graph_tie_order() {
        let h = HnswIndex::new().with_audit_disabled();
        let mut q = vec![0.0f32; DIM];
        q[0] = 1.0;
        let entries: Vec<VectorEntry> = (1..=4)
            .map(|d| {
                let mut v = vec![0.0f32; DIM];
                v[d] = 1.0; // 与 q 正交，距离恒 1.0
                VectorEntry {
                    id: format!("g{d}"),
                    vector: v,
                }
            })
            .collect();
        h.add(&entries).unwrap();
        let graph_order: Vec<String> = h
            .search_graph(&q, 10, 128)
            .unwrap()
            .into_iter()
            .map(|(id, _)| id)
            .collect();

        let mut fb_v = vec![0.0f32; DIM];
        fb_v[5] = 1.0; // 同距离 1.0
        h.register_fallback_for_test(&[
            VectorEntry {
                id: "fb".into(),
                vector: fb_v,
            },
            VectorEntry {
                id: "g1".into(),
                vector: vec![0.5; DIM], // 撞 id：图结果必须胜出
            },
        ]);

        let merged = h.search_with_ef(&q, 10, 128).unwrap();
        let ids: Vec<&str> = merged.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids.len(), 5, "撞 id 去重后应剩 4 图 + 1 兜底: {merged:?}");
        assert_eq!(
            ids.iter().take(graph_order.len()).copied().collect::<Vec<_>>(),
            graph_order.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "图内平局必须保持 hnsw_rs 原序: graph={graph_order:?} merged={ids:?}"
        );
        assert_eq!(ids.last(), Some(&"fb"), "兜底平局排在图结果之后: {merged:?}");
        assert!(
            merged.iter().all(|(_, d)| (*d - 1.0).abs() < 1e-6),
            "撞 id 应保留图结果距离 1.0（而非兜底更近的 0.5）: {merged:?}"
        );
    }

    #[test]
    fn fallback_merge_returns_exact_self_and_dedups_with_graph() {
        let h = HnswIndex::new().with_audit_disabled();
        let mut base = vec![0.0f32; DIM];
        base[0] = 1.0;
        let graph_entry = VectorEntry {
            id: "graph".into(),
            vector: base.clone(),
        };
        h.add(&[graph_entry]).unwrap();

        let mut far = vec![0.0f32; DIM];
        far[DIM - 1] = 1.0;
        let far_entry = VectorEntry {
            id: "far".into(),
            vector: far.clone(),
        };
        // 同一 id 的兜底条目虽更贴近 far，但 P2-F 规定图结果优先、撞 id 保留图条目，
        // 且该 id 只出现一次（去重）。
        let mut near_far = far.clone();
        near_far[DIM - 2] = 0.001;
        let near_norm = near_far
            .iter()
            .map(|x| (*x as f64) * (*x as f64))
            .sum::<f64>()
            .sqrt();
        for x in &mut near_far {
            *x /= near_norm as f32;
        }
        h.register_fallback_for_test(&[
            far_entry,
            VectorEntry {
                id: "graph".into(),
                vector: near_far,
            },
        ]);
        assert_eq!(h.fallback_len(), 2);

        let hits = h.search_with_ef(&far, 1, 128).unwrap();
        assert!(is_self_hit(&hits, "far"), "兜底条目应精确自检索命中: {hits:?}");
        assert!(hits[0].1 < 1e-6, "兜底自命中距离应为 0: {hits:?}");

        let hits_k4 = h.search_with_ef(&far, 4, 128).unwrap();
        assert_eq!(hits_k4.len(), 2, "k=4 截断到去重后实际条目数: {hits_k4:?}");
        assert_eq!(
            hits_k4
                .iter()
                .filter(|(id, _)| id == "graph")
                .count(),
            1,
            "图与兜底撞 id 必须去重: {hits_k4:?}"
        );
        // 按距离升序，撞 id 保留图结果距离 1.0（而非兜底更近的 0.9999）
        for w in hits_k4.windows(2) {
            assert!(w[0].1 <= w[1].1, "结果必须按距离升序: {hits_k4:?}");
        }
        assert!(
            hits_k4[0].1 < hits_k4[1].1,
            "撞 id 应保留图结果距离: {hits_k4:?}"
        );
        let graph_dist = hits_k4.iter().find(|(id, _)| id == "graph").unwrap().1;
        assert!(
            (graph_dist - 1.0).abs() < 1e-6,
            "撞 id 应以图结果距离 1.0 为准，而不是兜底距离: {hits_k4:?}"
        );
    }

    #[test]
    fn audit_reachability_restores_self_search_for_all_vectors() {
        let entries = clustered_with_outliers(4, 480, 80, 0x5EED_1234);
        assert_eq!(entries.len(), 2000);
        let h = HnswIndex::new().with_audit_disabled();
        assert_eq!(h.add(&entries).unwrap(), entries.len());

        // 只复核离群点（80 条 × ef=2048），避免测试里 2080 次宽搜索拖慢全量测试
        let pre_misses = entries
            .iter()
            .filter(|e| e.id.starts_with('o'))
            .filter(|e| {
                !is_self_hit(
                    &h.search_with_ef(&e.vector, 1, 2048).unwrap(),
                    &e.id,
                )
            })
            .count();
        assert!(
            pre_misses > 0,
            "固定种子的聚类+离群数据应先稳定复现不可达点（probe 前离群不可达数={pre_misses}）"
        );

        let audit = h.audit_reachability(128, 2048, 2);
        assert_eq!(audit.checked, entries.len());
        assert!(
            audit.unreachable >= pre_misses,
            "审计不可达数 {} 应覆盖预检离群不可达数 {}",
            audit.unreachable,
            pre_misses
        );
        assert!(audit.unreachable > 0);
        assert_eq!(h.fallback_len(), audit.unreachable);
        match h.audit_status() {
            AuditStatus::Done(a) => assert_eq!(a.unreachable, audit.unreachable),
            other => panic!("审计后状态应为 Done，实际 {other:?}"),
        }

        // P3 主断言：审计后全部向量在 confirm（生产宽度 2048）下都能用自身查询命中自己，
        // 且距离为 0；不再依赖「probe 平局」的精确等式断言。
        for e in &entries {
            let hits2048 = h.search_with_ef(&e.vector, 1, 2048).unwrap();
            assert!(
                is_self_hit(&hits2048, &e.id) && hits2048[0].1 < 1e-6,
                "审计后向量 {} 在生产宽度 2048 下必须精确命中自己: {hits2048:?}",
                e.id
            );
        }
        // 兜底条目在 probe=128 下也必须自命中（精确通道不依赖宽搜索）
        let mut probe_misses = 0usize;
        for e in &entries {
            let hits128 = h.search_with_ef(&e.vector, 1, 128).unwrap();
            if !is_self_hit(&hits128, &e.id) {
                probe_misses += 1;
            }
        }
        assert!(
            probe_misses <= audit.probe_misses - audit.unreachable,
            "兜底应至少消除 confirm 不可达那部分 probe misses（剩余 {probe_misses}）"
        );
    }

    #[test]
    fn add_self_check_registers_unreachable_outlier_and_reaudit_converges() {
        let entries = clustered_with_outliers(4, 200, 40, 0xC0FF_EE01);
        let h = HnswIndex::new().with_audit_disabled();
        let clusters: Vec<VectorEntry> = entries
            .iter()
            .filter(|e| e.id.starts_with('c'))
            .cloned()
            .collect();
        h.add(&clusters).unwrap();
        let outliers: Vec<VectorEntry> = entries
            .iter()
            .filter(|e| e.id.starts_with('o'))
            .cloned()
            .collect();

        // 打开 add 自检：新加入的离群点中不可达的那部分应立即登记进兜底
        let h = h.with_audit_enabled(true);
        assert_eq!(h.add(&outliers).unwrap(), outliers.len());
        let registered = h.fallback_len();
        assert!(
            registered > 0,
            "add() 自检应把至少一条不可达离群点登记进兜底"
        );
        for o in &outliers {
            assert!(
                is_self_hit(
                    &h.search_with_ef(&o.vector, 1, 128).unwrap(),
                    &o.id
                ),
                "add() 后离群点 {} 必须能用自身向量命中",
                o.id
            );
        }

        let a1 = h.audit_reachability(128, 2048, 2);
        let len1 = h.fallback_len();
        let a2 = h.audit_reachability(128, 2048, 2);
        assert_eq!(
            h.fallback_len(),
            len1,
            "重复审计必须整体替换而非追加，结果收敛"
        );
        assert_eq!(a1.unreachable, a2.unreachable);
        assert_eq!(a1.probe_misses, a2.probe_misses);
    }

    #[test]
    fn audit_disabled_by_env_skips_add_self_check() {
        let _guard = AUDIT_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = std::env::var("MEMORIA_HNSW_AUDIT").ok();
        // SAFETY: AUDIT_ENV_LOCK 串行化本模块内对 MEMORIA_HNSW_AUDIT 的测试写
        unsafe { std::env::set_var("MEMORIA_HNSW_AUDIT", "0") };
        let h = HnswIndex::new();
        let entries = clustered_with_outliers(4, 200, 10, 0xBEEF_0001);
        assert_eq!(h.add(&entries).unwrap(), entries.len());
        assert_eq!(h.fallback_len(), 0, "MEMORIA_HNSW_AUDIT=0 时 add 不做自检");
        assert!(matches!(h.audit_status(), AuditStatus::NotRun));
        match prev {
            Some(v) => unsafe { std::env::set_var("MEMORIA_HNSW_AUDIT", v) },
            None => unsafe { std::env::remove_var("MEMORIA_HNSW_AUDIT") },
        }
    }

    #[test]
    fn fallback_merge_over_1000_entries_is_bounded() {
        let h = HnswIndex::new().with_audit_disabled();
        let mut base = vec![0.0f32; DIM];
        base[0] = 1.0;
        h.add(&[VectorEntry {
            id: "base".into(),
            vector: base.clone(),
        }])
        .unwrap();
        let mut rng = 0x1234_5678u64;
        let fallback: Vec<VectorEntry> = (0..1000)
            .map(|i| {
                let mut v = vec![0.0f32; DIM];
                let mut norm_sq = 0.0f64;
                for slot in v.iter_mut().take(DIM).skip(1) {
                    let x = lcg(&mut rng);
                    *slot = x;
                    norm_sq += (x as f64) * (x as f64);
                }
                let inv = 1.0 / (norm_sq.sqrt() as f32);
                for x in &mut v {
                    *x *= inv;
                }
                VectorEntry {
                    id: format!("fb{i}"),
                    vector: v,
                }
            })
            .collect();
        h.register_fallback_for_test(&fallback);
        let start = std::time::Instant::now();
        let hits = h.search_with_ef(&base, 3, 128).unwrap();
        let elapsed = start.elapsed();
        assert_eq!(hits.len(), 3);
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "1000 条兜底单次搜索应远低于 200ms（放宽的冒烟上界），实际 {elapsed:?}"
        );
    }
}
