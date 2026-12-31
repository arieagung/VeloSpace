//! Lock-free RCU (`ArcSwap<ExclusionSnapshot>`) on-the-fly exclusion engine:
//! `RadixTrie` segment prefix matching, `GlobSet` compiled DFA, exact `NodeIndex` &
//! case-insensitive folder name sets, `.vsp` `ExclusionBlob` persistence, $O(D)$ ancestor
//! size subtraction, and un-exclude restoration with incremental Engine B sub-tree rescan.

use core::sync::atomic::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use arc_swap::ArcSwap;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

use crate::engine_dir::{DirScanTracker, EngineBContext, ExclusionFilter};
use crate::ext_stats::ExtStatsManager;
use crate::flat_projection::node_get_full_path;
use crate::{
    EXCLUSION_KIND_EXACT_NODE, EXCLUSION_KIND_FOLDER_NAME, EXCLUSION_KIND_GLOB,
    EXCLUSION_KIND_PATH_PREFIX, ExclusionRecord, NODE_FLAG_ANCESTOR_EXCLUDED,
    NODE_FLAG_DIR_SCANNED, NODE_FLAG_IS_EXCLUDED, NODE_FLAG_IS_REPARSE_POINT, NO_NODE, VspError,
    VspSessionFile,
};

/// Single active exclusion rule in `ExclusionSnapshot` and persisted in `.vsp` `ExclusionBlob`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ExclusionRule {
    pub rule_id: u32,
    pub rule_kind: u32,
    pub pattern: String,
    pub target_node_idx: u32,
    pub excluded_bytes: u64,
}

#[derive(Clone, Debug, Default)]
struct RadixTrieNode {
    children: HashMap<Box<str>, RadixTrieNode>,
    is_terminal: bool,
}

/// Segment-based case-insensitive path prefix radix trie.
#[derive(Clone, Debug, Default)]
pub struct RadixTrie {
    root: RadixTrieNode,
    rule_count: usize,
}

impl RadixTrie {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.rule_count == 0
    }

    /// Inserts a Windows/UNC path prefix into the trie (case-insensitive per segment).
    pub fn insert(&mut self, path: &str) {
        let mut curr = &mut self.root;
        let mut seg_count = 0usize;
        for seg in iter_normalized_segments(path) {
            let lower = seg.to_lowercase().into_boxed_str();
            curr = curr.children.entry(lower).or_default();
            seg_count += 1;
        }
        if seg_count > 0 && !curr.is_terminal {
            curr.is_terminal = true;
            self.rule_count += 1;
        }
    }

    /// Returns `true` if `path` equals or is a descendant of any inserted prefix.
    #[must_use]
    pub fn matches(&self, path: &str) -> bool {
        if self.rule_count == 0 {
            return false;
        }
        let mut curr = &self.root;
        let mut stack_buf = [0u8; 260];
        for seg in iter_normalized_segments(path) {
            if curr.is_terminal {
                return true;
            }
            if seg.is_ascii() && seg.len() <= stack_buf.len() {
                for (dst, &b) in stack_buf.iter_mut().zip(seg.as_bytes()) {
                    *dst = b.to_ascii_lowercase();
                }
                let lower = core::str::from_utf8(&stack_buf[..seg.len()]).unwrap_or("");
                let Some(next) = curr.children.get(lower) else {
                    return false;
                };
                curr = next;
            } else {
                let lower = seg.to_lowercase();
                let Some(next) = curr.children.get(lower.as_str()) else {
                    return false;
                };
                curr = next;
            }
        }
        curr.is_terminal
    }
}

fn iter_normalized_segments(path: &str) -> impl Iterator<Item = &str> {
    let trimmed = path.trim();
    let stripped = trimmed
        .strip_prefix(r"\\?\UNC\")
        .or_else(|| trimmed.strip_prefix(r"\\?\unc\"))
        .or_else(|| trimmed.strip_prefix(r"\\?\"))
        .unwrap_or(trimmed);
    stripped
        .split(['\\', '/'])
        .filter(|s| !s.is_empty())
}

/// Immutable RCU snapshot read lock-free by all scanner workers via `ArcSwap::load()`.
#[derive(Clone, Debug)]
pub struct ExclusionSnapshot {
    pub excluded_node_ids: HashSet<u32>,
    pub exact_folder_names_lower: HashSet<Box<str>>,
    pub path_prefix_trie: RadixTrie,
    pub glob_matcher: GlobSet,
    pub rules: Vec<ExclusionRule>,
    next_rule_id: u32,
}

impl Default for ExclusionSnapshot {
    fn default() -> Self {
        Self {
            excluded_node_ids: HashSet::new(),
            exact_folder_names_lower: HashSet::new(),
            path_prefix_trie: RadixTrie::new(),
            glob_matcher: GlobSet::empty(),
            rules: Vec::new(),
            next_rule_id: 1,
        }
    }
}

impl ExclusionSnapshot {
    fn from_rules(rules: Vec<ExclusionRule>) -> Result<Self, VspError> {
        let max_id = rules.iter().map(|r| r.rule_id).max().unwrap_or(0);
        let mut snap = Self {
            rules,
            next_rule_id: max_id.saturating_add(1).max(1),
            ..Self::default()
        };
        snap.rebuild_indices()?;
        Ok(snap)
    }

    fn rebuild_indices(&mut self) -> Result<(), VspError> {
        self.excluded_node_ids.clear();
        self.exact_folder_names_lower.clear();
        self.path_prefix_trie = RadixTrie::new();

        let mut glob_builder = GlobSetBuilder::new();
        let mut glob_count = 0usize;

        for rule in &self.rules {
            match rule.rule_kind {
                EXCLUSION_KIND_EXACT_NODE => {
                    if rule.target_node_idx != NO_NODE {
                        self.excluded_node_ids.insert(rule.target_node_idx);
                    }
                    if !rule.pattern.is_empty() {
                        self.path_prefix_trie.insert(&rule.pattern);
                    }
                }
                EXCLUSION_KIND_FOLDER_NAME => {
                    let trimmed = rule.pattern.trim();
                    if !trimmed.is_empty() {
                        self.exact_folder_names_lower
                            .insert(trimmed.to_lowercase().into_boxed_str());
                    }
                }
                EXCLUSION_KIND_PATH_PREFIX => {
                    if !rule.pattern.trim().is_empty() {
                        self.path_prefix_trie.insert(&rule.pattern);
                    }
                }
                EXCLUSION_KIND_GLOB => {
                    let pat = rule.pattern.trim();
                    if !pat.is_empty() {
                        let normalized = pat.replace('\\', "/");
                        let glob = GlobBuilder::new(&normalized)
                            .case_insensitive(true)
                            .backslash_escape(false)
                            .build()
                            .map_err(|_| VspError::InvalidArgument("invalid glob exclusion pattern"))?;
                        glob_builder.add(glob);
                        glob_count += 1;
                    }
                }
                _ => {
                    return Err(VspError::InvalidArgument("unknown exclusion rule_kind"));
                }
            }
        }

        self.glob_matcher = if glob_count == 0 {
            GlobSet::empty()
        } else {
            glob_builder
                .build()
                .map_err(|_| VspError::InvalidArgument("failed to compile glob exclusion set"))?
        };
        Ok(())
    }

    /// Lock-free check for whether a directory/node matches any active rule in this snapshot.
    #[inline]
    #[must_use]
    pub fn matches_node(
        &self,
        node_idx: u32,
        is_dir: bool,
        name_utf8: &str,
        full_path_utf8: &str,
    ) -> bool {
        if node_idx != NO_NODE && self.excluded_node_ids.contains(&node_idx) {
            return true;
        }
        if is_dir && !self.exact_folder_names_lower.is_empty() && !name_utf8.is_empty() {
            let mut stack_buf = [0u8; 260];
            if name_utf8.is_ascii() && name_utf8.len() <= stack_buf.len() {
                for (dst, &b) in stack_buf.iter_mut().zip(name_utf8.as_bytes()) {
                    *dst = b.to_ascii_lowercase();
                }
                let lower = core::str::from_utf8(&stack_buf[..name_utf8.len()]).unwrap_or("");
                if self.exact_folder_names_lower.contains(lower) {
                    return true;
                }
            } else if self
                .exact_folder_names_lower
                .contains(name_utf8.to_lowercase().as_str())
            {
                return true;
            }
        }
        if !self.path_prefix_trie.is_empty() && self.path_prefix_trie.matches(full_path_utf8) {
            return true;
        }
        if !self.glob_matcher.is_empty() {
            if !name_utf8.is_empty() && self.glob_matcher.is_match(name_utf8) {
                return true;
            }
            if !full_path_utf8.is_empty() {
                if !full_path_utf8.contains('\\') {
                    if self.glob_matcher.is_match(full_path_utf8) {
                        return true;
                    }
                } else if full_path_utf8.len() <= 512 {
                    let mut norm_buf = [0u8; 512];
                    for (dst, &b) in norm_buf.iter_mut().zip(full_path_utf8.as_bytes()) {
                        *dst = if b == b'\\' { b'/' } else { b };
                    }
                    let norm_str =
                        core::str::from_utf8(&norm_buf[..full_path_utf8.len()]).unwrap_or("");
                    if self.glob_matcher.is_match(norm_str) {
                        return true;
                    }
                } else {
                    let norm = full_path_utf8.replace('\\', "/");
                    if self.glob_matcher.is_match(&norm) {
                        return true;
                    }
                }
            }
        }
        false
    }

    fn to_vsp_records(&self) -> Vec<ExclusionRecord> {
        self.rules
            .iter()
            .map(|r| {
                ExclusionRecord::new(
                    r.rule_id,
                    r.rule_kind,
                    r.target_node_idx,
                    r.excluded_bytes,
                    r.pattern.clone(),
                )
            })
            .collect()
    }
}

/// Lock-free RCU Exclusion coordinator (`ArcSwap<ExclusionSnapshot>`).
pub struct ExclusionManager {
    snapshot: ArcSwap<ExclusionSnapshot>,
    mutation_lock: Mutex<()>,
}

impl Default for ExclusionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ExclusionManager {
    /// Creates an empty `ExclusionManager`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            snapshot: ArcSwap::from_pointee(ExclusionSnapshot::default()),
            mutation_lock: Mutex::new(()),
        }
    }

    /// Restores an `ExclusionManager` from the persisted `ExclusionBlob` inside `vsp`.
    pub fn from_vsp(vsp: &VspSessionFile) -> Result<Self, VspError> {
        let records = vsp.read_exclusion_records()?;
        let rules = records
            .into_iter()
            .map(|rec| ExclusionRule {
                rule_id: rec.header.rule_id,
                rule_kind: rec.header.rule_kind,
                pattern: rec.pattern,
                target_node_idx: rec.header.target_node_idx,
                excluded_bytes: rec.header.excluded_bytes,
            })
            .collect();
        let snap = ExclusionSnapshot::from_rules(rules)?;
        Ok(Self {
            snapshot: ArcSwap::from_pointee(snap),
            mutation_lock: Mutex::new(()),
        })
    }

    /// Returns a lock-free snapshot guard/Arc of the active exclusion rules.
    #[must_use]
    pub fn load_snapshot(&self) -> Arc<ExclusionSnapshot> {
        self.snapshot.load_full()
    }

    /// Returns a clone of all active exclusion rules.
    #[must_use]
    pub fn list_rules(&self) -> Vec<ExclusionRule> {
        self.snapshot.load().rules.clone()
    }

    /// Serializes all active exclusion rules to JSON (control-plane only).
    #[must_use]
    pub fn list_exclusions_json(&self) -> String {
        let rules = &self.snapshot.load().rules;
        serde_json::to_string(rules).unwrap_or_else(|_| "[]".to_owned())
    }

    /// Adds a pre-scan exclusion pattern (and persists to `.vsp` if provided).
    pub fn exclude_pattern_pre_scan(
        &self,
        pattern: &str,
        rule_kind: u32,
        vsp: Option<&VspSessionFile>,
    ) -> Result<u32, VspError> {
        if pattern.trim().is_empty() {
            return Err(VspError::InvalidArgument("exclusion pattern cannot be empty"));
        }
        if rule_kind != EXCLUSION_KIND_FOLDER_NAME
            && rule_kind != EXCLUSION_KIND_PATH_PREFIX
            && rule_kind != EXCLUSION_KIND_GLOB
        {
            return Err(VspError::InvalidArgument(
                "pre-scan rule_kind must be FOLDER_NAME, PATH_PREFIX, or GLOB",
            ));
        }

        let _mut_guard = self.mutation_lock.lock();
        let mut next = (*self.snapshot.load_full()).clone();
        let rule_id = next.next_rule_id;
        next.next_rule_id = next.next_rule_id.saturating_add(1);
        next.rules.push(ExclusionRule {
            rule_id,
            rule_kind,
            pattern: pattern.to_owned(),
            target_node_idx: NO_NODE,
            excluded_bytes: 0,
        });
        next.rebuild_indices()?;

        if let Some(vsp_file) = vsp {
            let records = next.to_vsp_records();
            vsp_file.set_exclusion_records(&records)?;
        }
        self.snapshot.store(Arc::new(next));
        Ok(rule_id)
    }

    /// Live-excludes `target_node_idx`: atomically swaps `ExclusionSnapshot`, persists to
    /// `ExclusionBlob`, marks `target_node_idx` `NODE_FLAG_IS_EXCLUDED`, propagates
    /// `NODE_FLAG_ANCESTOR_EXCLUDED` to existing children, subtracts deltas up `parent_idx` to
    /// `root` in $O(D)$ time, adds `delta_alloc` to `header.excluded_total_bytes`, and
    /// increments `ui_tree_generation`.
    pub fn exclude_node_live(
        &self,
        vsp: &VspSessionFile,
        engine_ctx: &EngineBContext,
        ext_stats: &ExtStatsManager,
        target_node_idx: u32,
    ) -> Result<u32, VspError> {
        let root_idx = vsp.header().root_node_idx;
        if target_node_idx == NO_NODE || target_node_idx == root_idx {
            return Err(VspError::InvalidArgument(
                "cannot exclude root or invalid node index",
            ));
        }
        let full_path = node_get_full_path(vsp, target_node_idx)
            .ok_or(VspError::InvalidArgument("target_node_idx out of bounds"))?;

        let _mut_guard = self.mutation_lock.lock();
        let mut next = (*self.snapshot.load_full()).clone();
        let rule_id = next.next_rule_id;
        next.next_rule_id = next.next_rule_id.saturating_add(1);
        next.rules.push(ExclusionRule {
            rule_id,
            rule_kind: EXCLUSION_KIND_EXACT_NODE,
            pattern: full_path,
            target_node_idx,
            excluded_bytes: 0,
        });
        next.rebuild_indices()?;

        // Publish RCU snapshot immediately so workers prune any matching subdirectories right away.
        self.snapshot.store(Arc::new(next.clone()));

        let delta_alloc = {
            let guard = vsp.tree_lock();
            mark_node_excluded_locked(
                vsp,
                target_node_idx,
                Some(&engine_ctx.dir_scan_tracker),
                &guard,
            )
        };

        if let Some(rule) = next.rules.iter_mut().find(|r| r.rule_id == rule_id) {
            rule.excluded_bytes = delta_alloc;
        }
        let records = next.to_vsp_records();
        vsp.set_exclusion_records(&records)?;
        self.snapshot.store(Arc::new(next));

        ext_stats.mark_dirty();
        engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
        Ok(rule_id)
    }

    /// Live-excludes all active subtrees matching `(pattern, rule_kind)`: atomically swaps
    /// `ExclusionSnapshot`, traverses `NodeArena` for highest matching active nodes not already
    /// excluded, marks them `NODE_FLAG_IS_EXCLUDED`, propagates `NODE_FLAG_ANCESTOR_EXCLUDED`
    /// to descendants, subtracts deltas up to `root` in $O(D)$ time, persists to `ExclusionBlob`,
    /// and increments `ui_tree_generation`.
    pub fn exclude_pattern_live(
        &self,
        vsp: &VspSessionFile,
        engine_ctx: &EngineBContext,
        ext_stats: &ExtStatsManager,
        pattern: &str,
        rule_kind: u32,
    ) -> Result<u32, VspError> {
        if pattern.trim().is_empty() {
            return Err(VspError::InvalidArgument("exclusion pattern cannot be empty"));
        }
        if rule_kind != EXCLUSION_KIND_FOLDER_NAME
            && rule_kind != EXCLUSION_KIND_PATH_PREFIX
            && rule_kind != EXCLUSION_KIND_GLOB
        {
            return Err(VspError::InvalidArgument(
                "exclude_pattern_live rule_kind must be FOLDER_NAME, PATH_PREFIX, or GLOB",
            ));
        }

        let _mut_guard = self.mutation_lock.lock();
        let mut next = (*self.snapshot.load_full()).clone();
        let rule_id = next.next_rule_id;
        next.next_rule_id = next.next_rule_id.saturating_add(1);
        next.rules.push(ExclusionRule {
            rule_id,
            rule_kind,
            pattern: pattern.to_owned(),
            target_node_idx: NO_NODE,
            excluded_bytes: 0,
        });
        next.rebuild_indices()?;

        // Swap RCU snapshot BEFORE acquiring `tree_lock` so active workers prune matching queues
        // with zero mutex contention.
        self.snapshot.store(Arc::new(next.clone()));

        let total_delta_alloc = {
            let guard = vsp.tree_lock();
            apply_snapshot_to_active_tree_locked(
                vsp,
                &next,
                Some(&engine_ctx.dir_scan_tracker),
                &guard,
            )
        };

        if let Some(rule) = next.rules.iter_mut().find(|r| r.rule_id == rule_id) {
            rule.excluded_bytes = total_delta_alloc;
        }
        let records = next.to_vsp_records();
        vsp.set_exclusion_records(&records)?;
        self.snapshot.store(Arc::new(next));

        ext_stats.mark_dirty();
        engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
        Ok(rule_id)
    }

    /// Re-applies all active exclusion rules in `ExclusionSnapshot` to the arena (useful after
    /// Engine A completion or restore).
    pub fn reapply_rules_to_arena(
        &self,
        vsp: &VspSessionFile,
        engine_ctx: &EngineBContext,
        ext_stats: &ExtStatsManager,
    ) {
        let snap = self.snapshot.load_full();
        if snap.rules.is_empty() {
            return;
        }
        let guard = vsp.tree_lock();
        let added = apply_snapshot_to_active_tree_locked(
            vsp,
            &snap,
            Some(&engine_ctx.dir_scan_tracker),
            &guard,
        );
        if added > 0 {
            ext_stats.mark_dirty();
            engine_ctx
                .ui_tree_generation
                .fetch_add(1, Ordering::Release);
        }
    }

    /// Un-excludes `rule_id`: removes the rule from `ExclusionSnapshot`, persists to `.vsp`,
    /// swaps `ArcSwap`, clears `NODE_FLAG_IS_EXCLUDED` (and `NODE_FLAG_ANCESTOR_EXCLUDED` on
    /// non-excluded descendants) for nodes no longer covered by any other active rule or excluded
    /// ancestor, restores active sizes up `parent_idx` in $O(D)$ time, updates
    /// `header.excluded_total_bytes`, and returns any `!DIR_SCANNED && !IS_REPARSE_POINT &&
    /// !IS_EXCLUDED && !ANCESTOR_EXCLUDED` subdirectories for incremental Engine B scheduling.
    pub fn unexclude_rule_live(
        &self,
        vsp: &VspSessionFile,
        engine_ctx: &EngineBContext,
        ext_stats: &ExtStatsManager,
        rule_id: u32,
    ) -> Result<Vec<u32>, VspError> {
        let _mut_guard = self.mutation_lock.lock();
        let mut next = (*self.snapshot.load_full()).clone();
        let Some(pos) = next.rules.iter().position(|r| r.rule_id == rule_id) else {
            return Err(VspError::InvalidArgument("exclusion rule_id not found"));
        };
        next.rules.remove(pos);
        next.rebuild_indices()?;

        let records = next.to_vsp_records();
        vsp.set_exclusion_records(&records)?;
        self.snapshot.store(Arc::new(next.clone()));

        let subdirs_to_rescan = {
            let guard = vsp.tree_lock();
            unexclude_uncovered_nodes_locked(vsp, &next, &guard)
        };

        ext_stats.mark_dirty();
        engine_ctx
            .ui_tree_generation
            .fetch_add(1, Ordering::Release);
        Ok(subdirs_to_rescan)
    }
}

impl ExclusionFilter for ExclusionManager {
    #[inline]
    fn is_excluded_dir(&self, node_idx: u32, name_utf8: &str, full_path_utf8: &str) -> bool {
        let snap = self.snapshot.load();
        snap.matches_node(node_idx, true, name_utf8, full_path_utf8)
    }
}

/// Marks `target_idx` with `NODE_FLAG_IS_EXCLUDED`, propagates `NODE_FLAG_ANCESTOR_EXCLUDED` to
/// all existing descendants, subtracts `target_idx`'s active metrics up `parent_idx` to `root`
/// in $O(D)$ time, and adds `delta_alloc` to `header.excluded_total_bytes`.
fn mark_node_excluded_locked(
    vsp: &VspSessionFile,
    target_idx: u32,
    dir_tracker: Option<&DirScanTracker>,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> u64 {
    let arena = vsp.node_arena();
    let Some(node) = arena.read_node(target_idx) else {
        return 0;
    };
    if node.is_excluded() {
        return 0;
    }

    let delta_logical = node.logical_size;
    let delta_alloc = node.allocated_size;
    let delta_files = if node.is_dir() {
        node.descendant_files
    } else {
        1
    };
    let delta_dirs = if node.is_dir() {
        node.descendant_dirs.saturating_add(1)
    } else {
        0
    };

    arena.with_node_mut(target_idx, guard, |n| {
        n.flags |= NODE_FLAG_IS_EXCLUDED;
    });

    let mut cancelled_nodes = Vec::with_capacity(64);
    if node.is_dir() {
        cancelled_nodes.push(target_idx);
    }

    // Propagate `NODE_FLAG_ANCESTOR_EXCLUDED` iteratively to all existing children/descendants.
    if node.first_child_idx != NO_NODE {
        let mut stack = Vec::with_capacity(64);
        let mut child = node.first_child_idx;
        let mut sib_hops = 0usize;
        while child != NO_NODE && sib_hops < 2_000_000 {
            stack.push(child);
            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
            sib_hops += 1;
        }
        while let Some(u) = stack.pop() {
            let (is_dir, first_c) = arena
                .with_node_mut(u, guard, |un| {
                    un.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
                    (un.is_dir(), un.first_child_idx)
                })
                .unwrap_or((false, NO_NODE));
            if is_dir {
                cancelled_nodes.push(u);
            }
            let mut c = first_c;
            let mut inner_hops = 0usize;
            while c != NO_NODE && inner_hops < 2_000_000 {
                stack.push(c);
                c = arena.get(c).map_or(NO_NODE, |cn| cn.next_sibling_idx);
                inner_hops += 1;
            }
        }
    }

    if let Some(t) = dir_tracker
        && !cancelled_nodes.is_empty()
    {
        t.cancel_subtree(node.parent_idx, &cancelled_nodes, arena);
    }

    // Subtract deltas up `parent_idx` to `root` in O(D).
    let mut cursor = node.parent_idx;
    let mut hops = 0usize;
    while cursor != NO_NODE && hops < 4096 {
        let next = arena
            .with_node_mut(cursor, guard, |anc| {
                anc.logical_size = anc.logical_size.saturating_sub(delta_logical);
                anc.allocated_size = anc.allocated_size.saturating_sub(delta_alloc);
                anc.descendant_files = anc.descendant_files.saturating_sub(delta_files);
                anc.descendant_dirs = anc.descendant_dirs.saturating_sub(delta_dirs);
                anc.parent_idx
            })
            .unwrap_or(NO_NODE);
        cursor = next;
        hops += 1;
    }

    if delta_alloc > 0 {
        vsp.update_header(|h| {
            h.excluded_total_bytes = h.excluded_total_bytes.saturating_add(delta_alloc);
        });
    }

    delta_alloc
}

/// Top-down iterative traversal finding highest active nodes matching `snap` and excluding them.
fn apply_snapshot_to_active_tree_locked(
    vsp: &VspSessionFile,
    snap: &ExclusionSnapshot,
    dir_tracker: Option<&DirScanTracker>,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> u64 {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    let root_path = vsp.full_root_path();
    if root_idx == NO_NODE || arena.get(root_idx).is_none() {
        return 0;
    }

    enum WalkOp {
        Visit { idx: u32, path_prefix_len: usize },
        PopPath(usize),
    }

    let mut path_buf = root_path.trim().to_owned();
    let mut stack: Vec<WalkOp> = Vec::with_capacity(256);

    // Seed children of root (root itself cannot be excluded).
    if let Some(root_node) = arena.read_node(root_idx) {
        let mut child = root_node.first_child_idx;
        let mut hops = 0usize;
        while child != NO_NODE && hops < 2_000_000 {
            stack.push(WalkOp::Visit {
                idx: child,
                path_prefix_len: path_buf.len(),
            });
            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
            hops += 1;
        }
    }

    let mut total_excluded = 0u64;

    while let Some(op) = stack.pop() {
        match op {
            WalkOp::PopPath(saved_len) => {
                path_buf.truncate(saved_len);
            }
            WalkOp::Visit {
                idx,
                path_prefix_len,
            } => {
                path_buf.truncate(path_prefix_len);
                let Some(node) = arena.read_node(idx) else {
                    continue;
                };
                if node.is_excluded() {
                    continue;
                }
                let name = pool.get_str(node.name_offset, node.name_len).unwrap_or("");
                let saved_len = path_buf.len();
                if !path_buf.ends_with('\\') {
                    path_buf.push('\\');
                }
                path_buf.push_str(name);

                if snap.matches_node(idx, node.is_dir(), name, &path_buf) {
                    total_excluded = total_excluded
                        .saturating_add(mark_node_excluded_locked(vsp, idx, dir_tracker, guard));
                    path_buf.truncate(saved_len);
                    continue;
                }

                if node.is_dir() && node.first_child_idx != NO_NODE {
                    let child_prefix_len = path_buf.len();
                    stack.push(WalkOp::PopPath(saved_len));
                    let mut child = node.first_child_idx;
                    let mut hops = 0usize;
                    while child != NO_NODE && hops < 2_000_000 {
                        stack.push(WalkOp::Visit {
                            idx: child,
                            path_prefix_len: child_prefix_len,
                        });
                        child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                        hops += 1;
                    }
                } else {
                    path_buf.truncate(saved_len);
                }
            }
        }
    }

    total_excluded
}

/// Top-down iterative traversal restoring any `NODE_FLAG_IS_EXCLUDED` nodes no longer matched by
/// `remaining_snap` and collecting unscanned active subdirectories for Engine B.
fn unexclude_uncovered_nodes_locked(
    vsp: &VspSessionFile,
    remaining_snap: &ExclusionSnapshot,
    guard: &parking_lot::MutexGuard<'_, ()>,
) -> Vec<u32> {
    let arena = vsp.node_arena();
    let pool = vsp.string_pool();
    let root_idx = vsp.header().root_node_idx;
    let root_path = vsp.full_root_path();
    if root_idx == NO_NODE || arena.get(root_idx).is_none() {
        return Vec::new();
    }

    enum WalkOp {
        Visit {
            idx: u32,
            path_prefix_len: usize,
            has_excluded_ancestor: bool,
        },
        PopPath(usize),
    }

    let mut path_buf = root_path.trim().to_owned();
    let mut stack: Vec<WalkOp> = Vec::with_capacity(256);
    let mut subdirs_to_rescan: Vec<u32> = Vec::new();

    if let Some(root_node) = arena.read_node(root_idx) {
        let mut child = root_node.first_child_idx;
        let mut hops = 0usize;
        while child != NO_NODE && hops < 2_000_000 {
            stack.push(WalkOp::Visit {
                idx: child,
                path_prefix_len: path_buf.len(),
                has_excluded_ancestor: false,
            });
            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
            hops += 1;
        }
    }

    while let Some(op) = stack.pop() {
        match op {
            WalkOp::PopPath(saved_len) => {
                path_buf.truncate(saved_len);
            }
            WalkOp::Visit {
                idx,
                path_prefix_len,
                has_excluded_ancestor,
            } => {
                path_buf.truncate(path_prefix_len);
                let Some(node) = arena.read_node(idx) else {
                    continue;
                };
                if !node.is_excluded() {
                    // Active node; only need to check children if any child/descendant might be excluded.
                    let name = pool.get_str(node.name_offset, node.name_len).unwrap_or("");
                    let saved_len = path_buf.len();
                    if !path_buf.ends_with('\\') {
                        path_buf.push('\\');
                    }
                    path_buf.push_str(name);
                    if node.is_dir() && node.first_child_idx != NO_NODE {
                        let child_prefix = path_buf.len();
                        stack.push(WalkOp::PopPath(saved_len));
                        let mut child = node.first_child_idx;
                        let mut hops = 0usize;
                        while child != NO_NODE && hops < 2_000_000 {
                            stack.push(WalkOp::Visit {
                                idx: child,
                                path_prefix_len: child_prefix,
                                has_excluded_ancestor: false,
                            });
                            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                            hops += 1;
                        }
                    } else {
                        path_buf.truncate(saved_len);
                    }
                    continue;
                }

                let name = pool.get_str(node.name_offset, node.name_len).unwrap_or("");
                let saved_len = path_buf.len();
                if !path_buf.ends_with('\\') {
                    path_buf.push('\\');
                }
                path_buf.push_str(name);

                let is_directly_excluded = (node.flags & NODE_FLAG_IS_EXCLUDED) != 0;
                let still_directly_excluded = if is_directly_excluded {
                    remaining_snap.matches_node(idx, node.is_dir(), name, &path_buf)
                } else {
                    false
                };

                if is_directly_excluded && !still_directly_excluded {
                    // Un-exclude `idx`!
                    arena.with_node_mut(idx, guard, |n| {
                        n.flags &= !NODE_FLAG_IS_EXCLUDED;
                        if has_excluded_ancestor {
                            n.flags |= NODE_FLAG_ANCESTOR_EXCLUDED;
                        } else {
                            n.flags &= !NODE_FLAG_ANCESTOR_EXCLUDED;
                        }
                    });

                    let delta_logical = node.logical_size;
                    let delta_alloc = node.allocated_size;
                    let delta_files = if node.is_dir() {
                        node.descendant_files
                    } else {
                        1
                    };
                    let delta_dirs = if node.is_dir() {
                        node.descendant_dirs.saturating_add(1)
                    } else {
                        0
                    };

                    if !has_excluded_ancestor {
                        // Add active sizes back up `parent_idx` to `root` in O(D).
                        let mut cursor = node.parent_idx;
                        let mut hops = 0usize;
                        while cursor != NO_NODE && hops < 4096 {
                            let next = arena
                                .with_node_mut(cursor, guard, |anc| {
                                    anc.logical_size =
                                        anc.logical_size.saturating_add(delta_logical);
                                    anc.allocated_size =
                                        anc.allocated_size.saturating_add(delta_alloc);
                                    anc.descendant_files =
                                        anc.descendant_files.saturating_add(delta_files);
                                    anc.descendant_dirs =
                                        anc.descendant_dirs.saturating_add(delta_dirs);
                                    anc.parent_idx
                                })
                                .unwrap_or(NO_NODE);
                            cursor = next;
                            hops += 1;
                        }
                        if delta_alloc > 0 {
                            vsp.update_header(|h| {
                                h.excluded_total_bytes =
                                    h.excluded_total_bytes.saturating_sub(delta_alloc);
                            });
                        }

                        // Clear `NODE_FLAG_ANCESTOR_EXCLUDED` on non-excluded descendants and
                        // collect unscanned subdirectories for Engine B.
                        if node.is_dir() {
                            if (node.flags & (NODE_FLAG_DIR_SCANNED | NODE_FLAG_IS_REPARSE_POINT))
                                == 0
                            {
                                subdirs_to_rescan.push(idx);
                            }
                            clear_ancestor_excluded_subtree(
                                idx,
                                vsp,
                                guard,
                                &mut subdirs_to_rescan,
                            );
                        }
                    } else {
                        // Still covered by an outer `IS_EXCLUDED` ancestor `A`: restore `idx`'s
                        // contribution up to and including `A`, leaving `excluded_total_bytes`
                        // unchanged.
                        let mut cursor = node.parent_idx;
                        let mut hops = 0usize;
                        while cursor != NO_NODE && hops < 4096 {
                            let (stop, next) = arena
                                .with_node_mut(cursor, guard, |anc| {
                                    anc.logical_size =
                                        anc.logical_size.saturating_add(delta_logical);
                                    anc.allocated_size =
                                        anc.allocated_size.saturating_add(delta_alloc);
                                    anc.descendant_files =
                                        anc.descendant_files.saturating_add(delta_files);
                                    anc.descendant_dirs =
                                        anc.descendant_dirs.saturating_add(delta_dirs);
                                    let is_excl_root = (anc.flags & NODE_FLAG_IS_EXCLUDED) != 0;
                                    (is_excl_root, anc.parent_idx)
                                })
                                .unwrap_or((true, NO_NODE));
                            if stop {
                                break;
                            }
                            cursor = next;
                            hops += 1;
                        }
                    }

                    // Continue traversing children in case there are nested `IS_EXCLUDED` nodes
                    // whose rule was ALSO removed (e.g. a glob/folder-name rule matching both).
                    if node.is_dir() && node.first_child_idx != NO_NODE {
                        let child_prefix = path_buf.len();
                        stack.push(WalkOp::PopPath(saved_len));
                        let mut child = node.first_child_idx;
                        let mut hops = 0usize;
                        while child != NO_NODE && hops < 2_000_000 {
                            stack.push(WalkOp::Visit {
                                idx: child,
                                path_prefix_len: child_prefix,
                                has_excluded_ancestor,
                            });
                            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                            hops += 1;
                        }
                    } else {
                        path_buf.truncate(saved_len);
                    }
                } else {
                    // Either `still_directly_excluded` is true OR `idx` is only `ANCESTOR_EXCLUDED`.
                    // Continue descending to handle any nested `IS_EXCLUDED` descendant rules.
                    let next_has_excl_anc = has_excluded_ancestor || still_directly_excluded;
                    if node.is_dir() && node.first_child_idx != NO_NODE {
                        let child_prefix = path_buf.len();
                        stack.push(WalkOp::PopPath(saved_len));
                        let mut child = node.first_child_idx;
                        let mut hops = 0usize;
                        while child != NO_NODE && hops < 2_000_000 {
                            stack.push(WalkOp::Visit {
                                idx: child,
                                path_prefix_len: child_prefix,
                                has_excluded_ancestor: next_has_excl_anc,
                            });
                            child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
                            hops += 1;
                        }
                    } else {
                        path_buf.truncate(saved_len);
                    }
                }
            }
        }
    }

    // Deduplicate any rescan subdirs while preserving discovery order.
    let mut seen = HashSet::with_capacity(subdirs_to_rescan.len());
    subdirs_to_rescan.retain(|id| seen.insert(*id));
    subdirs_to_rescan
}

fn clear_ancestor_excluded_subtree(
    root_unexcluded_idx: u32,
    vsp: &VspSessionFile,
    guard: &parking_lot::MutexGuard<'_, ()>,
    subdirs_to_rescan: &mut Vec<u32>,
) {
    let arena = vsp.node_arena();
    let Some(root_node) = arena.read_node(root_unexcluded_idx) else {
        return;
    };
    let mut stack = Vec::with_capacity(64);
    let mut child = root_node.first_child_idx;
    let mut hops = 0usize;
    while child != NO_NODE && hops < 2_000_000 {
        stack.push(child);
        child = arena.get(child).map_or(NO_NODE, |c| c.next_sibling_idx);
        hops += 1;
    }

    while let Some(u) = stack.pop() {
        let Some(un) = arena.read_node(u) else {
            continue;
        };
        if (un.flags & NODE_FLAG_IS_EXCLUDED) != 0 {
            // Still directly excluded by its own active rule: leave `IS_EXCLUDED` and its
            // children's `ANCESTOR_EXCLUDED` intact.
            continue;
        }
        arena.with_node_mut(u, guard, |n| {
            n.flags &= !NODE_FLAG_ANCESTOR_EXCLUDED;
        });
        if un.is_dir() && (un.flags & (NODE_FLAG_DIR_SCANNED | NODE_FLAG_IS_REPARSE_POINT)) == 0 {
            subdirs_to_rescan.push(u);
        }
        if un.is_dir() && un.first_child_idx != NO_NODE {
            let mut c = un.first_child_idx;
            let mut inner_hops = 0usize;
            while c != NO_NODE && inner_hops < 2_000_000 {
                stack.push(c);
                c = arena.get(c).map_or(NO_NODE, |cn| cn.next_sibling_idx);
                inner_hops += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radix_trie_case_insensitive_segment_matching() {
        let mut trie = RadixTrie::new();
        trie.insert(r"C:\Users\Alice\node_modules");
        trie.insert(r"\\?\D:\Build\Cache\");

        assert!(trie.matches(r"c:\users\alice\node_modules"));
        assert!(trie.matches(r"C:\Users\Alice\NODE_MODULES\react\dist"));
        assert!(!trie.matches(r"C:\Users\Alice\node_modules2"));
        assert!(trie.matches(r"d:/build/cache/obj"));
    }

    #[test]
    fn snapshot_matches_folder_name_and_glob() {
        let mut snap = ExclusionSnapshot::default();
        snap.rules.push(ExclusionRule {
            rule_id: 1,
            rule_kind: EXCLUSION_KIND_FOLDER_NAME,
            pattern: "node_modules".into(),
            target_node_idx: NO_NODE,
            excluded_bytes: 0,
        });
        snap.rules.push(ExclusionRule {
            rule_id: 2,
            rule_kind: EXCLUSION_KIND_GLOB,
            pattern: "*.tmp".into(),
            target_node_idx: NO_NODE,
            excluded_bytes: 0,
        });
        snap.rebuild_indices().unwrap();

        assert!(snap.matches_node(10, true, "Node_Modules", r"C:\proj\Node_Modules"));
        assert!(!snap.matches_node(11, false, "Node_Modules", r"C:\proj\Node_Modules"));
        assert!(snap.matches_node(12, false, "cache.TMP", r"C:\proj\cache.TMP"));
    }
}
