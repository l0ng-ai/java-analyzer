//! Local hard-range mediation works on distinct dependency occurrences.
//!
//! The ordinary Maven importer can expand a nearest version immediately for
//! soft versions. Hard constraints require choosing a live occurrence before
//! expanding its *selected* classpath: both the version and its path matter.
//! This module deliberately keeps graph selection independent of filesystem
//! resolution and of the importer's missing-artifact accounting.

use std::{
    cmp::Ordering,
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::Arc,
};

use base_db::Scope;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::inputs::{self, Probe};

use super::{
    artifact_extension, artifact_suffix, combine_scope, compare_versions, in_range, interpolate,
    interpolate_dep, is_excluded, maven_scope_rank, parse_range, parse_scope, Coord, Effective,
    PomRole, RangeBound, RawDep, RawParent, ResolvedDep, Resolver,
};

const MAX_OCCURRENCES: usize = 16_384;
const MAX_DEPTH: usize = 128;
const MAX_DESCRIPTOR_MODELS: usize = 32_768;
const MAX_CONSTRAINT_CHECKS: usize = 1_000_000;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct ConflictKey {
    pub(super) coord: Coord,
    extension: &'static str,
    classifier: Option<String>,
}

impl ConflictKey {
    pub(super) fn new(dep: &RawDep, coord: Coord) -> Self {
        let kind = dep.kind.as_deref().unwrap_or("jar");
        Self {
            coord,
            extension: artifact_extension(kind),
            classifier: dep
                .classifier
                .clone()
                .or_else(|| (kind == "test-jar").then(|| "tests".to_owned())),
        }
    }
}

/// Not every version is a hard constraint. The concrete artifact version of a
/// soft request may lose to another candidate; `[1.0]` is an exact hard range.
#[derive(Clone, Debug)]
pub(super) enum Requirement {
    Soft,
    Hard {
        spec: Arc<str>,
        bounds: Arc<[(RangeBound, RangeBound)]>,
    },
}

impl Requirement {
    pub(super) fn of(spec: &str) -> Self {
        parse_range(spec).map_or(Self::Soft, |bounds| Self::Hard {
            spec: Arc::from(spec),
            bounds: Arc::from(bounds),
        })
    }

    fn accepts(&self, version: &str) -> bool {
        match self {
            Self::Soft => true,
            Self::Hard { bounds, .. } => bounds.iter().any(|range| in_range(version, range)),
        }
    }

    fn spec(&self) -> Option<&str> {
        match self {
            Self::Soft => None,
            Self::Hard { spec, .. } => Some(spec),
        }
    }
}

/// Scope is not an intrinsic property of the selected version. The direct
/// request can determine the final scope even when a transitive occurrence wins.
/// Keep declared/managed scope until the parent itself has been mediated.
#[derive(Clone, Copy, Debug)]
pub(super) enum EdgeScope {
    Direct(Scope),
    Transitive {
        declared: Scope,
        managed: Option<Scope>,
    },
}

impl EdgeScope {
    fn effective(self, parent: Option<Scope>) -> Option<Scope> {
        match self {
            Self::Direct(scope) => Some(scope),
            Self::Transitive { declared, managed } => {
                combine_scope(parent?, declared).map(|derived| managed.unwrap_or(derived))
            }
        }
    }
}

pub(super) type NodeId = usize;

pub(super) struct Occurrence<T> {
    pub(super) key: ConflictKey,
    pub(super) version: String,
    requirement: Requirement,
    parent: Option<NodeId>,
    // Original tree positions. Candidate versions of one dependency have the
    // same path, but remain distinct arena nodes until conflict selection.
    path: Vec<usize>,
    scope: EdgeScope,
    pub(super) payload: T,
}

pub(super) struct Candidate<T> {
    pub(super) key: ConflictKey,
    pub(super) version: String,
    pub(super) requirement: Requirement,
    pub(super) scope: EdgeScope,
    pub(super) payload: T,
}

pub(super) struct Graph<T> {
    pub(super) nodes: Vec<Occurrence<T>>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum SelectError {
    Limit,
    Cycle,
    Conflict {
        key: ConflictKey,
        requirements: Vec<String>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Selected {
    pub(super) node: NodeId,
    pub(super) scope: Scope,
}

impl<T> Graph<T> {
    pub(super) fn new() -> Self {
        Self { nodes: Vec::new() }
    }

    pub(super) fn push(
        &mut self,
        parent: Option<NodeId>,
        position: usize,
        candidate: Candidate<T>,
    ) -> Result<NodeId, SelectError> {
        if self.nodes.len() >= MAX_OCCURRENCES {
            return Err(SelectError::Limit);
        }
        let mut path = parent.map_or_else(Vec::new, |id| self.nodes[id].path.clone());
        if path.len() >= MAX_DEPTH {
            return Err(SelectError::Limit);
        }
        path.push(position);
        let id = self.nodes.len();
        self.nodes.push(Occurrence {
            key: candidate.key,
            version: candidate.version,
            requirement: candidate.requirement,
            parent,
            path,
            scope: candidate.scope,
            payload: candidate.payload,
        });
        Ok(id)
    }

    /// Resolve parent conflict groups before their descendants. A losing
    /// occurrence's children are never active, so their requirements cannot
    /// constrain later groups. Reject conflict cycles here rather than guess
    /// an order; supporting resolver SCCs requires an explicit later phase.
    pub(super) fn select(&self) -> Result<Vec<Selected>, SelectError> {
        let mut ids: FxHashMap<&ConflictKey, usize> = FxHashMap::default();
        let mut groups: Vec<Vec<NodeId>> = Vec::new();
        let mut node_groups = Vec::with_capacity(self.nodes.len());
        for (id, node) in self.nodes.iter().enumerate() {
            let group = *ids.entry(&node.key).or_insert_with(|| {
                let index = groups.len();
                groups.push(Vec::new());
                index
            });
            groups[group].push(id);
            node_groups.push(group);
        }
        let mut children = vec![Vec::new(); groups.len()];
        let mut indegree = vec![0usize; groups.len()];
        let mut edges = FxHashSet::default();
        for (id, node) in self.nodes.iter().enumerate() {
            let Some(parent) = node.parent else { continue };
            let (from, to) = (node_groups[parent], node_groups[id]);
            if from == to {
                return Err(SelectError::Cycle);
            }
            if edges.insert((from, to)) {
                children[from].push(to);
                indegree[to] += 1;
            }
        }
        let mut queue: VecDeque<_> = indegree
            .iter()
            .enumerate()
            .filter_map(|(id, &n)| (n == 0).then_some(id))
            .collect();
        let mut selected = vec![None; self.nodes.len()];
        let mut visited = 0;
        while let Some(group) = queue.pop_front() {
            visited += 1;
            let active: Vec<_> = groups[group]
                .iter()
                .filter_map(|&id| {
                    let node = &self.nodes[id];
                    let parent_scope = match node.parent {
                        Some(parent) => Some(selected[parent]?),
                        None => None,
                    };
                    node.scope.effective(parent_scope).map(|scope| (id, scope))
                })
                .collect();
            if !active.is_empty() {
                let scope = active
                    .iter()
                    .find_map(|&(id, scope)| self.nodes[id].parent.is_none().then_some(scope))
                    .or_else(|| {
                        active
                            .iter()
                            .map(|&(_, scope)| scope)
                            .max_by_key(|scope| maven_scope_rank(*scope))
                    })
                    .expect("nonempty conflict group");
                // Candidate siblings share the same constraint. Deduplicate it
                // before checking candidates so a wide range does not create
                // an unnecessarily quadratic pass over identical requirements.
                let mut seen_specs = FxHashSet::default();
                let constraints: Vec<_> = active
                    .iter()
                    .filter_map(|&(id, _)| {
                        let requirement = &self.nodes[id].requirement;
                        let spec = requirement.spec()?;
                        seen_specs.insert(spec).then_some(requirement)
                    })
                    .collect();
                if active.len().saturating_mul(constraints.len()) > MAX_CONSTRAINT_CHECKS {
                    return Err(SelectError::Limit);
                }
                let accepts = |candidate: NodeId| {
                    constraints
                        .iter()
                        .all(|requirement| requirement.accepts(&self.nodes[candidate].version))
                };

                let winner = active
                    .iter()
                    .map(|&(id, _)| id)
                    .filter(|&id| accepts(id))
                    .reduce(|winner, candidate| {
                        if self.nearer(candidate, winner) {
                            candidate
                        } else {
                            winner
                        }
                    });
                let Some(winner) = winner else {
                    let mut requirements: Vec<_> = active
                        .iter()
                        .filter_map(|&(id, _)| self.nodes[id].requirement.spec().map(str::to_owned))
                        .collect();
                    requirements.sort();
                    requirements.dedup();
                    return Err(SelectError::Conflict {
                        key: self.nodes[active[0].0].key.clone(),
                        requirements,
                    });
                };
                selected[winner] = Some(scope);
            }
            for &child in &children[group] {
                indegree[child] -= 1;
                if indegree[child] == 0 {
                    queue.push_back(child);
                }
            }
        }
        if visited != groups.len() {
            return Err(SelectError::Cycle);
        }
        let mut result: Vec<_> = selected
            .into_iter()
            .enumerate()
            .filter_map(|(node, scope)| scope.map(|scope| Selected { node, scope }))
            .collect();
        result.sort_by(|a, b| self.nodes[a.node].path.cmp(&self.nodes[b.node].path));
        Ok(result)
    }

    fn nearer(&self, candidate: NodeId, winner: NodeId) -> bool {
        let candidate = &self.nodes[candidate];
        let winner = &self.nodes[winner];
        if candidate.parent == winner.parent {
            // Sibling candidates of a range: prefer the higher feasible version.
            compare_versions(&candidate.version, &winner.version) == Ordering::Greater
        } else {
            // Different dependency paths: nearest first, then the first declaration.
            (candidate.path.len(), &candidate.path) < (winner.path.len(), &winner.path)
        }
    }
}

// Collection stage. Keep its resolver state isolated: reading speculative
// descriptors is not permission to download a losing jar or emit its missing
// diagnostics. Only a complete, bounded graph can replace the streaming result.
const MAX_VERSIONS: usize = 128;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum GraphError {
    Incomplete,
    Unsupported,
    Selection(SelectError),
}

impl From<SelectError> for GraphError {
    fn from(error: SelectError) -> Self {
        Self::Selection(error)
    }
}

enum Origin {
    Repository {
        jar: PathBuf,
        sources: Option<PathBuf>,
    },
    Reactor {
        pom: PathBuf,
        test_jar: bool,
    },
}

struct Descriptor {
    effective: Arc<Effective>,
    repository_modules: FxHashSet<Coord>,
}

struct Artifact {
    origin: Origin,
    descriptor: Arc<Descriptor>,
}

struct Edge {
    dep: RawDep,
    spec: String,
    scope: EdgeScope,
    exclusions: Vec<Coord>,
}

/// Successful planning is side-effect free for the caller. Only selected
/// repository artifacts add coordinate facts; failed speculative collection
/// must leave the original importer's facts untouched.
pub(super) struct Resolution {
    pub(super) dependencies: Vec<ResolvedDep>,
    pub(super) repository_modules: FxHashSet<Coord>,
}

pub(super) fn collect_and_select(
    resolver: &Resolver<'_>,
    root: &Effective,
) -> Result<Resolution, GraphError> {
    let mut collector = Collector {
        resolver: scratch_resolver(resolver),
        descriptor_resolver: scratch_resolver(resolver),
        descriptors: FxHashMap::default(),
        descriptor_models: 0,
        root,
        graph: Graph::new(),
        active: Vec::new(),
    };
    for (position, dep) in root.deps.iter().enumerate() {
        let edge = direct_edge(root, dep)?;
        collector.collect(None, position, &edge)?;
    }
    if !collector.resolver.missing.is_empty() || !collector.resolver.other_parents.is_empty() {
        return Err(GraphError::Incomplete);
    }
    let selected = collector.graph.select()?;
    let mut repository_modules = FxHashSet::default();
    let mut dependencies = Vec::with_capacity(selected.len());
    for selected in selected {
        let node = &collector.graph.nodes[selected.node];
        repository_modules.extend(node.payload.descriptor.repository_modules.iter().cloned());
        let dep = match &node.payload.origin {
            Origin::Repository { jar, sources } => {
                repository_modules.insert(node.key.coord.clone());
                ResolvedDep::Library {
                    name: format!(
                        "{}:{}:{}",
                        node.key.coord.group, node.key.coord.artifact, node.version
                    ),
                    jar: jar.clone(),
                    sources: sources.clone(),
                    scope: selected.scope,
                }
            }
            Origin::Reactor { pom, test_jar } => ResolvedDep::Module {
                pom: pom.clone(),
                scope: selected.scope,
                test_jar: *test_jar,
            },
        };
        dependencies.push(dep);
    }
    Ok(Resolution {
        dependencies,
        repository_modules,
    })
}

fn scratch_resolver<'a>(source: &Resolver<'a>) -> Resolver<'a> {
    Resolver {
        repo: source.repo.clone(),
        other_parent: source.other_parent,
        reactor: source.reactor.clone(),
        cache: FxHashMap::default(),
        variants: FxHashMap::default(),
        modules: FxHashMap::default(),
        ancestors: FxHashMap::default(),
        messages: Vec::new(),
        missing: FxHashSet::default(),
        missing_names: Vec::new(),
        missing_hits: 0,
        repository_modules: FxHashSet::default(),
        other_parents: FxHashSet::default(),
        missing_direct: Vec::new(),
        missing_bom: false,
        relocations: FxHashMap::default(),
        imported_managed: FxHashMap::default(),
    }
}

fn checked_scope(raw: Option<&str>) -> Result<Scope, GraphError> {
    if raw.is_some_and(|scope| !matches!(scope, "" | "compile" | "runtime" | "provided" | "test")) {
        return Err(GraphError::Unsupported);
    }
    Ok(parse_scope(raw))
}

fn direct_edge(root: &Effective, dep: &RawDep) -> Result<Edge, GraphError> {
    let managed = root.managed.get(&dep.managed_key());
    let spec = dep
        .version
        .clone()
        .or_else(|| managed.and_then(|m| m.version.clone()))
        .map(|v| interpolate(&v, &root.properties))
        .ok_or(GraphError::Incomplete)?;
    let raw_scope = dep
        .scope
        .as_deref()
        .or_else(|| managed.and_then(|m| m.scope.as_deref()));
    let scope = checked_scope(raw_scope)?;
    let mut exclusions = dep.exclusions.clone();
    if let Some(managed) = managed {
        exclusions.extend(managed.exclusions.iter().cloned());
    }
    Ok(Edge {
        dep: dep.clone(),
        spec,
        scope: EdgeScope::Direct(scope),
        exclusions,
    })
}

fn child_edge(
    root: &Effective,
    descriptor: &Effective,
    parent: &Edge,
    dep: &RawDep,
) -> Result<Option<Edge>, GraphError> {
    if dep.optional.as_deref().map(str::trim) == Some("true")
        || is_excluded(&parent.exclusions, &dep.coord())
    {
        return Ok(None);
    }
    let key = dep.managed_key();
    let own_managed = descriptor.managed.get(&key);
    let root_managed = root.managed.get(&key);
    let raw_scope = dep
        .scope
        .as_deref()
        .or_else(|| own_managed.and_then(|m| m.scope.as_deref()));
    let declared = checked_scope(raw_scope)?;
    // Scope pruning is independent of the parent scope: a child's own test
    // or provided edge is excluded even if root management later widens it.
    if combine_scope(Scope::Compile, declared).is_none() {
        return Ok(None);
    }
    let managed = root_managed
        .and_then(|m| m.scope.as_deref())
        .map(|scope| checked_scope(Some(scope)))
        .transpose()?;
    let spec = root_managed
        .and_then(|m| m.version.clone())
        .map(|v| interpolate(&v, &root.properties))
        .or_else(|| dep.version.clone())
        .or_else(|| own_managed.and_then(|m| m.version.clone()))
        .map(|v| interpolate(&v, &descriptor.properties))
        .ok_or(GraphError::Incomplete)?;
    let mut exclusions = parent.exclusions.clone();
    exclusions.extend(dep.exclusions.iter().cloned());
    if let Some(managed) = own_managed {
        exclusions.extend(managed.exclusions.iter().cloned());
    }
    if let Some(managed) = root_managed {
        exclusions.extend(managed.exclusions.iter().cloned());
    }
    Ok(Some(Edge {
        dep: dep.clone(),
        spec,
        scope: EdgeScope::Transitive { declared, managed },
        exclusions,
    }))
}

struct Collector<'r, 's> {
    resolver: Resolver<'r>,
    root: &'s Effective,
    // A complete descriptor's facts are local to that descriptor, including
    // shared ancestors and imported BOMs. Never infer ownership by subtracting
    // a global set: cache hits and common BOM coordinates would be lost.
    descriptor_resolver: Resolver<'r>,
    descriptors: FxHashMap<(PathBuf, PomRole), Arc<Descriptor>>,
    descriptor_models: usize,
    graph: Graph<Artifact>,
    active: Vec<(ConflictKey, String)>,
}

fn fixed_model_version(version: &str) -> bool {
    let version = version.trim();
    !version.is_empty()
        && !version.contains("${")
        && !version.starts_with(['[', '('])
        && !matches!(version, "LATEST" | "RELEASE")
}

/// The local graph may trust an already-resolved descriptor parent range only
/// when its bounded numeric candidate set agrees with installed local metadata.
/// Maven uses metadata for parent ranges; merely finding a highest POM
/// directory is not sufficient evidence. BOM ranges remain unsupported.
fn proved_parent_range(resolver: &Resolver<'_>, parent: &RawParent, model: &Effective) -> bool {
    fn numeric(version: &str) -> bool {
        !version.is_empty()
            && version.split('.').all(|part| {
                !part.is_empty()
                    && part.bytes().all(|b| b.is_ascii_digit())
                    && (part.len() == 1 || !part.starts_with('0'))
            })
    }

    let coordinate_part = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    };
    if parent.version_inferred
        || !parent.group.split('.').all(coordinate_part)
        || !parent.artifact.split('.').all(coordinate_part)
    {
        return false;
    }
    let spec = parent.version.trim();
    let Some(ranges) = parse_range(spec) else {
        return false;
    };
    let [(Some((lower, lower_inclusive)), Some((upper, upper_inclusive)))] = ranges.as_slice()
    else {
        return false;
    };
    // Refuse malformed singleton forms accepted by the best-effort parser,
    // unions, trailing commas, and all qualifiers. Only an ordinary bounded
    // interval or [exact] has a proof here.
    let inner = &spec[1..spec.len() - 1];
    if inner.contains(['[', ']', '(', ')'])
        || (!inner.contains(',') && !(spec.starts_with('[') && spec.ends_with(']')))
        || !numeric(lower)
        || !numeric(upper)
        || compare_versions(lower, upper).is_gt()
        || (compare_versions(lower, upper).is_eq() && (!lower_inclusive || !upper_inclusive))
    {
        return false;
    }
    let coord = Coord {
        group: parent.group.clone(),
        artifact: parent.artifact.clone(),
    };
    if resolver.reactor.contains_key(&coord) {
        return false;
    }

    let dir = resolver
        .repo
        .join(parent.group.replace('.', "/"))
        .join(&parent.artifact);
    let local = dir.join("maven-metadata-local.xml");
    let Ok(entries) = inputs::read_dir_complete(&dir) else {
        return false;
    };
    // Caches for arbitrary remote repository IDs do not establish which
    // repositories are effective in Maven. A complete local-only decision is
    // deliberately unavailable if other metadata is present.
    let mut installed = Vec::new();
    let mut installed_count = 0;
    for entry in entries {
        let Ok(name) = entry.file_name().into_string() else {
            return false;
        };
        if name.starts_with("maven-metadata")
            && name.ends_with(".xml")
            && name != "maven-metadata-local.xml"
        {
            return false;
        }
        // Unlike best-effort scanning, an unreadable entry or candidate
        // invalidates the proof. Record both presence and absence so later
        // installations or removals invalidate the cached project import.
        let Ok(kind) = entry.path().probe() else {
            return false;
        };
        if !kind.is_dir() {
            continue;
        }
        let pom = resolver.repo_pom(&parent.group, &parent.artifact, &name);
        match pom.probe_file_len() {
            Ok(Some(_)) => {}
            Ok(None) => continue,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
        installed_count += 1;
        if !numeric(&name) || installed_count > MAX_VERSIONS {
            return false;
        }
        if in_range(&name, &ranges[0]) {
            installed.push(name);
        }
    }
    let Ok(Some(len)) = local.probe_file_len() else {
        return false;
    };
    // Bound the additional proof work; large/partial metadata remains a
    // normal approximate-import case. A kind-only probe is insufficient for
    // reusing an oversized-file fallback if that file shrinks.
    if len > inputs::MAX_SMALL_INPUT_BYTES {
        inputs::unsettle();
        return false;
    }
    // The file can grow between the kind/size probe and the read. Read at
    // most limit+1 bytes and reject a truncated proof instead of caching it.
    let Some(metadata) = inputs::read_small(&local)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| super::xml::parse(&text))
    else {
        return false;
    };
    if metadata.name != "metadata"
        || metadata.child_text("groupId") != Some(parent.group.as_str())
        || metadata.child_text("artifactId") != Some(parent.artifact.as_str())
        || ["groupId", "artifactId", "versioning"]
            .iter()
            .any(|name| metadata.children_named(name).count() != 1)
    {
        return false;
    }
    let Some(versioning) = metadata.child("versioning") else {
        return false;
    };
    if versioning.children_named("versions").count() != 1 {
        return false;
    }
    let Some(versions) = versioning.child("versions") else {
        return false;
    };
    if versions.children.is_empty() || versions.children.len() > MAX_VERSIONS {
        return false;
    }
    let mut advertised = Vec::new();
    for entry in &versions.children {
        if entry.name != "version"
            || !entry.children.is_empty()
            || entry.odd_space
            || !numeric(&entry.text)
        {
            return false;
        }
        if in_range(&entry.text, &ranges[0]) {
            advertised.push(entry.text.clone());
        }
    }
    let sort = |versions: &mut Vec<String>| {
        versions.sort_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)));
    };
    sort(&mut advertised);
    sort(&mut installed);
    if advertised != installed
        || advertised
            .windows(2)
            .any(|pair| compare_versions(&pair[0], &pair[1]).is_eq())
    {
        return false;
    }
    let Some(selected) = advertised.last() else {
        return false;
    };
    // The ordinary effective-model builder has already resolved the parent.
    // Confirm the actual selected POM, not just a fresh independent guess.
    model.files.get(1) == Some(&resolver.repo_pom(&parent.group, &parent.artifact, selected))
}

impl Collector<'_, '_> {
    fn collect(
        &mut self,
        parent: Option<NodeId>,
        position: usize,
        edge: &Edge,
    ) -> Result<(), GraphError> {
        let dep = &edge.dep;
        let kind = dep.kind.as_deref().unwrap_or("jar");
        // The first graph collector handles ordinary JARs and classified/test
        // JARs. Relocation, systemPath and non-classpath handlers fall back to
        // the existing resolver until their occurrence semantics are covered.
        if !matches!(kind, "jar" | "test-jar")
            || dep.system_path.is_some()
            || dep.group.is_empty()
            || dep.artifact.is_empty()
            || dep.group.contains("${")
            || dep.artifact.contains("${")
        {
            return Err(GraphError::Unsupported);
        }
        if edge.spec.is_empty() || edge.spec.contains("${") {
            return Err(GraphError::Incomplete);
        }
        let requirement = Requirement::of(&edge.spec);
        if matches!(requirement, Requirement::Soft) && edge.spec.trim().starts_with(['[', '(']) {
            return Err(GraphError::Unsupported);
        }
        let coord = dep.coord();
        let key = ConflictKey::new(dep, coord.clone());
        let suffix = artifact_suffix(dep);
        let versions = self.versions(&coord, &edge.spec, &requirement, &suffix)?;
        for version in versions {
            if self
                .active
                .iter()
                .any(|(active, v)| active == &key && v == &version)
            {
                return Err(GraphError::Selection(SelectError::Cycle));
            }
            let (origin, descriptor) = self.artifact(dep, &coord, &version, &suffix)?;
            let id = self.graph.push(
                parent,
                position,
                Candidate {
                    key: key.clone(),
                    version: version.clone(),
                    requirement: requirement.clone(),
                    scope: edge.scope,
                    payload: Artifact {
                        origin,
                        descriptor: descriptor.clone(),
                    },
                },
            )?;
            self.active.push((key.clone(), version));
            for (child_position, child) in descriptor.effective.deps.iter().enumerate() {
                if let Some(child) = child_edge(self.root, &descriptor.effective, edge, child)? {
                    self.collect(Some(id), child_position, &child)?;
                }
            }
            self.active.pop();
        }
        Ok(())
    }

    fn versions(
        &self,
        coord: &Coord,
        spec: &str,
        requirement: &Requirement,
        suffix: &str,
    ) -> Result<Vec<String>, GraphError> {
        let Requirement::Hard { bounds, .. } = requirement else {
            return Ok(vec![self.resolver.resolve_version(
                &coord.group,
                &coord.artifact,
                spec,
                suffix,
            )]);
        };
        if let [(Some((lower, true)), Some((upper, true)))] = bounds.as_ref() {
            if lower == upper {
                return Ok(vec![lower.clone()]);
            }
        }
        // Local-only selection preserves all known candidate versions. The
        // presence of only a POM (or only a jar) is not proof that candidate
        // can be collected completely: defer instead of selecting around it.
        // Empty failed-download directories are not candidate versions.
        let mut versions = Vec::new();
        for version in self.resolver.local_versions(&coord.group, &coord.artifact) {
            if !requirement.accepts(&version) {
                continue;
            }
            let dir = self
                .resolver
                .artifact_dir(&coord.group, &coord.artifact, &version);
            let jar = dir.join(format!("{}-{version}{suffix}", coord.artifact));
            let pom = self
                .resolver
                .repo_pom(&coord.group, &coord.artifact, &version);
            if jar.probe_file() || pom.probe_file() {
                versions.push(version);
            }
        }
        versions.extend(
            self.resolver
                .reactor_versions(coord)
                .filter(|version| requirement.accepts(version))
                .map(str::to_owned),
        );
        versions.sort_by(|a, b| compare_versions(a, b).then_with(|| a.cmp(b)));
        versions.dedup();
        if versions
            .iter()
            .any(|version| version.is_empty() || version.contains("${"))
        {
            return Err(GraphError::Incomplete);
        }
        if versions
            .windows(2)
            .any(|pair| compare_versions(&pair[0], &pair[1]) == Ordering::Equal)
        {
            // Maven's metadata can contain multiple spellings of an equivalent
            // version; do not invent a tie-break in the first local collector.
            return Err(GraphError::Unsupported);
        }
        if versions.len() > MAX_VERSIONS {
            return Err(GraphError::Selection(SelectError::Limit));
        }
        if versions.is_empty() {
            return Err(GraphError::Incomplete);
        }
        Ok(versions)
    }

    fn artifact(
        &mut self,
        dep: &RawDep,
        coord: &Coord,
        version: &str,
        suffix: &str,
    ) -> Result<(Origin, Arc<Descriptor>), GraphError> {
        let (pom, origin, role) =
            if let Some(pom) = self.resolver.reactor_pom(coord, version).cloned() {
                let test_jar = dep.kind.as_deref() == Some("test-jar")
                    || dep.classifier.as_deref() == Some("tests");
                (
                    pom.clone(),
                    Origin::Reactor { pom, test_jar },
                    PomRole::Module,
                )
            } else {
                let relocated = self.resolver.relocate(coord, version, false);
                if relocated.0 != *coord || relocated.1 != version {
                    return Err(GraphError::Unsupported);
                }
                let dir = self
                    .resolver
                    .artifact_dir(&coord.group, &coord.artifact, version);
                let jar = dir.join(format!("{}-{version}{suffix}", coord.artifact));
                let pom = self
                    .resolver
                    .repo_pom(&coord.group, &coord.artifact, version);
                if !jar.probe_file() || !pom.probe_file() {
                    return Err(GraphError::Incomplete);
                }
                let sources = dir.join(format!("{}-{version}-sources.jar", coord.artifact));
                (
                    pom,
                    Origin::Repository {
                        jar,
                        sources: sources.probe_file().then_some(sources),
                    },
                    PomRole::Descriptor,
                )
            };
        let descriptor = self.descriptor(&pom, role)?;
        Ok((origin, descriptor))
    }

    fn descriptor(&mut self, pom: &Path, role: PomRole) -> Result<Arc<Descriptor>, GraphError> {
        let key = (pom.to_path_buf(), role);
        if let Some(descriptor) = self.descriptors.get(&key) {
            return Ok(descriptor.clone());
        }
        let resolver = &mut self.descriptor_resolver;
        // Isolate every distinct effective descriptor. Clearing the model
        // caches is necessary: a reused parent or BOM would otherwise return
        // its effective model without replaying discovery side effects.
        // Reuse the immutable reactor index rather than cloning it per node.
        resolver.cache.clear();
        resolver.variants.clear();
        resolver.modules.clear();
        resolver.ancestors.clear();
        resolver.imported_managed.clear();
        resolver.relocations.clear();
        debug_assert!(resolver.repository_modules.is_empty());
        let effective = resolver
            .effective_as(pom, 0, role, role == PomRole::Module)
            .ok_or(GraphError::Incomplete)?;
        if effective.incomplete
            || effective.invalid
            || !resolver.missing.is_empty()
            || !resolver.other_parents.is_empty()
            || resolver.missing_bom
            || !resolver.messages.is_empty()
        {
            return Err(GraphError::Incomplete);
        }
        self.descriptor_models = self
            .descriptor_models
            .saturating_add(resolver.cache.len() + resolver.variants.len());
        if self.descriptor_models > MAX_DESCRIPTOR_MODELS {
            return Err(GraphError::Selection(SelectError::Limit));
        }
        if !resolver.repository_modules.is_empty() {
            // Only enable this extension for fully resolved installed
            // descriptor models. Dynamic parent versions require an explicit
            // local metadata proof; BOM ranges, reactor model mixing,
            // relocation and all partial models remain conservative.
            if role != PomRole::Descriptor {
                return Err(GraphError::Unsupported);
            }
            for ((path, role), model) in &resolver.cache {
                let model = model.as_ref().ok_or(GraphError::Incomplete)?;
                if model.incomplete || model.invalid {
                    return Err(GraphError::Incomplete);
                }
                if !path.starts_with(&resolver.repo)
                    || resolver.repo_pom(&model.group, &model.artifact, &model.version) != *path
                {
                    return Err(GraphError::Unsupported);
                }
                let raw = resolver
                    .read_raw_pom_as(path, *role)
                    .ok_or(GraphError::Incomplete)?;
                if raw.parent.as_ref().is_some_and(|parent| {
                    parent.group.contains("${")
                        || parent.artifact.contains("${")
                        || (!fixed_model_version(&parent.version)
                            && !proved_parent_range(resolver, parent, model))
                }) || model
                    .raw_managed
                    .iter()
                    .map(|dep| interpolate_dep(dep, &model.properties))
                    .any(|dep| {
                        dep.kind.as_deref() == Some("pom")
                            && dep.scope.as_deref() == Some("import")
                            && (!dep.version.as_deref().is_some_and(fixed_model_version)
                                || dep.group.contains("${")
                                || dep.artifact.contains("${"))
                    })
                {
                    return Err(GraphError::Unsupported);
                }
            }
            if resolver
                .relocations
                .iter()
                .any(|((coord, version, _), relocated)| {
                    &relocated.0 != coord || &relocated.1 != version
                })
            {
                return Err(GraphError::Unsupported);
            }
        }
        let descriptor = Arc::new(Descriptor {
            effective,
            repository_modules: std::mem::take(&mut resolver.repository_modules),
        });
        self.descriptors.insert(key, descriptor.clone());
        Ok(descriptor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn add(
        graph: &mut Graph<&'static str>,
        parent: Option<NodeId>,
        position: usize,
        artifact_version: (&str, &str),
        spec: &str,
        scope: Scope,
        label: &'static str,
    ) -> NodeId {
        let (artifact, version) = artifact_version;
        let dep = RawDep {
            group: "g".into(),
            artifact: artifact.into(),
            ..RawDep::default()
        };
        graph
            .push(
                parent,
                position,
                Candidate {
                    key: ConflictKey::new(&dep, dep.coord()),
                    version: version.into(),
                    requirement: Requirement::of(spec),
                    scope: if parent.is_none() {
                        EdgeScope::Direct(scope)
                    } else {
                        EdgeScope::Transitive {
                            declared: scope,
                            managed: None,
                        }
                    },
                    payload: label,
                },
            )
            .unwrap()
    }

    fn selected(graph: &Graph<&'static str>) -> Vec<(&'static str, Scope)> {
        graph
            .select()
            .unwrap()
            .into_iter()
            .map(|node| (graph.nodes[node.node].payload, node.scope))
            .collect()
    }

    #[test]
    fn range_winner_moves_path_and_replaces_descendants_but_keeps_direct_scope() {
        let mut g = Graph::new();
        let old = add(
            &mut g,
            None,
            0,
            ("lib", "1.0"),
            "1.0",
            Scope::Runtime,
            "old-lib",
        );
        add(
            &mut g,
            Some(old),
            0,
            ("leaf", "1.0"),
            "1.0",
            Scope::Compile,
            "old-leaf",
        );
        add(
            &mut g,
            None,
            1,
            ("marker", "1"),
            "1",
            Scope::Compile,
            "marker",
        );
        let parent = add(
            &mut g,
            None,
            2,
            ("parent", "1"),
            "1",
            Scope::Compile,
            "parent",
        );
        let low = add(
            &mut g,
            Some(parent),
            0,
            ("lib", "1.1"),
            "[1.1,2)",
            Scope::Compile,
            "low-lib",
        );
        add(
            &mut g,
            Some(low),
            0,
            ("leaf", "1.1"),
            "1.1",
            Scope::Compile,
            "low-leaf",
        );
        let high = add(
            &mut g,
            Some(parent),
            0,
            ("lib", "1.3"),
            "[1.1,2)",
            Scope::Compile,
            "high-lib",
        );
        add(
            &mut g,
            Some(high),
            0,
            ("leaf", "1.3"),
            "1.3",
            Scope::Compile,
            "high-leaf",
        );
        assert_eq!(
            selected(&g),
            [
                ("marker", Scope::Compile),
                ("parent", Scope::Compile),
                ("high-lib", Scope::Runtime),
                ("high-leaf", Scope::Runtime)
            ]
        );
    }

    #[test]
    fn range_intersection_can_select_nonmax_candidate_from_earlier_parent() {
        let mut g = Graph::new();
        let left = add(&mut g, None, 0, ("left", "1"), "1", Scope::Compile, "left");
        let right = add(
            &mut g,
            None,
            1,
            ("right", "1"),
            "1",
            Scope::Compile,
            "right",
        );
        add(
            &mut g,
            Some(left),
            0,
            ("lib", "1.1"),
            "[1.0,1.2],[2.0]",
            Scope::Compile,
            "left-low",
        );
        add(
            &mut g,
            Some(left),
            0,
            ("lib", "1.2"),
            "[1.0,1.2],[2.0]",
            Scope::Compile,
            "left-common",
        );
        add(
            &mut g,
            Some(left),
            0,
            ("lib", "2.0"),
            "[1.0,1.2],[2.0]",
            Scope::Compile,
            "left-max",
        );
        add(
            &mut g,
            Some(right),
            0,
            ("lib", "1.2"),
            "[1.1,1.3]",
            Scope::Compile,
            "right-common",
        );
        add(
            &mut g,
            Some(right),
            0,
            ("lib", "1.3"),
            "[1.1,1.3]",
            Scope::Compile,
            "right-max",
        );
        assert_eq!(
            selected(&g),
            [
                ("left", Scope::Compile),
                ("left-common", Scope::Compile),
                ("right", Scope::Compile)
            ]
        );
    }

    #[test]
    fn loser_parent_cannot_contribute_a_hard_constraint() {
        let mut g = Graph::new();
        let first = add(
            &mut g,
            None,
            0,
            ("parent", "1"),
            "1",
            Scope::Compile,
            "first-parent",
        );
        add(
            &mut g,
            Some(first),
            0,
            ("lib", "1.0"),
            "1.0",
            Scope::Compile,
            "first-lib",
        );
        let wrapper = add(
            &mut g,
            None,
            1,
            ("wrapper", "1"),
            "1",
            Scope::Compile,
            "wrapper",
        );
        let loser = add(
            &mut g,
            Some(wrapper),
            0,
            ("parent", "2"),
            "2",
            Scope::Compile,
            "loser-parent",
        );
        add(
            &mut g,
            Some(loser),
            0,
            ("lib", "1.3"),
            "[1.1,2)",
            Scope::Compile,
            "loser-lib",
        );
        assert_eq!(
            selected(&g),
            [
                ("first-parent", Scope::Compile),
                ("first-lib", Scope::Compile),
                ("wrapper", Scope::Compile)
            ]
        );
    }

    #[test]
    fn hard_singleton_conflict_and_conflict_cycles_are_explicit() {
        let mut g = Graph::new();
        add(
            &mut g,
            None,
            0,
            ("lib", "1.0"),
            "[1.0]",
            Scope::Compile,
            "hard-lib",
        );
        let parent = add(
            &mut g,
            None,
            1,
            ("parent", "1"),
            "1",
            Scope::Compile,
            "parent",
        );
        add(
            &mut g,
            Some(parent),
            0,
            ("lib", "1.3"),
            "[1.1,2)",
            Scope::Compile,
            "other-lib",
        );
        assert!(matches!(g.select(), Err(SelectError::Conflict { .. })));
        let mut g = Graph::new();
        let a = add(&mut g, None, 0, ("a", "1"), "1", Scope::Compile, "a");
        let b = add(&mut g, Some(a), 0, ("b", "1"), "1", Scope::Compile, "b");
        add(
            &mut g,
            Some(b),
            0,
            ("a", "2"),
            "2",
            Scope::Compile,
            "a-cycle",
        );
        assert_eq!(g.select(), Err(SelectError::Cycle));
    }
}
