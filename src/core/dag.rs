use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::config::ScoopPaths;
use crate::core::state::find_installed_app;
use crate::error::{HayakuError, Result};
use crate::manifest::spec::{AppSpec, resolve_manifest};
use crate::manifest::{Manifest, ResolvedManifest};

/// A single resolved app node in the install/update DAG.
#[derive(Debug, Clone)]
pub struct PlannedApp {
    pub name: String,
    pub bucket: Option<String>,
    pub manifest_path: PathBuf,
    pub raw_manifest: String,
    pub resolved: ResolvedManifest,
    /// Names of other planned apps that must complete before this app installs.
    pub deps: Vec<String>,
    /// True if explicitly requested by the user (vs pulled in as a dependency).
    pub explicit: bool,
}

/// Resolved dependency DAG ready for event-driven concurrent execution.
#[derive(Debug)]
pub struct InstallPlan {
    /// Nodes in valid topological order (dependencies precede dependents).
    pub nodes: Vec<PlannedApp>,
}

/// Build an install/update DAG from requested app specs.
///
/// - Detects dependency cycles and reports the full cycle chain.
/// - Deduplicates shared dependencies.
/// - Skips already-installed transitive dependencies (explicit targets remain in the plan).
pub fn build_install_plan(
    paths: &ScoopPaths,
    specs: &[AppSpec],
    arch: &str,
    independent: bool,
) -> Result<InstallPlan> {
    let explicit_specs: HashMap<String, &AppSpec> = specs
        .iter()
        .map(|s| (s.name.to_ascii_lowercase(), s))
        .collect();

    let mut visited: HashSet<String> = HashSet::new();
    let mut visiting: Vec<String> = Vec::new();
    let mut planned_map: HashMap<String, PlannedApp> = HashMap::new();
    let mut topo_order: Vec<String> = Vec::new();

    for spec in specs {
        dfs_resolve(
            paths,
            spec,
            arch,
            independent,
            true,
            &explicit_specs,
            &mut visited,
            &mut visiting,
            &mut planned_map,
            &mut topo_order,
        )?;
    }

    let nodes = topo_order
        .into_iter()
        .filter_map(|name| planned_map.remove(&name))
        .collect();

    Ok(InstallPlan { nodes })
}

#[allow(clippy::too_many_arguments)]
fn dfs_resolve(
    paths: &ScoopPaths,
    spec: &AppSpec,
    arch: &str,
    independent: bool,
    explicit: bool,
    explicit_specs: &HashMap<String, &AppSpec>,
    visited: &mut HashSet<String>,
    visiting: &mut Vec<String>,
    planned_map: &mut HashMap<String, PlannedApp>,
    topo_order: &mut Vec<String>,
) -> Result<()> {
    let key = spec.name.to_ascii_lowercase();

    if let Some(pos) = visiting.iter().position(|x| x == &key) {
        let mut chain: Vec<String> = visiting[pos..].to_vec();
        chain.push(key);
        return Err(HayakuError::DependencyCycle(chain.join(" -> ")));
    }

    // If this node is also explicitly requested in `specs`, always resolve it using its explicit
    // spec so it is never dropped when first reached as a transitive dependency of another app.
    let (effective_spec, is_explicit) = match explicit_specs.get(&key) {
        Some(&exp_spec) => (exp_spec, true),
        None => (spec, explicit),
    };

    if visited.contains(&key) {
        if is_explicit && let Some(node) = planned_map.get_mut(&key) {
            node.explicit = true;
        }
        return Ok(());
    }

    // If a non-explicit transitive dependency is already installed, skip reinstalling it
    if !is_explicit && find_installed_app(paths, &effective_spec.name).is_some() {
        visited.insert(key);
        return Ok(());
    }

    visiting.push(key.clone());

    let loc = resolve_manifest(paths, effective_spec)?;
    let raw_manifest =
        std::fs::read_to_string(&loc.path).map_err(|e| HayakuError::io_path(&loc.path, e))?;
    let manifest = Manifest::parse_str(&raw_manifest, &loc.path.display().to_string())?;
    let resolved = manifest.resolve_for_arch(arch);

    let mut dep_keys = Vec::new();
    if !independent {
        for dep_str in &resolved.depends {
            let dep_spec = AppSpec::parse(dep_str)?;
            let dep_key = dep_spec.name.to_ascii_lowercase();
            dfs_resolve(
                paths,
                &dep_spec,
                arch,
                false,
                false,
                explicit_specs,
                visited,
                visiting,
                planned_map,
                topo_order,
            )?;
            if planned_map.contains_key(&dep_key) && !dep_keys.contains(&dep_key) {
                dep_keys.push(dep_key);
            }
        }
    }

    visiting.pop();
    visited.insert(key.clone());

    planned_map.insert(
        key.clone(),
        PlannedApp {
            name: loc.app,
            bucket: loc.bucket,
            manifest_path: loc.path,
            raw_manifest,
            resolved,
            deps: dep_keys,
            explicit: is_explicit,
        },
    );
    topo_order.push(key);

    Ok(())
}
