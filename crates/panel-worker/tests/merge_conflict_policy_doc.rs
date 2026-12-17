//! Ticket 04: 文档冲突并集政策的验收测试。
//!
//! 政策文档（`docs/merge-conflict-policy.md`）是票 03 冲突解析 agent 的执行依据：
//! 必须存在、包含白名单 + 三份文件的并集规则 + 「白名单之外一律不自动解」，
//! 且被仓库索引（`AGENTS.md`）引用，后来者能找到。

use std::path::PathBuf;

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("repo root must exist")
}

fn policy() -> String {
    let path = repo_root().join("docs/merge-conflict-policy.md");
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("政策文档 {:?} 必须存在: {e}", path))
}

#[test]
fn policy_whitelists_exactly_the_three_document_union_files() {
    let doc = policy();
    for file in [".gitignore", "GLOSSARY.md", "docs/STATUS.md"] {
        assert!(doc.contains(file), "白名单必须包含 {file}");
    }
}

#[test]
fn policy_states_union_rules_for_each_whitelisted_file() {
    let doc = policy();
    // .gitignore：同一语义行取任一方，不重复加行
    assert!(
        doc.contains(".gitignore") && doc.contains("并集"),
        ".gitignore 需有并集规则"
    );
    // GLOSSARY.md：术语并集、重叠取更全/更新的一方
    assert!(
        doc.contains("GLOSSARY.md") && doc.contains("更全"),
        "GLOSSARY.md 需有术语并集与取更全/更新定义的规则"
    );
    // docs/STATUS.md：条目并集、阶段记录按时间追加
    assert!(
        doc.contains("docs/STATUS.md") && doc.contains("追加"),
        "docs/STATUS.md 需有条目并集与按时间追加的规则"
    );
}

#[test]
fn policy_forbids_auto_resolution_outside_the_whitelist() {
    let doc = policy();
    assert!(
        doc.contains("不自动解决") || doc.contains("不自动解"),
        "必须写明白名单之外一律不自动解（代码/协议/配置行为冲突必须问 Commander）"
    );
}

#[test]
fn policy_requires_re_running_acceptance_after_resolution() {
    let doc = policy();
    assert!(
        doc.contains("acceptance_cmds"),
        "解决冲突后必须重跑验收（acceptance_cmds），与票 03 一致"
    );
}

#[test]
fn policy_is_referenced_from_the_repo_agent_index() {
    let agents_md =
        std::fs::read_to_string(repo_root().join("AGENTS.md")).expect("AGENTS.md must exist");
    assert!(
        agents_md.contains("docs/merge-conflict-policy.md"),
        "AGENTS.md 必须引用 docs/merge-conflict-policy.md，后来者才能找到政策"
    );
}
