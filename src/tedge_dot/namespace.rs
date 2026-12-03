//! Write a scan as a tedge-dot **namespace file** (tedge-dot
//! `doc/contract/schemas/namespace-file.schema.json`, version 1): the browsed
//! tree, parents first, with the tedge-dot points proposed for each node.
//!
//! ```json
//! { "format": "tedge-dot-namespace", "version": 1, "protocol": "opcua",
//!   "server": { "endpoint": "opc.tcp://plc:4840" },
//!   "namespaces": ["http://opcfoundation.org/UA/", "urn:acme"],
//!   "scan": { "time": "...", "tool": "opcua-scan", "root": "i=85" },
//!   "nodes": [
//!     { "id": "i=85", "browse_name": "Objects", "display_name": "Objects", "node_class": "Object" },
//!     { "id": "nsu=urn:acme;s=T", "parent": "i=85", "node_class": "Variable", ...,
//!       "points": [{ "id": "t", "datatype": "float64", "address": { "node_id": "ns=1;s=T" } }] } ] }
//! ```
//!
//! Node ids carry their namespace URI (`nsu=`), so the tree does not depend on
//! how the server numbers its namespaces. The point tables inside are the ones
//! the point-library writer produces; their `ns=` ids refer to `namespaces`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::str::FromStr;

use opcua::types::NodeId;
use serde_json::{Map, Value, json};

use super::library::{Proposal, propose};
use super::schema::Schema;
use crate::export::NodeRecord;
use crate::opcua::namespaces::NamespaceTable;
use crate::scanner::Truncation;

/// The `format` of a namespace file.
pub const FORMAT: &str = "tedge-dot-namespace";
/// The format version this module writes.
pub const VERSION: u32 = 1;

/// The scanned server, for the `server` block.
#[derive(Debug, Clone, Default)]
pub struct ServerBlock {
    pub endpoint: String,
    pub application_uri: Option<String>,
    pub product_name: Option<String>,
}

/// The node the scan started at (the engine does not emit it).
#[derive(Debug, Clone)]
pub struct RootNode {
    pub node_id: NodeId,
    pub browse_name: String,
    pub display_name: String,
    pub node_class: String,
}

/// A node id independent of namespace numbering: `nsu=<uri>;<identifier>`,
/// plain for namespace 0. Text that is not a node id, or names a namespace the
/// table lacks, is returned unchanged.
pub fn portable_id(text: &str, namespaces: &NamespaceTable) -> String {
    let Ok(id) = NodeId::from_str(text) else {
        return text.to_string();
    };
    if id.namespace == 0 {
        return id.to_string();
    }
    match namespaces.uri(id.namespace) {
        Some(uri) => format!("nsu={uri};{}", id.identifier),
        None => text.to_string(),
    }
}

/// The nodes of a tree scan that go into the file, parents first: each node
/// once (first seen wins), the nodes that passed the filters plus the nodes
/// above them, ordered breadth first from `root` in browse order. Nodes that
/// do not hang below `root` are dropped.
pub fn select(records: Vec<NodeRecord>, root: &str) -> Vec<NodeRecord> {
    let mut seen: HashSet<String> = HashSet::new();
    let records: Vec<NodeRecord> = records
        .into_iter()
        .filter(|r| r.node_id != root && seen.insert(r.node_id.clone()))
        .collect();
    let index: HashMap<&str, usize> = records
        .iter()
        .enumerate()
        .map(|(i, r)| (r.node_id.as_str(), i))
        .collect();

    // Keep what matched and every ancestor of it.
    let mut keep = vec![false; records.len()];
    for (i, r) in records.iter().enumerate() {
        if r.tree_only {
            continue;
        }
        let mut at = Some(i);
        while let Some(j) = at {
            if keep[j] {
                break;
            }
            keep[j] = true;
            at = records[j]
                .parent
                .as_deref()
                .and_then(|p| index.get(p).copied());
        }
    }

    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    for (i, r) in records.iter().enumerate() {
        if keep[i]
            && let Some(parent) = r.parent.as_deref()
        {
            children.entry(parent).or_default().push(i);
        }
    }
    let mut order = Vec::new();
    let mut queue: VecDeque<&str> = VecDeque::from([root]);
    while let Some(id) = queue.pop_front() {
        for &i in children.get(id).map(Vec::as_slice).unwrap_or_default() {
            order.push(i);
            queue.push_back(records[i].node_id.as_str());
        }
    }

    let mut slots: Vec<Option<NodeRecord>> = records.into_iter().map(Some).collect();
    order.into_iter().filter_map(|i| slots[i].take()).collect()
}

/// `(variable index, property node id)` of every `EngineeringUnits` property
/// in `nodes`, to read the variables' units from.
pub fn unit_properties(nodes: &[NodeRecord]) -> Vec<(usize, NodeId)> {
    let index: HashMap<&str, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, r)| (r.node_id.as_str(), i))
        .collect();
    nodes
        .iter()
        .filter(|r| r.browse_name == "EngineeringUnits")
        .filter_map(|r| {
            let parent = *index.get(r.parent.as_deref()?)?;
            (nodes[parent].node_class == "Variable")
                .then(|| NodeId::from_str(&r.node_id).ok().map(|id| (parent, id)))
                .flatten()
        })
        .collect()
}

/// Whether `r` is a property of a variable (EngineeringUnits, EURange, ...):
/// metadata of its parent, not a value of its own.
fn is_variable_property(r: &NodeRecord, classes: &HashMap<&str, &str>) -> bool {
    r.node_class == "Variable"
        && r.parent
            .as_deref()
            .and_then(|p| classes.get(p))
            .is_some_and(|c| *c == "Variable")
}

/// The namespace file of `nodes` (from [`select`]).
pub fn build(
    server: &ServerBlock,
    namespaces: &NamespaceTable,
    scan: Map<String, Value>,
    root: &RootNode,
    nodes: &[NodeRecord],
    truncations: &HashMap<NodeId, Truncation>,
    schema: &Schema,
) -> Value {
    let classes: HashMap<&str, &str> = nodes
        .iter()
        .map(|r| (r.node_id.as_str(), r.node_class.as_str()))
        .collect();

    // Propose points for everything but variable properties.
    let eligible: Vec<usize> = (0..nodes.len())
        .filter(|&i| !is_variable_property(&nodes[i], &classes))
        .collect();
    let subset: Vec<NodeRecord> = eligible.iter().map(|&i| nodes[i].clone()).collect();
    let mut proposals: Vec<Proposal> = vec![None; nodes.len()];
    for (i, p) in eligible.into_iter().zip(propose(&subset, schema)) {
        proposals[i] = p;
    }

    let truncated = |id: &str| {
        NodeId::from_str(id)
            .ok()
            .and_then(|n| truncations.get(&n))
            .map(|t| t.as_str())
    };

    let mut out = Vec::with_capacity(nodes.len() + 1);
    let mut root_node = Map::new();
    let root_id = root.node_id.to_string();
    root_node.insert("id".into(), portable_id(&root_id, namespaces).into());
    root_node.insert("browse_name".into(), root.browse_name.clone().into());
    root_node.insert("display_name".into(), root.display_name.clone().into());
    root_node.insert("node_class".into(), root.node_class.clone().into());
    if let Some(t) = truncated(&root_id) {
        root_node.insert("truncated".into(), t.into());
    }
    out.push(Value::Object(root_node));

    for (r, proposal) in nodes.iter().zip(proposals) {
        let mut n = Map::new();
        n.insert("id".into(), portable_id(&r.node_id, namespaces).into());
        if let Some(parent) = &r.parent {
            n.insert("parent".into(), portable_id(parent, namespaces).into());
        }
        n.insert("browse_name".into(), r.browse_name.clone().into());
        n.insert("display_name".into(), r.display_name.clone().into());
        n.insert("node_class".into(), r.node_class.clone().into());
        if let Some(d) = r.description.as_ref().filter(|d| !d.is_empty()) {
            n.insert("description".into(), d.clone().into());
        }
        if let Some(dt) = &r.datatype {
            n.insert("datatype".into(), portable_id(dt, namespaces).into());
        }
        if let Some(v) = r.value_rank {
            n.insert("value_rank".into(), v.into());
        }
        if let Some(v) = r.access_level {
            n.insert("access_level".into(), v.into());
        }
        if let Some(v) = r.user_access_level {
            n.insert("user_access_level".into(), v.into());
        }
        if let Some(v) = r.historizing {
            n.insert("historizing".into(), v.into());
        }
        if let Some(u) = r.engineering_units.as_ref().filter(|u| !u.is_empty()) {
            n.insert("unit".into(), u.clone().into());
        }
        if r.node_class == "Variable" {
            n.insert("subscribable".into(), r.subscribable.into());
        }
        if let Some(v) = &r.current_value {
            n.insert("value".into(), v.clone().into());
        }
        match proposal {
            Some(Ok(points)) => {
                n.insert("points".into(), Value::Array(points));
            }
            Some(Err(reason)) => {
                n.insert("skipped".into(), reason.into());
            }
            None if is_variable_property(r, &classes) => {
                n.insert(
                    "skipped".into(),
                    "a property of its variable, not a value of its own".into(),
                );
            }
            None => {}
        }
        if let Some(t) = truncated(&r.node_id) {
            n.insert("truncated".into(), t.into());
        }
        out.push(Value::Object(n));
    }

    let mut server_block = Map::new();
    server_block.insert("endpoint".into(), server.endpoint.clone().into());
    if let Some(u) = server.application_uri.as_ref().filter(|u| !u.is_empty()) {
        server_block.insert("application_uri".into(), u.clone().into());
    }
    if let Some(p) = server.product_name.as_ref().filter(|p| !p.is_empty()) {
        server_block.insert("product_name".into(), p.clone().into());
    }

    json!({
        "format": FORMAT,
        "version": VERSION,
        "protocol": "opcua",
        "server": server_block,
        "namespaces": namespaces.uris(),
        "scan": scan,
        "nodes": out,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPCUA_NS: &str = "http://opcfoundation.org/UA/";

    fn table() -> NamespaceTable {
        NamespaceTable::from_uris(vec![
            OPCUA_NS.into(),
            "urn:server".into(),
            "urn:acme".into(),
        ])
    }

    fn rec(id: &str, parent: &str, class: &str, path: &str) -> NodeRecord {
        let name = path.rsplit('/').next().unwrap().to_string();
        NodeRecord {
            browse_path: path.into(),
            display_name: name.clone(),
            browse_name: name,
            node_id: id.into(),
            namespace_uri: String::new(),
            node_class: class.into(),
            datatype: (class == "Variable").then(|| "Double".into()),
            value_rank: (class == "Variable").then_some(-1),
            access_level: (class == "Variable").then_some(3),
            user_access_level: (class == "Variable").then_some(3),
            historizing: None,
            subscribable: class == "Variable",
            validation_status: None,
            current_value: None,
            engineering_units: None,
            description: None,
            parent_node_id: (class == "Method").then(|| parent.to_string()),
            parent: Some(parent.into()),
            tree_only: class == "Object",
        }
    }

    fn root() -> RootNode {
        RootNode {
            node_id: NodeId::from_str("i=85").unwrap(),
            browse_name: "Objects".into(),
            display_name: "Objects".into(),
            node_class: "Object".into(),
        }
    }

    fn file(nodes: &[NodeRecord], truncations: &HashMap<NodeId, Truncation>) -> Value {
        let scan = json!({ "time": "2026-11-27T10:00:00Z", "tool": "opcua-scan", "root": "i=85" });
        build(
            &ServerBlock {
                endpoint: "opc.tcp://plc:4840".into(),
                ..Default::default()
            },
            &table(),
            scan.as_object().unwrap().clone(),
            &root(),
            nodes,
            truncations,
            &Schema::default(),
        )
    }

    #[test]
    fn ids_carry_the_namespace_uri() {
        assert_eq!(
            portable_id("ns=2;s=Line1", &table()),
            "nsu=urn:acme;s=Line1"
        );
        assert_eq!(portable_id("ns=1;i=42", &table()), "nsu=urn:server;i=42");
        assert_eq!(portable_id("i=85", &table()), "i=85");
        // Unknown namespace or not a node id: unchanged.
        assert_eq!(portable_id("ns=9;s=X", &table()), "ns=9;s=X");
        assert_eq!(portable_id("Double", &table()), "Double");
    }

    #[test]
    fn select_keeps_matches_and_their_ancestors_parents_first() {
        // Arrival order puts a child before its parent and adds an unrelated folder.
        let records = vec![
            rec("ns=2;s=T", "ns=2;s=Line1", "Variable", "Line1/T"),
            rec("ns=2;s=Empty", "i=85", "Object", "Empty"),
            rec("ns=2;s=Line1", "i=85", "Object", "Line1"),
            rec("ns=2;s=T", "ns=2;s=Line1", "Variable", "Line1/T"),
        ];
        let ids: Vec<String> = select(records, "i=85")
            .into_iter()
            .map(|r| r.node_id)
            .collect();
        assert_eq!(ids, ["ns=2;s=Line1", "ns=2;s=T"]);
    }

    #[test]
    fn nodes_have_points_or_a_reason_never_both() {
        let mut array = rec("ns=2;s=A", "ns=2;s=Line1", "Variable", "Line1/A");
        array.value_rank = Some(1);
        let nodes = select(
            vec![
                rec("ns=2;s=Line1", "i=85", "Object", "Line1"),
                rec("ns=2;s=T", "ns=2;s=Line1", "Variable", "Line1/T"),
                array,
            ],
            "i=85",
        );
        let f = file(&nodes, &HashMap::new());
        let nodes = f["nodes"].as_array().unwrap();
        assert_eq!(nodes[0]["id"], "i=85");
        assert!(nodes[0].get("parent").is_none());
        assert_eq!(nodes[1]["id"], "nsu=urn:acme;s=Line1");
        assert_eq!(nodes[1]["parent"], "i=85");
        let t = &nodes[2];
        assert_eq!(t["points"][0]["datatype"], "float64");
        assert_eq!(t["points"][0]["address"]["node_id"], "ns=2;s=T");
        assert!(t.get("skipped").is_none());
        let a = &nodes[3];
        assert_eq!(a["skipped"], "array");
        assert!(a.get("points").is_none());
        assert!(nodes[1].get("points").is_none() && nodes[1].get("skipped").is_none());
        assert_eq!(f["format"], FORMAT);
        assert_eq!(f["namespaces"][2], "urn:acme");
    }

    #[test]
    fn point_ids_are_unique_across_the_file() {
        let nodes = select(
            vec![
                rec("ns=2;s=L1", "i=85", "Object", "Line1"),
                rec("ns=2;s=L2", "i=85", "Object", "Line2"),
                rec("ns=2;s=L1.T", "ns=2;s=L1", "Variable", "Line1/Temperature"),
                rec("ns=2;s=L2.T", "ns=2;s=L2", "Variable", "Line2/Temperature"),
            ],
            "i=85",
        );
        let f = file(&nodes, &HashMap::new());
        let ids: Vec<&str> = f["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|n| n["points"].as_array())
            .flatten()
            .map(|p| p["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["line1_temperature", "line2_temperature"]);
    }

    #[test]
    fn truncation_is_recorded_on_the_node() {
        let nodes = select(
            vec![
                rec("ns=2;s=Big", "i=85", "Object", "Big"),
                rec("ns=2;s=Big.1", "ns=2;s=Big", "Variable", "Big/1"),
            ],
            "i=85",
        );
        let truncations = HashMap::from([
            (
                NodeId::from_str("ns=2;s=Big").unwrap(),
                Truncation::MaxChildren,
            ),
            (NodeId::from_str("i=85").unwrap(), Truncation::Error),
        ]);
        let f = file(&nodes, &truncations);
        assert_eq!(f["nodes"][0]["truncated"], "error");
        assert_eq!(f["nodes"][1]["truncated"], "max_children");
        assert!(f["nodes"][2].get("truncated").is_none());
    }

    #[test]
    fn variable_properties_are_metadata() {
        let mut eu = rec(
            "ns=2;s=T.EU",
            "ns=2;s=T",
            "Variable",
            "Line1/T/EngineeringUnits",
        );
        eu.datatype = Some("i=887".into());
        let nodes = select(
            vec![
                rec("ns=2;s=Line1", "i=85", "Object", "Line1"),
                rec("ns=2;s=T", "ns=2;s=Line1", "Variable", "Line1/T"),
                eu,
            ],
            "i=85",
        );
        let units = unit_properties(&nodes);
        assert_eq!(units.len(), 1);
        assert_eq!(nodes[units[0].0].node_id, "ns=2;s=T");
        let f = file(&nodes, &HashMap::new());
        let eu = &f["nodes"][3];
        assert!(eu.get("points").is_none());
        assert!(eu["skipped"].as_str().unwrap().contains("property"));
    }
}
