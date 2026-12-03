//! `browse` subcommand: the primary discovery command.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::Args;
use indicatif::{ProgressBar, ProgressDrawTarget, ProgressStyle};
use tokio::sync::mpsc;
use tracing::info;

use crate::cli::{
    ConnectionArgs, Depth, Encoding, FilterArgs, NodeClassArg, OutputArgs, TraversalArgs,
};
use crate::error::Result;
use crate::export::{NodeRecord, render_display, write_export};
use crate::filters::FilterSet;
use crate::opcua::{Connection, NamespaceTable};
use crate::scanner::{Engine, ScanConfig, resolve_root};
use crate::subscription;
use crate::tedge_dot::namespace::{RootNode, ServerBlock};

/// Arguments for the `browse` command.
#[derive(Debug, Args)]
pub struct BrowseArgs {
    /// Connection / authentication options.
    #[command(flatten)]
    pub connection: ConnectionArgs,
    /// Traversal control.
    #[command(flatten)]
    pub traversal: TraversalArgs,
    /// Node filters.
    #[command(flatten)]
    pub filters: FilterArgs,
    /// Output / export options.
    #[command(flatten)]
    pub output: OutputArgs,

    /// Validate that subscribable nodes can actually be monitored.
    #[arg(long)]
    pub validate_subscription: bool,

    /// Reuse an existing `acquire` config: its `[connection]` supplies defaults
    /// and its `selection.node_ids` are pre-marked in the TUI. Saving (the `a`
    /// action) updates this file in place. CLI flags override config values.
    #[arg(long, value_name = "FILE", conflicts_with = "tedge_dot_config")]
    pub config: Option<std::path::PathBuf>,

    /// `[library] type` of a new tedge-dot point library. Defaults to the
    /// `type` of the `--tedge-dot-config` device.
    #[arg(long, value_name = "TYPE")]
    pub library_type: Option<String>,

    /// tedge-dot point library written by the TUI (`t`). When it exists, its
    /// points are pre-marked and saving merges into it.
    #[arg(long, value_name = "FILE", default_value = "point-library.toml")]
    pub library: std::path::PathBuf,
}

/// Run the `browse` command.
pub async fn run(mut args: BrowseArgs, cancel: Arc<AtomicBool>) -> Result<()> {
    // Optionally seed from an existing acquire config: reuse its connection and
    // pre-select its nodes in the TUI. CLI flags take precedence.
    let mut acquire_cfg: Option<crate::acquire::config::AcquireConfig> = None;
    let mut source_config: Option<std::path::PathBuf> = None;
    if let Some(path) = args.config.clone() {
        let cfg = crate::acquire::config::AcquireConfig::from_file(&path)?;
        cfg.connection.apply_to(&mut args.connection)?;
        acquire_cfg = Some(cfg);
        source_config = Some(path);
    }

    let namespace_file = args.output.output == Some(Encoding::TedgeDotNamespace);
    if namespace_file && args.filters.node_class.is_empty() {
        // Points come from Variables and Methods; the objects above them are
        // kept by the tree scan.
        args.filters.node_class = vec![NodeClassArg::Variable, NodeClassArg::Method];
    }

    let conn = Connection::connect(&args.connection).await?;
    let session = conn.session().clone();

    let namespaces =
        Arc::new(crate::cli::load_namespaces(&session, &args.connection, conn.endpoint()).await?);
    let filters = Arc::new(FilterSet::compile(&args.filters, &namespaces)?);
    let root = resolve_root(&args.traversal.root)?;

    // Resolve the saved selection to live node ids now that namespaces are
    // known: each saved node's namespace URI is remapped to the server's
    // current index so pre-marking matches the live tree even if the server
    // reordered its namespace array.
    let mut selected_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut selected_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    if let Some(cfg) = &acquire_cfg {
        for node in &cfg.selection.nodes {
            let id = crate::acquire::selection::remap_node_id(
                &node.id,
                node.namespace.as_deref(),
                &namespaces,
            )?;
            selected_ids.insert(id.to_string());
            if let Some(path) = &node.path
                && !path.is_empty()
            {
                selected_paths.insert(path.clone());
            }
        }
        // Legacy bare ids carry no URI: use them verbatim.
        selected_ids.extend(cfg.selection.node_ids.iter().cloned());
    }

    // Interactive explorer: opt-in, replaces streaming/export output entirely.
    if args.output.tui {
        // An existing point library: pre-mark its points (translated to the
        // server's current namespace indexes) so `t` edits it.
        if args.library.exists() {
            let text = std::fs::read_to_string(&args.library)?;
            let ids =
                crate::tedge_dot::library::node_ids(&text, &namespaces).map_err(|reason| {
                    crate::error::ScanError::Config {
                        path: args.library.clone(),
                        reason,
                    }
                })?;
            selected_ids.extend(ids);
        }
        // Write target: the source --config, else default.
        let acquire_file = source_config
            .clone()
            .unwrap_or_else(|| std::path::PathBuf::from("acquire.toml"));
        let options = crate::tui::TuiOptions {
            root,
            page_size: args.traversal.page_size,
            export_file: args.output.file.clone(),
            strategy: args.traversal.strategy,
            workers: args.traversal.workers,
            max_children: args.traversal.max_children,
            retry: args.connection.retry,
            preview_values: args.output.preview_values,
            connection: gen_connection(&args.connection, conn.endpoint()),
            acquire_file,
            selected_ids,
            selected_paths,
            source_config,
            library_file: args.library.clone(),
            library_options: library_options(&args),
        };
        let result = crate::tui::run(session, namespaces, filters, options).await;
        conn.disconnect().await;
        return result;
    }

    let config = Arc::new(ScanConfig {
        root,
        depth: args.traversal.depth,
        strategy: args.traversal.strategy,
        workers: args.traversal.workers,
        page_size: args.traversal.page_size,
        max_children: args.traversal.max_children,
        retry: args.connection.retry,
        preview_values: args.output.preview_values,
        tree: namespace_file,
    });

    // The namespace file's `server` block; the server's own description is
    // best effort (a server may not answer GetEndpoints on the session's URL).
    let server = if namespace_file {
        let info = conn.server_info().await.ok();
        ServerBlock {
            endpoint: conn.endpoint().to_string(),
            application_uri: info.as_ref().map(|i| i.application_uri.clone()),
            product_name: info.map(|i| i.application_name),
        }
    } else {
        ServerBlock::default()
    };

    // Watch mode repeats the scan periodically until interrupted.
    loop {
        scan_once(
            &session,
            &config,
            &filters,
            &namespaces,
            &args,
            &server,
            cancel.clone(),
        )
        .await?;

        match args.output.watch {
            Some(interval) if !cancel.load(std::sync::atomic::Ordering::Relaxed) => {
                eprintln!("\n— watching; next scan in {interval:?} (Ctrl+C to stop) —");
                tokio::select! {
                    _ = tokio::time::sleep(interval) => {}
                    _ = wait_for_cancel(cancel.clone()) => {}
                }
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }
            _ => break,
        }
    }

    conn.disconnect().await;
    Ok(())
}

/// Poll the cancel flag until it is set.
async fn wait_for_cancel(cancel: Arc<AtomicBool>) {
    while !cancel.load(std::sync::atomic::Ordering::Relaxed) {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

/// Build a connection summary for generating an `acquire` config from the TUI.
/// The password is intentionally never captured.
fn gen_connection(
    args: &ConnectionArgs,
    endpoint: &str,
) -> crate::acquire::generate::GenConnection {
    use crate::cli::{SecurityModeArg, SecurityPolicyArg};

    // The connection succeeded, so the pair is valid; write it explicitly.
    let (policy, mode) = args
        .effective_security()
        .unwrap_or((SecurityPolicyArg::None, SecurityModeArg::None));
    let security_policy = (policy != SecurityPolicyArg::None).then(|| policy.name().to_string());
    let security_mode = match mode {
        SecurityModeArg::None => None,
        SecurityModeArg::Sign => Some("Sign".to_string()),
        SecurityModeArg::SignAndEncrypt => Some("SignAndEncrypt".to_string()),
    };

    crate::acquire::generate::GenConnection {
        endpoint: endpoint.to_string(),
        trust_server: args.trust_server,
        security_policy,
        security_mode,
        allow_deprecated_security: args.allow_deprecated_security,
        user: args.user.clone(),
        pki_dir: args.pki_dir.clone(),
    }
}

/// Perform a single scan, then render or export the results.
async fn scan_once(
    session: &Arc<opcua::client::Session>,
    config: &Arc<ScanConfig>,
    filters: &Arc<FilterSet>,
    namespaces: &Arc<NamespaceTable>,
    args: &BrowseArgs,
    server: &ServerBlock,
    cancel: Arc<AtomicBool>,
) -> Result<()> {
    let engine = Engine::new(
        session.clone(),
        config.clone(),
        filters.clone(),
        namespaces.clone(),
        cancel.clone(),
    );
    let stats = engine.stats();
    let truncations = engine.truncations();

    // Channel for streaming matched records.
    let (tx, mut rx) = mpsc::channel::<NodeRecord>(1024);

    // Run the engine on a task so we can consume results concurrently.
    let engine_task = tokio::spawn(async move { engine.run(tx).await });

    // A lightweight progress spinner on stderr (only when attached to a TTY).
    let progress = make_progress();

    let mut records: Vec<NodeRecord> = Vec::new();
    while let Some(record) = rx.recv().await {
        records.push(record);
        if let Some(pb) = &progress {
            let snap = stats.snapshot();
            pb.set_message(format!(
                "visited {}  matched {}  subscribable {}",
                snap.visited, snap.matched, snap.subscribable
            ));
            pb.tick();
        }
    }
    let _ = engine_task.await;
    if let Some(pb) = &progress {
        pb.finish_and_clear();
    }

    // Optionally validate subscriptions for subscribable nodes.
    if args.validate_subscription {
        subscription::validate_records(session, &mut records, cancel.clone()).await;
    }

    // Render or export.
    if args.output.output == Some(Encoding::TedgeDot) {
        write_library(session, &records, namespaces, args).await?;
    } else if args.output.output == Some(Encoding::TedgeDotNamespace) {
        let truncations = truncations.lock().unwrap().clone();
        write_namespace(
            session,
            records,
            namespaces,
            args,
            config,
            server,
            &truncations,
        )
        .await?;
    } else if let Some(encoding) = args.output.output {
        write_export(&mut records, encoding, args.output.file.as_deref())?;
    } else {
        render_display(&mut records, args.output.format)?;
    }

    let snap = stats.snapshot();
    info!(
        visited = snap.visited,
        matched = snap.matched,
        subscribable = snap.subscribable,
        pruned = snap.pruned,
        truncated = snap.truncated,
        errors = snap.errors,
        elapsed = ?snap.elapsed,
        "scan complete"
    );
    eprintln!(
        "\nvisited: {}  matched: {}  subscribable: {}  pruned: {}  truncated: {}  errors: {}  elapsed: {:.1?}",
        snap.visited,
        snap.matched,
        snap.subscribable,
        snap.pruned,
        snap.truncated,
        snap.errors,
        snap.elapsed
    );

    Ok(())
}

/// The options for writing a tedge-dot point library from `args`.
pub fn library_options(args: &BrowseArgs) -> crate::tedge_dot::library::LibraryOptions {
    crate::tedge_dot::library::LibraryOptions {
        library_type: args
            .library_type
            .clone()
            .or_else(|| args.connection.extras.device_type.clone()),
        endpoint: args.connection.endpoint.clone().unwrap_or_default(),
    }
}

/// Write `records` as a tedge-dot point library to `--file` (merging into an
/// existing library) or stdout, after discovering their custom datatypes and
/// method arguments. The file is left untouched on any error.
async fn write_library(
    session: &opcua::client::Session,
    records: &[NodeRecord],
    namespaces: &NamespaceTable,
    args: &BrowseArgs,
) -> Result<()> {
    use crate::error::ScanError;

    let file = args.output.file.as_deref();
    let existing = match file {
        Some(path) if path.exists() => Some(std::fs::read_to_string(path)?),
        _ => None,
    };
    let schema = crate::tedge_dot::schema::discover(session, records).await;
    let outcome = crate::tedge_dot::library::write(
        existing.as_deref(),
        records,
        &Default::default(),
        namespaces,
        &library_options(args),
        &schema,
    )
    .map_err(|reason| match file {
        Some(path) => ScanError::Config {
            path: path.to_path_buf(),
            reason,
        },
        None => ScanError::Export(reason),
    })?;

    match file {
        Some(path) => {
            std::fs::write(path, &outcome.text)?;
            eprintln!(
                "tedge-dot library {}: {} point(s) added, {} in total, {} node(s) skipped",
                path.display(),
                outcome.added,
                outcome.total,
                outcome.skipped.len()
            );
            if existing.is_some() {
                for s in &outcome.skipped {
                    eprintln!("  skipped {}  {}  ({})", s.node_id, s.browse_path, s.reason);
                }
            }
        }
        None => print!("{}", outcome.text),
    }
    Ok(())
}

/// Write a tree scan as a tedge-dot namespace file to `--file` or stdout.
/// Nothing is written unless the whole file could be built.
async fn write_namespace(
    session: &opcua::client::Session,
    records: Vec<NodeRecord>,
    namespaces: &NamespaceTable,
    args: &BrowseArgs,
    config: &ScanConfig,
    server: &ServerBlock,
    truncations: &std::collections::HashMap<opcua::types::NodeId, crate::scanner::Truncation>,
) -> Result<()> {
    use crate::error::ScanError;
    use crate::tedge_dot::namespace;

    let root_id = config.root.to_string();
    let mut nodes = namespace::select(records, &root_id);
    if nodes.is_empty() {
        return Err(ScanError::Export(format!(
            "the scan found no node below {root_id}; nothing written"
        )));
    }

    // Units from the variables' EngineeringUnits properties.
    let units = namespace::unit_properties(&nodes);
    if !units.is_empty() {
        let ids: Vec<_> = units.iter().map(|(_, id)| id.clone()).collect();
        if let Ok(values) = crate::opcua::value::read_data_values(session, &ids).await {
            for ((var, _), dv) in units.iter().zip(values.iter()) {
                if let Some(label) = crate::opcua::value::eu_label_from_data_value(dv) {
                    nodes[*var].engineering_units = Some(label);
                }
            }
        }
    }

    let root_attrs =
        crate::opcua::attributes::read_node_attributes(session, std::slice::from_ref(&config.root))
            .await
            .ok()
            .and_then(|a| a.into_iter().next())
            .unwrap_or_default();
    let root = RootNode {
        node_id: config.root.clone(),
        browse_name: root_attrs.browse_name.unwrap_or_else(|| root_id.clone()),
        display_name: root_attrs.display_name.unwrap_or_else(|| root_id.clone()),
        node_class: root_attrs
            .node_class
            .map(crate::opcua::node_class_name)
            .unwrap_or("Object")
            .to_string(),
    };

    let schema = crate::tedge_dot::schema::discover(session, &nodes).await;
    let file = namespace::build(
        server,
        namespaces,
        scan_block(args, config, namespaces),
        &root,
        &nodes,
        truncations,
        &schema,
    );
    let mut text = serde_json::to_string(&file).map_err(|e| ScanError::Export(e.to_string()))?;
    text.push('\n');
    match args.output.file.as_deref() {
        Some(path) => {
            // Write next to the target, then rename: a reader never sees half a file.
            let tmp = path.with_extension("partial");
            std::fs::write(&tmp, &text)?;
            std::fs::rename(&tmp, path)?;
            let points = file["nodes"]
                .as_array()
                .map(|n| {
                    n.iter()
                        .filter_map(|n| n["points"].as_array())
                        .map(Vec::len)
                        .sum::<usize>()
                })
                .unwrap_or(0);
            eprintln!(
                "tedge-dot namespace file {}: {} node(s), {} proposed point(s)",
                path.display(),
                nodes.len() + 1,
                points
            );
        }
        None => print!("{text}"),
    }
    Ok(())
}

/// The namespace file's `scan` block.
fn scan_block(
    args: &BrowseArgs,
    config: &ScanConfig,
    namespaces: &NamespaceTable,
) -> serde_json::Map<String, serde_json::Value> {
    use serde_json::Value;
    let mut scan = serde_json::Map::new();
    let now = humantime::format_rfc3339_seconds(std::time::SystemTime::now());
    scan.insert("time".into(), now.to_string().into());
    scan.insert("tool".into(), "opcua-scan".into());
    scan.insert("tool_version".into(), env!("CARGO_PKG_VERSION").into());
    scan.insert(
        "root".into(),
        crate::tedge_dot::namespace::portable_id(&config.root.to_string(), namespaces).into(),
    );
    scan.insert(
        "depth".into(),
        match config.depth {
            Depth::Limited(n) => n.into(),
            Depth::Unlimited => "unlimited".into(),
        },
    );
    if !args.filters.include.is_empty() {
        scan.insert("include".into(), args.filters.include.clone().into());
    }
    if !args.filters.exclude.is_empty() {
        scan.insert("exclude".into(), args.filters.exclude.clone().into());
    }
    let types: Vec<Value> = args
        .filters
        .node_class
        .iter()
        .map(|c| format!("{c:?}").into())
        .collect();
    scan.insert("types".into(), Value::Array(types));
    if let Some(max) = config.max_children {
        scan.insert("max_children".into(), max.into());
    }
    scan.insert("preview_values".into(), config.preview_values.into());
    if let Some(device) = &args.connection.device {
        scan.insert("device".into(), device.clone().into());
    }
    if let Some(stem) = args
        .connection
        .tedge_dot_config
        .as_deref()
        .and_then(|p| p.file_stem())
    {
        scan.insert(
            "connector_file".into(),
            stem.to_string_lossy().into_owned().into(),
        );
    }
    scan
}

/// Create a spinner progress bar, but only when stderr is an interactive
/// terminal (so piped/redirected output stays clean).
fn make_progress() -> Option<ProgressBar> {
    use std::io::IsTerminal;
    if !std::io::stderr().is_terminal() {
        return None;
    }
    let pb = ProgressBar::new_spinner();
    pb.set_draw_target(ProgressDrawTarget::stderr());
    pb.set_style(
        ProgressStyle::with_template("{spinner} scanning… {msg}")
            .unwrap_or_else(|_| ProgressStyle::default_spinner()),
    );
    pb.enable_steady_tick(std::time::Duration::from_millis(120));
    Some(pb)
}
