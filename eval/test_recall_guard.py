#!/usr/bin/env python3
# -*- coding: utf-8 -*-
"""recall_guard 查询构造与分层抽样的纯标准库回归测试。"""
import contextlib
import json
import os
import sqlite3
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
import recall_guard as rg


def _json_resp(payload):
    """构造 urlopen 返回值：只需 .read() 返回 JSON 字节。"""
    class _Resp:
        def read(self):
            return json.dumps(payload, ensure_ascii=False).encode("utf-8")

    return _Resp()


def _recall_ok(results):
    inner = json.dumps({"results": results}, ensure_ascii=False)
    return {"jsonrpc": "2.0", "id": 1,
            "result": {"content": [{"type": "text", "text": inner}]}}


def _rpc_error(code=-32001, message="Authentication failed."):
    return {"jsonrpc": "2.0", "id": 1,
            "error": {"code": code, "message": message}}


def _write_env_file(path, admin_key=None):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w", encoding="utf-8") as f:
        if admin_key is not None:
            f.write(f"MEMORIA_ADMIN_KEY={admin_key}\n")


@contextlib.contextmanager
def _isolated_home(home, memoria_env=None):
    """把 HOME/USERPROFILE（及可选 MEMORIA_ENV_PATH）隔离到临时目录。"""
    with mock.patch.dict(os.environ, {}, clear=False):
        os.environ["HOME"] = home
        os.environ["USERPROFILE"] = home
        if memoria_env is None:
            os.environ.pop("MEMORIA_ENV_PATH", None)
        else:
            os.environ["MEMORIA_ENV_PATH"] = memoria_env
        yield


def _probe_fake(accepted_keys, calls=None):
    """假鉴权探针：accepted_keys 之外的密钥返回 JSON-RPC -32001。"""
    def fake_urlopen(req, timeout=None):
        if calls is not None:
            calls.append((dict(req.headers),
                          json.loads(req.data.decode("utf-8"))))
        hdrs = {k.lower(): v for k, v in req.headers.items()}
        if hdrs.get("x-agent-key") in accepted_keys:
            return _json_resp({"jsonrpc": "2.0", "id": 1,
                               "result": {"content": []}})
        return _json_resp(_rpc_error())

    return fake_urlopen


class QueryConstructionTest(unittest.TestCase):
    def test_content_query_ignores_tags_and_normalizes_whitespace(self):
        content = "  第一行\n\t第二行  " + "长" * 80
        self.assertEqual(rg.extract_content_query(content),
                         "第一行 第二行 " + "长" * 32)

    def test_doc_block_query_strips_metadata_and_section_heading(self):
        content = ("[文档块 4/5] oncall/oncall-2026-10-21-1729.md · Ops 值班报告 "
                   "2026-10-21 17:29 › ⏳ 还有什么\n\n## ⏳ 还有什么\n\n"
                   "- 上述问题超出自动处置范围，等技术人员处理后再自动恢复正常\n")
        self.assertEqual(rg.extract_content_query(content),
                         "上述问题超出自动处置范围，等技术人员处理后再自动恢复正常")

    def test_doc_block_query_uses_quote_line_when_no_section_marker(self):
        content = ("[文档块 1/5] oncall/oncall-2026-10-16-1529.md · Ops 值班报告 "
                   "2026-10-16 15:29\n\n# Ops 值班报告 2026-10-16 15:29\n\n"
                   "> **总结论：🔴 需要技术人员——存在无法自动处置的故障**\n")
        self.assertEqual(rg.extract_content_query(content),
                         "总结论：🔴 需要技术人员——存在无法自动处置的故障")

    def test_full_document_query_strips_front_matter(self):
        content = ("[文档] oncall/oncall-2026-10-23-2329.md\n类型: text\n字符: 1629\n"
                   "分块: 5\n路径: text-only/agent_xujiayan/oncall-2026-10-23-2329.md\n"
                   "---\n# Ops 值班报告 2026-10-23 23:29\n\n## 🔍 发现了什么\n\n"
                   "- 漂移核验文件369小时未更新，快处理（容忍240小时）\n")
        self.assertEqual(rg.extract_content_query(content),
                         "漂移核验文件369小时未更新，快处理（容忍240小时）")

    def test_doc_query_falls_back_when_only_headings(self):
        self.assertEqual(rg.extract_content_query("[文档块 1/1] a.md\n# 仅标题\n"),
                         "# 仅标题")

    def test_tag_query_filters_metadata_and_generic_tags(self):
        tags = '["signal:num:42","occurred:2026-10-30","auto_consolidated",'
        tags += '"pattern","项目A","召回"]'
        self.assertEqual(rg.extract_tag_query(tags), "项目A 召回")

    def test_tag_query_empty_after_filter(self):
        self.assertEqual(rg.extract_tag_query('["signal:date:2026-10-30","pattern"]'), "")
        self.assertEqual(rg.extract_tag_query("[]"), "")


class StratifiedSamplingTest(unittest.TestCase):
    def test_quota_largest_remainder(self):
        counts = {"empty": 6, "auto_consolidated": 3, "normal": 3}
        self.assertEqual(rg.stratified_quotas(counts, 6),
                         {"empty": 3, "auto_consolidated": 1, "normal": 2})
        self.assertEqual(sum(rg.stratified_quotas(counts, 80).values()), 12)
        self.assertEqual(rg.stratified_quotas(counts, 0),
                         {"empty": 0, "auto_consolidated": 0, "normal": 0})

    def test_sample_memories_uses_active_population_and_layers(self):
        with tempfile.TemporaryDirectory() as td:
            db = os.path.join(td, "guard.db")
            con = sqlite3.connect(db)
            con.execute("""CREATE TABLE memories (
                id TEXT PRIMARY KEY, namespace TEXT, content TEXT, tags TEXT,
                superseded_by TEXT, valid_to TEXT)""")
            rows = []
            for kind, tags, count in (
                    ("e", "[]", 6),
                    ("a", '["auto_consolidated"]', 3),
                    ("n", '["项目A"]', 3)):
                for i in range(count):
                    rows.append((f"{kind}{i}", rg.NS, f"content-{kind}-{i}", tags,
                                 None, None))
            rows.extend([
                ("superseded", rg.NS, "old", "[]", "e0", None),
                ("expired", rg.NS, "expired", "[]", None, "2000-01-01 00:00:00"),
            ])
            con.executemany("INSERT INTO memories VALUES (?,?,?,?,?,?)", rows)
            con.commit()
            con.close()

            sampled = rg.sample_memories(db, 6)
            self.assertEqual(len(sampled), 6)
            actual = {"empty": 0, "auto_consolidated": 0, "normal": 0}
            for _, _, tags in sampled:
                actual[rg.tag_kind(tags)] += 1
            self.assertEqual(actual, {"empty": 3, "auto_consolidated": 1, "normal": 2})
            self.assertNotIn("superseded", {r[0] for r in sampled})
            self.assertNotIn("expired", {r[0] for r in sampled})


class RecallTopkRpcErrorTest(unittest.TestCase):
    def test_jsonrpc_error_raises_guard_rpc_error(self):
        with mock.patch.object(rg.urllib.request, "urlopen",
                               return_value=_json_resp(_rpc_error())):
            with self.assertRaises(rg.GuardRpcError) as cm:
                rg.recall_topk("测试查询", "fake-key")
        self.assertEqual(cm.exception.code, -32001)
        self.assertIn("Authentication failed", cm.exception.message)

    def test_normal_response_unchanged(self):
        payload = _recall_ok([{"memory_id": "m1"}, {"memory_id": "m2"}])
        with mock.patch.object(rg.urllib.request, "urlopen",
                               return_value=_json_resp(payload)):
            self.assertEqual(rg.recall_topk("测试查询", "fake-key"),
                             [{"memory_id": "m1"}, {"memory_id": "m2"}])


class ResolveAdminKeyTest(unittest.TestCase):
    def test_rejected_first_candidate_falls_back_with_warning(self):
        with tempfile.TemporaryDirectory() as td:
            home = os.path.join(td, "home")
            stale_env = os.path.join(td, "stale.env")
            _write_env_file(stale_env, "stale-key")
            auth_env = os.path.join(home, ".svc-secrets", "agent-core.env")
            _write_env_file(auth_env, "good-key")
            calls = []
            with _isolated_home(home, stale_env):
                with mock.patch.object(
                        rg.urllib.request, "urlopen",
                        side_effect=_probe_fake({"good-key"}, calls)):
                    key, path, warns = rg.resolve_admin_key()
            self.assertEqual(key, "good-key")
            self.assertEqual(path, auth_env)
            self.assertTrue(any(stale_env in w and "-32001" in w
                                for w in warns))
            self.assertEqual(len(calls), 2)
            headers, body = calls[0]
            hdrs = {k.lower(): v for k, v in headers.items()}
            self.assertEqual(hdrs.get("x-agent-id"), "admin")
            self.assertEqual(body["method"], "tools/call")
            self.assertEqual(body["params"]["name"], "get_allowed_ns")
            self.assertEqual(body["params"]["arguments"], {})

    def test_missing_memoria_env_path_skipped(self):
        with tempfile.TemporaryDirectory() as td:
            home = os.path.join(td, "home")
            auth_env = os.path.join(home, ".svc-secrets", "agent-core.env")
            _write_env_file(auth_env, "good-key")
            missing = os.path.join(td, "missing.env")
            with _isolated_home(home, missing):
                with mock.patch.object(
                        rg.urllib.request, "urlopen",
                        side_effect=_probe_fake({"good-key"})):
                    key, path, warns = rg.resolve_admin_key()
            self.assertEqual(key, "good-key")
            self.assertEqual(path, auth_env)
            self.assertFalse(any(missing in w for w in warns))

    def test_empty_key_candidate_warns_and_continues(self):
        with tempfile.TemporaryDirectory() as td:
            home = os.path.join(td, "home")
            empty_env = os.path.join(td, "empty.env")
            _write_env_file(empty_env)
            auth_env = os.path.join(home, ".svc-secrets", "agent-core.env")
            _write_env_file(auth_env, "good-key")
            with _isolated_home(home, empty_env):
                with mock.patch.object(
                        rg.urllib.request, "urlopen",
                        side_effect=_probe_fake({"good-key"})):
                    key, path, warns = rg.resolve_admin_key()
            self.assertEqual(key, "good-key")
            self.assertEqual(path, auth_env)
            self.assertTrue(any(empty_env in w for w in warns))

    def test_all_rejected_raises_guard_auth_error(self):
        with tempfile.TemporaryDirectory() as td:
            home = os.path.join(td, "home")
            stale_env = os.path.join(td, "stale.env")
            _write_env_file(stale_env, "k1")
            _write_env_file(
                os.path.join(home, ".svc-secrets", "agent-core.env"), "k2")
            _write_env_file(
                os.path.join(home, ".svc-secrets", "memoria.env"), "k3")
            with _isolated_home(home, stale_env):
                with mock.patch.object(
                        rg.urllib.request, "urlopen",
                        side_effect=_probe_fake(set())):
                    with self.assertRaises(rg.GuardAuthError) as cm:
                        rg.resolve_admin_key()
            self.assertTrue(cm.exception.message)


class MonitorErrorTest(unittest.TestCase):
    def _run_guard(self, rows, recall_fn, expect_exit):
        with tempfile.TemporaryDirectory() as td:
            trend = os.path.join(td, "trend.csv")
            alert = os.path.join(td, "alert.json")
            detail = os.path.join(td, "detail.json")
            env_file = os.path.join(td, "guard.env")
            _write_env_file(env_file, "test-key")
            argv = ["recall_guard.py", "--json-out", detail]
            with mock.patch.dict(os.environ,
                                 {"MEMORIA_ENV_PATH": env_file}):
                with mock.patch.object(rg, "TREND", trend), \
                        mock.patch.object(rg, "ALERT", alert), \
                        mock.patch.object(rg, "sample_memories",
                                          return_value=rows), \
                        mock.patch.object(rg, "resolve_admin_key",
                                          return_value=("test-key", env_file, [])), \
                        mock.patch.object(rg, "recall_topk",
                                          side_effect=recall_fn), \
                        mock.patch.object(sys, "argv", argv):
                    code = None
                    try:
                        rg.main()
                    except SystemExit as e:
                        code = e.code
            self.assertEqual(code, expect_exit)
            with open(alert, encoding="utf-8") as f:
                alert_data = json.load(f)
            with open(trend, encoding="utf-8") as f:
                trend_lines = [ln.strip() for ln in f if ln.strip()]
            return alert_data, trend_lines, env_file

    def _rows(self):
        rows = []
        for i in range(4):
            rows.append((f"m{i}", f"第{i}条正文内容" * 10, f'["标签{i}"]'))
        return rows

    def _mapping(self, rows):
        m = {}
        for mid, content, tags in rows:
            m[content] = mid
            m[rg.extract_content_query(content)] = mid
            tq = rg.extract_tag_query(tags)
            if tq:
                m[tq] = mid
        return m

    def test_all_full_query_rpc_errors_yield_monitor_error(self):
        rows = self._rows()
        mapping = self._mapping(rows)
        full_queries = {content for _, content, _ in rows}

        def recall_fn(query, admin_key, k=10):
            if query in full_queries:
                raise rg.GuardRpcError(-32001, "Authentication failed.")
            return [{"memory_id": mapping[query]}]

        alert, trend, env_file = self._run_guard(rows, recall_fn, expect_exit=2)
        self.assertEqual(alert["status"], "MONITOR_ERROR")
        self.assertEqual(alert["error"], "rpc")
        self.assertEqual(alert["rpc_errors"], 4)
        self.assertEqual(alert["rpc_first_error"]["code"], -32001)
        self.assertEqual(alert["env_path"], env_file)
        self.assertEqual(len(trend), 2)
        parts = trend[-1].split(",")
        self.assertEqual(parts[-1], "MONITOR_ERROR")
        self.assertEqual(parts[4], "0")

    def test_few_rpc_errors_keep_status_and_record_fields(self):
        rows = self._rows()
        mapping = self._mapping(rows)
        bad_query = rg.extract_tag_query(rows[0][2])

        def recall_fn(query, admin_key, k=10):
            if query == bad_query:
                raise rg.GuardRpcError(-32001, "Authentication failed.")
            return [{"memory_id": mapping[query]}]

        alert, trend, env_file = self._run_guard(rows, recall_fn, expect_exit=0)
        self.assertEqual(alert["status"], "OK")
        self.assertEqual(alert["rpc_errors"], 1)
        self.assertEqual(alert["rpc_first_error"]["code"], -32001)
        self.assertEqual(alert["env_path"], env_file)
        self.assertEqual(trend[-1].split(",")[-1], "OK")


class ConsecutiveDegradedTest(unittest.TestCase):
    def _trend(self, td, statuses):
        path = os.path.join(td, "trend.csv")
        with open(path, "w", encoding="utf-8") as f:
            f.write(rg.EXPECTED_HEADER)
            for i, st in enumerate(statuses):
                f.write(f"2026-12-{i + 1:02d} 03:00:00,0.9000,0.7000,0.5000,"
                        f"80,80,50,{st}\n")
        return path

    def test_recall_degraded_rows_still_count(self):
        with tempfile.TemporaryDirectory() as td:
            p = self._trend(td, ["OK", "RECALL_DEGRADED", "RECALL_DEGRADED"])
            self.assertEqual(rg.count_consecutive_degraded(p), 2)

    def test_monitor_error_breaks_and_is_not_counted(self):
        with tempfile.TemporaryDirectory() as td:
            p = self._trend(td, ["OK", "RECALL_DEGRADED", "MONITOR_ERROR"])
            self.assertEqual(rg.count_consecutive_degraded(p), 0)
            p = self._trend(td, ["OK", "RECALL_DEGRADED", "MONITOR_ERROR",
                                 "RECALL_DEGRADED", "SEMANTIC_DEGRADED"])
            self.assertEqual(rg.count_consecutive_degraded(p), 2)


if __name__ == "__main__":
    unittest.main()
