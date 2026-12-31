//! 文档级删除 HTTP 集成测试：真实 axum 路由 + reqwest 请求 + SQLite 表残留核对。
//!
//! 运行：`cargo test --test document_delete_api`
//! 覆盖：确认头 428、鉴权 401、未知 id 404、成功删除全链路清理、0 分块清单、
//! 重复删除 404、同命名空间其它文档不受影响。

use memoria_core::auth;
use memoria_core::search::hybrid::hybrid_search;
use memoria_core::storage;
use memoria_core::vector::HnswIndex;
use memoria_core::vector::persist::{put_hype_stored_vector, put_stored_vector};
use memoria_core::web_api::{self, WebApiState};
use reqwest::header::{HeaderMap, HeaderValue};
use std::io::{Cursor, Write};
use std::sync::Arc;

const DIM: usize = 1024;

fn auth_headers(badge: &auth::AgentBadge, confirm: bool) -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("X-Agent-Id", HeaderValue::from_str(&badge.agent_id).unwrap());
    h.insert("X-Agent-Key", HeaderValue::from_str(&badge.badge_token).unwrap());
    if confirm {
        h.insert("X-Confirm", HeaderValue::from_static("delete-document"));
    }
    h
}

/// 构造最小合法 DOCX：三段 ATX 标题各带长正文，入库后至少 3 个分块。
fn make_docx(marker: &str) -> Vec<u8> {
    let body = format!(
        "# 第一章 {marker}\n\n{} \n\n# 第二章 {marker}\n\n{} \n\n# 第三章 {marker}\n\n{}",
        format!("{marker} 首章正文用于验证全文检索与删除联动。").repeat(3),
        format!("{marker} 次章正文用于验证向量持久表与关系表清理。").repeat(3),
        format!("{marker} 末章正文用于验证其它文档不受本次删除影响。").repeat(3),
    );
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main"><w:body>"#,
    );
    for para in body.lines() {
        if para.trim().is_empty() {
            continue;
        }
        let escaped = para
            .replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;");
        xml.push_str(&format!(
            "<w:p><w:r><w:t xml:space=\"preserve\">{escaped}</w:t></w:r></w:p>"
        ));
    }
    xml.push_str("</w:body></w:document>");

    let mut buf = Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        zip.start_file("word/document.xml", zip::write::SimpleFileOptions::default())
            .unwrap();
        zip.write_all(xml.as_bytes()).unwrap();
        zip.finish().unwrap();
    }
    buf.into_inner()
}

/// 手工拼 multipart body（reqwest 未开 multipart feature，保持零依赖变更）。
fn multipart_docx(namespace: &str, filename: &str, bytes: &[u8]) -> (String, Vec<u8>) {
    let boundary = "----MemoriaDocDelBoundary7MA4YWxkTrZu0gW";
    let mut body = Vec::new();
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"namespace\"\r\n\r\n{namespace}\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/vnd.openxmlformats-officedocument.wordprocessingml.document\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(bytes);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (
        format!("multipart/form-data; boundary={boundary}"),
        body,
    )
}

async fn upload_docx(
    client: &reqwest::Client,
    base: &str,
    badge: &auth::AgentBadge,
    namespace: &str,
    marker: &str,
) -> serde_json::Value {
    let (content_type, body) = multipart_docx(namespace, &format!("{marker}.docx"), &make_docx(marker));
    let resp = client
        .post(format!("{base}/api/documents"))
        .headers(auth_headers(badge, false))
        .header("Content-Type", content_type)
        .body(body)
        .send()
        .await
        .unwrap();
    let status = resp.status();
    let text = resp.text().await.unwrap();
    assert_eq!(status, 200, "POST /api/documents 应成功: {text}");
    serde_json::from_str(&text).unwrap()
}

fn rowids(conn: &rusqlite::Connection, ids: &[String]) -> Vec<i64> {
    let mut out = Vec::new();
    for id in ids {
        let rowid: i64 = conn
            .query_row(
                "SELECT rowid FROM memories WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap_or_else(|e| panic!("查 rowid 失败 id={id}: {e}"));
        out.push(rowid);
    }
    out
}

fn count_in(conn: &rusqlite::Connection, table: &str, col: &str, ids: &[String]) -> i64 {
    assert!(!ids.is_empty(), "count_in 需要非空 id 列表");
    let placeholders = vec!["?"; ids.len()].join(",");
    let sql = format!("SELECT COUNT(*) FROM {table} WHERE {col} IN ({placeholders})");
    let params: Vec<&dyn rusqlite::types::ToSql> =
        ids.iter().map(|s| s as &dyn rusqlite::types::ToSql).collect();
    conn.query_row(&sql, params.as_slice(), |r| r.get(0))
        .unwrap_or_else(|e| panic!("count {table}.{col} 失败: {e}"))
}

fn count_fts_rows(conn: &rusqlite::Connection, rowids: &[i64]) -> i64 {
    let placeholders = vec!["?"; rowids.len()].join(",");
    let sql = format!("SELECT COUNT(*) FROM memories_fts WHERE rowid IN ({placeholders})");
    let params: Vec<&dyn rusqlite::types::ToSql> =
        rowids.iter().map(|i| i as &dyn rusqlite::types::ToSql).collect();
    conn.query_row(&sql, params.as_slice(), |r| r.get(0))
        .unwrap_or_else(|e| panic!("count memories_fts 失败: {e}"))
}

#[tokio::test]
async fn delete_document_endpoint_cleans_manifest_chunks_and_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("memoria.db");
    let pool = storage::create_pool(db_path.to_str().unwrap(), 4).unwrap();
    storage::init_schema(&pool).unwrap();
    storage::init_core_tables(&pool).unwrap();
    auth::init_auth_tables(&pool).unwrap();
    let badge = auth::register_agent(&pool, "doc-del-admin", "Admin", &["*"], "admin").unwrap();

    let hnsw = Arc::new(HnswIndex::new());
    let state = Arc::new(WebApiState {
        pool: pool.clone(),
        auth_pool: pool.clone(),
        doc_dir: dir.path().join("documents"),
        hnsw: hnsw.clone(),
        embedding_url: String::new(),
        http_client: reqwest::Client::builder().no_proxy().build().unwrap(),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = web_api::build_web_api_routes(state);
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let ns = "agent/doc-del-test";
    let vec = vec![0.01_f32; DIM];

    // ── 1. 入库两份多分块文档（A 为删除目标，B 用于隔离性验证）──
    let a = upload_docx(&client, &base, &badge, ns, "ZZDELDOCALPHA").await;
    let b = upload_docx(&client, &base, &badge, ns, "ZZKEEPDOCBETA").await;
    let a_id = a["manifest_id"].as_str().unwrap().to_string();
    let b_id = b["manifest_id"].as_str().unwrap().to_string();
    let a_chunks: Vec<String> = a["chunk_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    let b_chunks: Vec<String> = b["chunk_ids"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert!(a_chunks.len() >= 2, "目标文档应有多个分块");
    assert!(b_chunks.len() >= 2, "对照文档应有多个分块");
    let mut a_ids = vec![a_id.clone()];
    a_ids.extend(a_chunks.iter().cloned());
    let mut b_ids = vec![b_id.clone()];
    b_ids.extend(b_chunks.iter().cloned());

    // 模拟写入侧可能产生的关联数据：向量、HyPE 向量、关系边、实体提及、衰减日志。
    {
        let conn = pool.get().unwrap();
        for id in &a_ids {
            put_stored_vector(&pool, id, ns, &vec).unwrap();
            put_hype_stored_vector(&pool, id, ns, &vec).unwrap();
            conn.execute(
                "INSERT INTO decay_log(memory_id, old_tier, new_tier, reason) VALUES (?1,'hot','warm','seed')",
                [id],
            )
            .unwrap();
        }
        for id in &b_ids {
            put_stored_vector(&pool, id, ns, &vec).unwrap();
            put_hype_stored_vector(&pool, id, ns, &vec).unwrap();
        }
        conn.execute(
            "INSERT INTO entities(id, namespace, entity_type, name) VALUES ('doc-del-ent', ?1, 'concept', 'test')",
            [ns],
        )
        .unwrap();
        for id in &a_ids {
            conn.execute(
                "INSERT INTO entity_mentions(entity_id, memory_id, context, namespace) VALUES ('doc-del-ent', ?1, 'seed', ?2)",
                rusqlite::params![id, ns],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO memory_relations(namespace, source_id, target_id, relation_type, weight) VALUES (?1, ?2, ?3, 'semantic_related', 0.7)",
            rusqlite::params![ns, &a_id, &a_chunks[0]],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_relations(namespace, source_id, target_id, relation_type, weight) VALUES (?1, ?2, ?3, 'semantic_related', 0.7)",
            rusqlite::params![ns, &b_id, &b_chunks[0]],
        )
        .unwrap();
    }
    let a_rowids = {
        let conn = pool.get().unwrap();
        rowids(&conn, &a_ids)
    };
    let before = hybrid_search(&pool, "ZZDELDOCALPHA", ns, 20, Some(&hnsw), None, None, None, false)
        .unwrap();
    assert!(
        a_ids.iter().all(|id| before.iter().any(|r| &r.memory_id == id)),
        "删除前检索应命中目标文档清单与全部分块"
    );

    // ── 2. 前置条件与鉴权 ──
    let req = || {
        client
            .delete(format!("{base}/api/documents"))
            .query(&[("id", a_id.as_str())])
    };
    assert_eq!(
        req().headers(auth_headers(&badge, false)).send().await.unwrap().status(),
        reqwest::StatusCode::PRECONDITION_REQUIRED,
        "缺 X-Confirm 返回 428"
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/documents"))
            .query(&[("id", a_id.as_str())])
            .header("X-Confirm", "delete-document")
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED,
        "无鉴权与 /api/memories 一致返回 401"
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/documents"))
            .query(&[("id", "unknown-doc-id")])
            .headers(auth_headers(&badge, true))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND,
        "未知 doc_id 返回 404"
    );

    // ── 3. 成功删除：响应、检索、清单、各表残留 ──
    let resp = req().headers(auth_headers(&badge, true)).send().await.unwrap();
    assert_eq!(resp.status(), 200, "成功删除返回 200");
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["doc_id"], a_id);
    assert_eq!(body["deleted_chunks"], a_chunks.len());

    let docs: serde_json::Value = client
        .get(format!("{base}/api/documents"))
        .query(&[("namespace", ns)])
        .headers(auth_headers(&badge, false))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let listed: Vec<&str> = docs["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["id"].as_str().unwrap())
        .collect();
    assert!(!listed.contains(&a_id.as_str()), "清单不再列出已删文档");
    assert!(listed.contains(&b_id.as_str()), "对照文档仍在清单中");

    let after = hybrid_search(&pool, "ZZDELDOCALPHA", ns, 20, Some(&hnsw), None, None, None, false)
        .unwrap();
    assert!(
        after.iter().all(|r| !a_ids.contains(&r.memory_id)),
        "删除后检索不得返回目标文档任何块"
    );
    let keep = hybrid_search(&pool, "ZZKEEPDOCBETA", ns, 20, Some(&hnsw), None, None, None, false)
        .unwrap();
    assert_eq!(
        keep.iter().filter(|r| b_ids.contains(&r.memory_id)).count(),
        b_ids.len(),
        "同命名空间另一文档的块不受影响"
    );

    {
        let conn = pool.get().unwrap();
        assert_eq!(count_in(&conn, "memories", "id", &a_ids), 0, "memories 残留");
        assert_eq!(count_fts_rows(&conn, &a_rowids), 0, "memories_fts 残留");
        assert_eq!(count_in(&conn, "memory_vectors", "id", &a_ids), 0, "memory_vectors 残留");
        assert_eq!(count_in(&conn, "memory_hype_vectors", "id", &a_ids), 0, "memory_hype_vectors 残留");
        assert_eq!(
            count_in(&conn, "memory_relations", "source_id", &a_ids)
                + count_in(&conn, "memory_relations", "target_id", &a_ids),
            0,
            "memory_relations 残留"
        );
        assert_eq!(count_in(&conn, "entity_mentions", "memory_id", &a_ids), 0, "entity_mentions 残留");
        assert_eq!(count_in(&conn, "decay_log", "memory_id", &a_ids), 0, "decay_log 残留");
        // 对照文档完整保留
        assert_eq!(count_in(&conn, "memories", "id", &b_ids), b_ids.len() as i64);
        assert_eq!(count_in(&conn, "memory_vectors", "id", &b_ids), b_ids.len() as i64);
        assert_eq!(count_in(&conn, "memory_hype_vectors", "id", &b_ids), b_ids.len() as i64);
    }

    // 重复删除 → 404
    assert_eq!(
        req().headers(auth_headers(&badge, true)).send().await.unwrap().status(),
        reqwest::StatusCode::NOT_FOUND,
        "重复删除已删文档返回 404"
    );

    // ── 4. 只有清单、没有分块的文档可删（deleted_chunks = 0）──
    let zero_id = "doc-del-zero-chunks";
    {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content, memory_type, parent_id) VALUES (?1, ?2, '[文档] 冒烟残留', 'document', NULL)",
            rusqlite::params![zero_id, ns],
        )
        .unwrap();
    }
    let resp = client
        .delete(format!("{base}/api/documents"))
        .query(&[("id", zero_id)])
        .headers(auth_headers(&badge, true))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 200);
    let body: serde_json::Value = resp.json().await.unwrap();
    assert_eq!(body["status"], "ok");
    assert_eq!(body["doc_id"], zero_id);
    assert_eq!(body["deleted_chunks"], 0);
    assert_eq!(
        client
            .delete(format!("{base}/api/documents"))
            .query(&[("id", zero_id)])
            .headers(auth_headers(&badge, true))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );

    // ── 5. 非文档记忆不得经此接口删除 ──
    let plain_id = "doc-del-plain-memory";
    {
        let conn = pool.get().unwrap();
        conn.execute(
            "INSERT INTO memories(id, namespace, content) VALUES (?1, ?2, '普通记忆')",
            rusqlite::params![plain_id, ns],
        )
        .unwrap();
    }
    assert_eq!(
        client
            .delete(format!("{base}/api/documents"))
            .query(&[("id", plain_id)])
            .headers(auth_headers(&badge, true))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND,
        "DELETE /api/documents 仅匹配文档清单行"
    );
}
