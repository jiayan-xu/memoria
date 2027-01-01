pub mod cooccur;
pub mod hybrid;
pub mod importance;
pub mod keyword;
pub mod rrf;
pub mod semantic;
pub mod semantic_edges;
pub mod temporal;
pub mod text_signals;

// Re-exports for use by lib.rs
pub use self::hybrid::{RecallReport, hybrid_search_reported};
pub use self::keyword::SignalResult;
pub use self::rrf::{FusedResult, graph_expand, rrf_merge};

#[cfg(test)]
mod soft_signal_tests {
    use super::*;
    use crate::storage::{
        SqlitePool, create_pool, init_core_tables, migrate_extract_fields, migrate_phasea_p1,
    };

    fn test_pool(tag: &str) -> SqlitePool {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let db = format!(
            "file:memoria_soft_signal_{tag}_{}_{}?mode=memory&cache=shared",
            std::process::id(),
            seq
        );
        let pool = create_pool(&db, 4).expect("pool");
        init_core_tables(&pool).expect("core tables");
        migrate_extract_fields(&pool).expect("extract fields");
        migrate_phasea_p1(&pool).expect("phasea p1");
        pool
    }

    fn insert(
        pool: &SqlitePool,
        id: &str,
        created_at: &str,
        importance: i64,
        confirm_status: Option<&str>,
        memory_type: Option<&str>,
    ) {
        pool.get()
            .unwrap()
            .execute(
                "INSERT INTO memories(id, namespace, content, category, tier, importance, \
                 decay_factor, created_at, confirm_status, memory_type) \
                 VALUES(?1, 'ns', ?2, 'fact', 'hot', ?3, 1.0, ?4, ?5, ?6)",
                rusqlite::params![
                    id,
                    format!("content-{id}"),
                    importance,
                    created_at,
                    confirm_status,
                    memory_type
                ],
            )
            .unwrap();
    }

    #[test]
    fn soft_signals_do_not_waste_slots_on_rejected_or_document_rows() {
        let pool = test_pool("slots");
        // 插入顺序让 rejected 行 rowid 最小：category_search 的 LIMIT 1
        // 在缺状态过滤时会优先命中它。
        insert(
            &pool,
            "m-rejected",
            "2026-12-30T00:00:00",
            5,
            Some("rejected"),
            None,
        );
        insert(
            &pool,
            "m-document",
            "2026-06-01T00:00:00",
            4,
            Some("active"),
            Some("document"),
        );
        insert(
            &pool,
            "m-active",
            "2020-01-01T00:00:00",
            3,
            Some("active"),
            None,
        );

        let temporal = temporal::temporal_search(&pool, "ns", 1).expect("temporal");
        assert_eq!(temporal.len(), 1);
        assert_eq!(
            temporal[0].memory_id, "m-active",
            "temporal: rejected 行（created_at 最新）不应占掉名额"
        );

        let importance = importance::importance_search(&pool, "ns", 1).expect("importance");
        assert_eq!(importance.len(), 1);
        assert_eq!(
            importance[0].memory_id, "m-active",
            "importance: rejected 行（importance 最高）不应占掉名额"
        );

        let category = importance::category_search(&pool, "事实", "ns", 1).expect("category");
        assert_eq!(category.len(), 1);
        assert_eq!(
            category[0].memory_id, "m-active",
            "category: rejected 行（rowid 最前）不应占掉名额"
        );
    }
}
