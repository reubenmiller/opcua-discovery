//! End-to-end tests for `browse --output tedge-dot-namespace`: the file
//! validates against tedge-dot's namespace-file schema, lists parents first,
//! and proposes the same points as the point-library output.

mod common;

use std::collections::HashSet;
use std::path::Path;

use common::{TEST_NS, run_cli};

const NAMESPACE_SCHEMA: &str = include_str!("fixtures/tedge-dot/namespace-file.schema.json");
const CONFIG_SCHEMA: &str = include_str!("fixtures/tedge-dot/config.schema.json");

/// Validate `file` against the vendored schemas; every violation, joined.
fn validate(file: &serde_json::Value) -> Result<(), String> {
    let config: serde_json::Value = serde_json::from_str(CONFIG_SCHEMA).unwrap();
    let id = config["$id"].as_str().unwrap().to_string();
    let registry = jsonschema::Registry::new()
        .add(id, jsonschema::Resource::from_contents(config))
        .and_then(|b| b.prepare())
        .unwrap();
    let schema: serde_json::Value = serde_json::from_str(NAMESPACE_SCHEMA).unwrap();
    let validator = jsonschema::options()
        .with_registry(&registry)
        .build(&schema)
        .unwrap();
    let errors: Vec<String> = validator
        .iter_errors(file)
        .map(|e| format!("{e} at {}", e.instance_path()))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn scan(endpoint: &str, file: &Path, extra: &[&str]) -> std::process::Output {
    let mut args = vec![
        "browse",
        endpoint,
        "--output",
        "tedge-dot-namespace",
        "--file",
        file.to_str().unwrap(),
    ];
    if !extra.contains(&"--depth") {
        args.extend_from_slice(&["--depth", "unlimited"]);
    }
    args.extend_from_slice(extra);
    run_cli(&args)
}

fn read(path: &Path) -> serde_json::Value {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).expect("file is JSON")
}

fn assert_ok(out: &std::process::Output) {
    assert!(
        out.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn nodes(file: &serde_json::Value) -> &Vec<serde_json::Value> {
    file["nodes"].as_array().unwrap()
}

#[test]
fn namespace_file_validates_and_lists_parents_first() {
    let endpoint = common::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plc.json");
    assert_ok(&scan(&endpoint, &path, &["--include", "Factory/**"]));
    let file = read(&path);
    validate(&file).unwrap_or_else(|e| panic!("{e}\n{file:#}"));

    assert_eq!(file["format"], "tedge-dot-namespace");
    assert_eq!(file["version"], 1);
    assert_eq!(file["server"]["endpoint"], endpoint.as_str());
    assert_eq!(file["scan"]["depth"], "unlimited");
    assert_eq!(file["scan"]["include"][0], "Factory/**");

    let mut seen: HashSet<&str> = HashSet::new();
    for (i, n) in nodes(&file).iter().enumerate() {
        let id = n["id"].as_str().unwrap();
        match n.get("parent") {
            None => assert_eq!(i, 0, "only the root has no parent: {n}"),
            Some(p) => assert!(
                seen.contains(p.as_str().unwrap()),
                "parent after child: {n}"
            ),
        }
        assert!(seen.insert(id), "duplicate id {id}");
        assert!(
            !(n.get("points").is_some() && n.get("skipped").is_some()),
            "points and skipped: {n}"
        );
    }
    assert_eq!(nodes(&file)[0]["id"], "i=85");

    // Test-namespace ids carry the URI, not an index.
    let temperature = nodes(&file)
        .iter()
        .find(|n| n["display_name"] == "Temperature")
        .expect("Temperature node");
    assert_eq!(
        temperature["id"],
        format!("nsu={TEST_NS};s=Temperature").as_str()
    );
    assert_eq!(temperature["node_class"], "Variable");
    let point = &temperature["points"][0];
    assert_eq!(point["id"], "temperature");
    assert_eq!(point["datatype"], "float64");
    let ns = file["namespaces"]
        .as_array()
        .unwrap()
        .iter()
        .position(|u| u == TEST_NS)
        .unwrap();
    assert_eq!(
        point["address"]["node_id"],
        format!("ns={ns};s=Temperature").as_str()
    );
}

#[test]
fn proposed_points_match_the_point_library() {
    let endpoint = common::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plc.json");
    // Factory (scalars) and Plant (structures, enumerations, methods).
    assert_ok(&scan(
        &endpoint,
        &path,
        &["--include", "Factory/**", "--include", "Plant/**"],
    ));
    let library = dir.path().join("lib.toml");
    assert_ok(&run_cli(&[
        "browse",
        &endpoint,
        "--depth",
        "unlimited",
        "--include",
        "Factory/**",
        "--include",
        "Plant/**",
        "--output",
        "tedge-dot",
        "--file",
        library.to_str().unwrap(),
    ]));

    let mut proposed: Vec<serde_json::Value> = nodes(&read(&path))
        .iter()
        .filter_map(|n| n["points"].as_array())
        .flatten()
        .cloned()
        .collect();
    let doc: toml::Table = std::fs::read_to_string(&library).unwrap().parse().unwrap();
    let mut written: Vec<serde_json::Value> = doc["point"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| serde_json::to_value(p).unwrap())
        .collect();
    let by_id =
        |a: &serde_json::Value, b: &serde_json::Value| a["id"].as_str().cmp(&b["id"].as_str());
    proposed.sort_by(by_id);
    written.sort_by(by_id);
    assert_eq!(proposed, written);
    // The Plant part really brought field and method points.
    assert!(proposed.iter().any(|p| p["address"].get("field").is_some()));
    assert!(proposed.iter().any(|p| p["access"] == "call_method"));
    validate(&read(&path)).unwrap();
}

#[test]
fn depth_limit_marks_the_objects_it_did_not_open() {
    let endpoint = common::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plc.json");
    // Depth 1 lists the children of Objects without opening them; keep the
    // objects so there is something to list.
    assert_ok(&scan(
        &endpoint,
        &path,
        &["--depth", "1", "--type", "Object"],
    ));
    let file = read(&path);
    validate(&file).unwrap();
    let factory = nodes(&file)
        .iter()
        .find(|n| n["browse_name"] == "Factory")
        .expect("Factory folder");
    assert_eq!(factory["truncated"], "depth");
}

#[test]
fn child_limit_marks_the_node() {
    let endpoint = common::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plc.json");
    // Objects has several children; keep objects so the one kept is listed.
    assert_ok(&scan(
        &endpoint,
        &path,
        &["--max-children", "1", "--type", "Object"],
    ));
    let file = read(&path);
    validate(&file).unwrap();
    assert_eq!(file["scan"]["max_children"], 1);
    assert!(
        nodes(&file)
            .iter()
            .any(|n| n["truncated"] == "max_children"),
        "{file:#}"
    );
}

#[test]
fn empty_scan_writes_nothing() {
    let endpoint = common::start();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plc.json");
    let out = scan(&endpoint, &path, &["--include", "NoSuchFolder/**"]);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("found no node"), "{stderr}");
    assert!(!path.exists());
}
