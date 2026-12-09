use agy_protocol::{list_guide_resources, tools, GUIDES, INSTRUCTIONS};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

#[test]
fn differential_parity_against_node_ground_truth() {
    // Optional legacy Node checkout used as ground truth (`AGY_LEGACY_REPO`,
    // default `../computer-use-agy-legacy` next to this repository).
    let orig_repo: PathBuf = std::env::var_os("AGY_LEGACY_REPO")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../computer-use-agy-legacy"));
    let orig_repo = orig_repo.as_path();
    if !orig_repo.join("src/tools.mjs").exists() {
        eprintln!("skipping Node differential: set AGY_LEGACY_REPO to a legacy checkout");
        return;
    }

    let js = r#"
        import { tools, instructions } from './src/tools.mjs';
        import { guides } from './src/guides.mjs';
        const resources = Object.keys(guides).map(topic => ({
            uri: `agy://guides/${topic}`,
            name: `${topic} guide`,
            mimeType: 'text/plain',
            description: `Load the ${topic} instructions only when needed.`
        }));
        process.stdout.write(JSON.stringify({ tools, instructions, guides, resources }));
    "#;

    let output = Command::new("node")
        .args(["--input-type=module", "-e", js])
        .current_dir(orig_repo)
        .output()
        .expect("node must run against ground-truth repo");

    assert!(
        output.status.success(),
        "node failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let gt: Value = serde_json::from_slice(&output.stdout).expect("valid ground-truth JSON");

    // 1. Server instructions exact match
    assert_eq!(gt["instructions"].as_str().unwrap(), INSTRUCTIONS);

    // 2. All 11 guides & resources/list exact match
    let rust_resources = serde_json::to_value(list_guide_resources()).unwrap();
    assert_eq!(gt["resources"], rust_resources, "resources/list mismatch");
    for (topic, text) in GUIDES {
        assert_eq!(
            gt["guides"][topic].as_str().unwrap(),
            text,
            "guide mismatch on topic {topic}"
        );
    }

    // 3. All 20 tool definitions (name, description, inputSchema, annotations) exact match
    let gt_tools = gt["tools"].as_array().unwrap();
    let rs_tools = tools();
    assert_eq!(gt_tools.len(), rs_tools.len());
    for (idx, (gt_tool, rs_tool)) in gt_tools.iter().zip(rs_tools.iter()).enumerate() {
        let rs_val = serde_json::to_value(rs_tool).unwrap();
        if gt_tool != &rs_val {
            panic!(
                "Tool #{idx} ({}) differs!\nGround truth:\n{}\nRust:\n{}",
                rs_tool.name,
                serde_json::to_string_pretty(gt_tool).unwrap(),
                serde_json::to_string_pretty(&rs_val).unwrap()
            );
        }
    }
}
