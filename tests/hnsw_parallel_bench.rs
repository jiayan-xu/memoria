//! 并行建图评估基准（默认不运行；评估用，不改生产路径）。
//!
//! 运行方式（`#[ignore]` + 显式 env，两者缺一即跳过/不运行）：
//!   MEMORIA_BENCH_DB=<只读数据库路径> \
//!     cargo test --test hnsw_parallel_bench -- --ignored --nocapture
//!
//! 从 `memory_vectors` 只读读取全部向量（`SQLITE_OPEN_READ_ONLY` 连接，不写库），对比：
//!   (a) 现有 `HnswIndex::add` 同构的逐条 `insert_slice` 顺序建图；
//!   (b) 补丁版 hnsw_rs 的 `parallel_insert`（rayon `par_iter`）并行建图。
//! 输出四组指标：墙钟时间、top-10 近邻重合率、顺序两次建图确定性 (sanity)、
//! 并行两次建图确定性。
//!
//! 本基准只读数据库、不写回任何向量；不修改生产 `HnswIndex` 实现。

use hnsw_rs::prelude::*;
use std::collections::HashSet;
use std::time::Instant;

const TOP_K: usize = 10;
const SEARCH_EF: usize = 128; // 与生产默认 DEFAULT_EF_S 对齐
const SAMPLE_TARGET: usize = 500;

/// 与生产 `HnswIndex::new` 参数对齐：m=16, max_capacity=1_000_000, max_layer=16, ef_c=200。
fn new_hnsw() -> Hnsw<'static, f32, DistCosine> {
    Hnsw::<f32, DistCosine>::new(16, 1_000_000, 16, 200, DistCosine)
}

/// (a) 顺序建图：与 `HnswIndex::add` 一致，逐条 `insert_slice((&vector, seq))`。
fn build_sequential(vectors: &[Vec<f32>]) -> Hnsw<'static, f32, DistCosine> {
    let hnsw = new_hnsw();
    for (seq, v) in vectors.iter().enumerate() {
        hnsw.insert_slice((v.as_slice(), seq));
    }
    hnsw
}

/// (b) 并行建图：补丁版 hnsw_rs `parallel_insert`（内部 rayon `par_iter`）。
fn build_parallel(vectors: &[Vec<f32>]) -> Hnsw<'static, f32, DistCosine> {
    let hnsw = new_hnsw();
    let datas: Vec<(&Vec<f32>, usize)> = vectors
        .iter()
        .enumerate()
        .map(|(seq, v)| (v, seq))
        .collect();
    hnsw.parallel_insert(&datas);
    hnsw
}

/// 对样本查询向量取 top-K 近邻（origin seq）。剔除自身（distance≈0），
/// 比较图邻域而非平凡自匹配。
fn top_k_neighbours(
    hnsw: &Hnsw<'static, f32, DistCosine>,
    vectors: &[Vec<f32>],
    sample: &[usize],
) -> Vec<Vec<usize>> {
    sample
        .iter()
        .map(|&qi| {
            hnsw.search(&vectors[qi], TOP_K + 1, SEARCH_EF)
                .into_iter()
                .map(|n| n.get_origin_id())
                .filter(|&id| id != qi)
                .take(TOP_K)
                .collect()
        })
        .collect()
}

/// 每查询 top-K 重合数 / 各查询实际返回条数之和。
fn top_k_overlap_rate(a: &[Vec<usize>], b: &[Vec<usize>]) -> (f64, usize) {
    let mut identical_hits = 0usize;
    let mut returned = 0usize;
    for (x, y) in a.iter().zip(b.iter()) {
        let y_set: HashSet<usize> = y.iter().copied().collect();
        identical_hits += x.iter().filter(|id| y_set.contains(id)).count();
        returned += x.len();
    }
    let queries = a.len().min(b.len());
    let rate = if returned == 0 {
        0.0
    } else {
        identical_hits as f64 / returned as f64
    };
    (rate, queries)
}

/// 逐查询 top-K 列表（含顺序）完全一致的查询数 / 差异查询数。
fn list_identity(a: &[Vec<usize>], b: &[Vec<usize>]) -> (bool, usize, usize) {
    let queries = a.len().min(b.len());
    let diff = a
        .iter()
        .zip(b.iter())
        .filter(|(x, y)| x != y)
        .count();
    (diff == 0, queries, diff)
}

#[test]
#[ignore = "评估基准：需显式设置 MEMORIA_BENCH_DB 并用 --ignored 运行；约 5-8 分钟 CPU 负载"]
fn bench_parallel_insert_vs_sequential() {
    let db_path = match std::env::var("MEMORIA_BENCH_DB") {
        Ok(p) if !p.trim().is_empty() => p.trim().to_string(),
        _ => {
            eprintln!(
                "[bench] MEMORIA_BENCH_DB 未设置，跳过并行建图基准（只读评估，默认不运行）"
            );
            return;
        }
    };
    let db_name = std::path::Path::new(&db_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("<db>");

    // 只读打开原始路径（SQLITE_OPEN_READ_ONLY），绝不写库
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .expect("以只读方式打开数据库失败");
    memoria_core::storage::fts5::register_sql_functions(&conn).expect("register sql functions");

    // 顺序与生产 rebuild_from_table 一致：SELECT id, vector FROM memory_vectors ORDER BY id
    let mut stmt = conn
        .prepare("SELECT id, vector FROM memory_vectors ORDER BY id")
        .expect("prepare memory_vectors");
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })
        .expect("query memory_vectors");
    let mut vectors: Vec<Vec<f32>> = Vec::new();
    let mut skipped = 0usize;
    for row in rows {
        let (_id, blob) = row.expect("read memory_vectors row");
        // 镜像 rebuild_from_table 的行过滤：坏长度/退化向量不入索引
        if blob.len() != memoria_core::vector::DIM * 4 {
            skipped += 1;
            continue;
        }
        let v: Vec<f32> = blob
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        let norm_sq: f32 = v.iter().map(|x| x * x).sum();
        if !norm_sq.is_finite() || norm_sq == 0.0 {
            skipped += 1;
            continue;
        }
        vectors.push(v);
    }
    drop(stmt);
    drop(conn);

    let n = vectors.len();
    if n == 0 {
        panic!("memory_vectors 为空，无法评估");
    }
    // 均匀覆盖全量 id 区间（按余数分布），保证 n>=SAMPLE_TARGET 时恰好采 SAMPLE_TARGET 条，
    // 避免 500 < n < 1000 时只采前 500 个 id
    let sample: Vec<usize> = if n >= SAMPLE_TARGET {
        (0..SAMPLE_TARGET).map(|i| i * n / SAMPLE_TARGET).collect()
    } else {
        (0..n).collect()
    };

    println!(
        "[bench] loaded={} vectors skipped={} db={} available_parallelism={:?} rayon_num_threads_env={:?}",
        n,
        skipped,
        db_name,
        std::thread::available_parallelism().map(|p| p.get()).unwrap_or(0),
        std::env::var("RAYON_NUM_THREADS").ok(),
    );
    println!(
        "[bench] sample_queries={} top_k={} search_ef={}",
        sample.len(),
        TOP_K,
        SEARCH_EF
    );

    // (a) 顺序建图 x2（第二次用于基线确定性 sanity check）
    let t = Instant::now();
    let seq1 = build_sequential(&vectors);
    let seq_ms_1 = t.elapsed().as_millis() as u64;
    assert_eq!(seq1.get_nb_point(), n, "seq#1 索引点数应等于向量数");
    let q_seq1 = top_k_neighbours(&seq1, &vectors, &sample);
    drop(seq1);
    println!("[bench] sequential build #1: {} ms", seq_ms_1);

    let t = Instant::now();
    let seq2 = build_sequential(&vectors);
    let seq_ms_2 = t.elapsed().as_millis() as u64;
    assert_eq!(seq2.get_nb_point(), n, "seq#2 索引点数应等于向量数");
    let q_seq2 = top_k_neighbours(&seq2, &vectors, &sample);
    drop(seq2);
    println!("[bench] sequential build #2: {} ms", seq_ms_2);

    // (b) 并行建图 x2（第二次用于并行确定性评估）
    let t = Instant::now();
    let par1 = build_parallel(&vectors);
    let par_ms_1 = t.elapsed().as_millis() as u64;
    assert_eq!(par1.get_nb_point(), n, "par#1 索引点数应等于向量数");
    let q_par1 = top_k_neighbours(&par1, &vectors, &sample);
    drop(par1);
    println!("[bench] parallel build #1: {} ms", par_ms_1);

    let t = Instant::now();
    let par2 = build_parallel(&vectors);
    let par_ms_2 = t.elapsed().as_millis() as u64;
    assert_eq!(par2.get_nb_point(), n, "par#2 索引点数应等于向量数");
    let q_par2 = top_k_neighbours(&par2, &vectors, &sample);
    drop(par2);
    println!("[bench] parallel build #2: {} ms", par_ms_2);

    // 基线确定性 sanity check：固定种子 + 固定顺序 → 两次建图结果必须完全一致
    let (seq_same, queries, seq_diff) = list_identity(&q_seq1, &q_seq2);
    println!(
        "[bench] determinism sequential: identical={} (differing_queries={}/{})",
        seq_same, seq_diff, queries
    );
    assert!(
        seq_same,
        "顺序建图两次结果不一致（固定种子确定性 sanity check 失败）: {}/{} 查询不同",
        seq_diff, queries
    );

    // 并行确定性：线程调度影响完成顺序，需实测
    let (par_same, queries, par_diff) = list_identity(&q_par1, &q_par2);
    println!(
        "[bench] determinism parallel: identical={} (differing_queries={}/{})",
        par_same, par_diff, queries
    );

    // top-10 近邻重合率：(b) 相对 (a)
    let (overlap_1, queries) = top_k_overlap_rate(&q_seq1, &q_par1);
    let (overlap_2, _) = top_k_overlap_rate(&q_seq2, &q_par2);
    println!(
        "[bench] top-{} neighbour overlap seq#1 vs par#1: {:.2}% ({} queries)",
        TOP_K,
        overlap_1 * 100.0,
        queries
    );
    println!(
        "[bench] top-{} neighbour overlap seq#2 vs par#2: {:.2}%",
        TOP_K,
        overlap_2 * 100.0
    );
    let seq_total = (seq_ms_1 + seq_ms_2) as f64;
    let par_total = (par_ms_1 + par_ms_2) as f64;
    println!(
        "[bench] wall-clock ratio sequential/parallel (sum of 2 runs): {:.2}x ({:.0} ms / {:.0} ms)",
        seq_total / par_total.max(1.0),
        seq_total,
        par_total
    );
}
