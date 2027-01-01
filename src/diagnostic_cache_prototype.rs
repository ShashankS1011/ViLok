//! Isolated prototype for issue #424: incremental in-memory diagnostic
//! invalidation for edited programs.
//!
//! The cache is keyed by source revision and fixed analysis settings. Each
//! function/task unit is fingerprinted from its own content plus the
//! signatures of the units it depends on, so an edit invalidates the edited
//! unit and every transitive dependent, while unaffected units reuse their
//! diagnostics with spans rebased to the new snapshot. Results are required
//! to match a full check of the same snapshot; the integration tests assert
//! that equivalence after insertion, deletion, renames, argument-kind
//! changes, dependency changes, and invalid intermediate edits.
//!
//! Bounds: unit count, name/body/call sizes, retained snapshots, and cached
//! entries are all capped, and stale revisions are rejected instead of
//! serving diagnostics computed for an older snapshot. No parser grammar,
//! interpreter semantics, dependencies, or host permissions are touched.

use std::collections::{BTreeMap, BTreeSet};

pub const MAX_UNITS: usize = 64;
pub const MAX_NAME_BYTES: usize = 64;
pub const MAX_BODY_BYTES: usize = 4096;
pub const MAX_CALLS_PER_UNIT: usize = 32;
pub const MAX_RETAINED_SNAPSHOTS: usize = 4;
pub const MAX_CACHE_ENTRIES: usize = 256;

/// Marker an editor snapshot can carry for a syntactically invalid
/// intermediate edit. The prototype treats it as a parse diagnostic rather
/// than guessing at grammar.
pub const INVALID_MARKER: &str = "\u{1}invalid";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArgKind {
    Number,
    Text,
    Flag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Call {
    pub target: String,
    pub arg_kinds: Vec<ArgKind>,
}

/// One function/task in a program snapshot. `span_start` is the byte offset
/// of the unit in the edited source; it is deliberately excluded from the
/// fingerprint so pure insertions above a unit reuse its diagnostics with
/// rebased spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unit {
    pub name: String,
    pub params: Vec<ArgKind>,
    pub body: String,
    pub calls: Vec<Call>,
    pub span_start: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub revision: u64,
    pub units: Vec<Unit>,
}

/// Fixed analysis settings. Changing them clears the cache because cached
/// diagnostics were computed under different rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Settings {
    pub strict_arg_kinds: bool,
    pub warn_unused: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            strict_arg_kinds: true,
            warn_unused: false,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Diagnostic {
    pub unit: String,
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
    pub span_start: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// Revision is not newer than the last accepted snapshot.
    StaleRevision {
        offered: u64,
        current: u64,
    },
    TooManyUnits,
    NameTooLong,
    BodyTooLong,
    TooManyCalls,
    EmptyName,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub reused_units: usize,
    pub recomputed_units: usize,
    pub retained_snapshots: usize,
    pub cache_entries: usize,
}

fn fingerprint(parts: &[&[u8]]) -> u64 {
    // FNV-1a; deterministic across runs, no dependency needed.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in part.iter().chain(std::iter::once(&0xff)) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

fn kinds_bytes(kinds: &[ArgKind]) -> Vec<u8> {
    kinds
        .iter()
        .map(|kind| match kind {
            ArgKind::Number => b'n',
            ArgKind::Text => b't',
            ArgKind::Flag => b'f',
        })
        .collect()
}

fn validate(snapshot: &Snapshot) -> Result<(), Error> {
    if snapshot.units.len() > MAX_UNITS {
        return Err(Error::TooManyUnits);
    }
    for unit in &snapshot.units {
        if unit.name.is_empty() {
            return Err(Error::EmptyName);
        }
        if unit.name.len() > MAX_NAME_BYTES {
            return Err(Error::NameTooLong);
        }
        if unit.body.len() > MAX_BODY_BYTES {
            return Err(Error::BodyTooLong);
        }
        if unit.calls.len() > MAX_CALLS_PER_UNIT {
            return Err(Error::TooManyCalls);
        }
    }
    Ok(())
}

/// Diagnostics for one unit, given the signature table of the snapshot.
/// Span offsets are stored relative to the unit start so cached entries can
/// be rebased after insertions or deletions elsewhere in the source.
fn check_unit(
    unit: &Unit,
    signatures: &BTreeMap<&str, &[ArgKind]>,
    invalid_units: &BTreeSet<&str>,
    settings: Settings,
) -> Vec<Diagnostic> {
    let mut out = Vec::new();
    let mut push = |severity, code, message: String| {
        out.push(Diagnostic {
            unit: unit.name.clone(),
            severity,
            code,
            message,
            span_start: unit.span_start,
        });
    };
    if invalid_units.contains(unit.name.as_str()) {
        push(
            Severity::Error,
            "invalid-edit",
            format!("{} does not parse yet", unit.name),
        );
        return out;
    }
    for call in &unit.calls {
        match signatures.get(call.target.as_str()) {
            None => push(
                Severity::Error,
                "unknown-task",
                format!("{} calls unknown task {}", unit.name, call.target),
            ),
            Some(expected) => {
                if invalid_units.contains(call.target.as_str()) {
                    push(
                        Severity::Error,
                        "dependency-invalid",
                        format!("{} depends on invalid task {}", unit.name, call.target),
                    );
                } else if settings.strict_arg_kinds && *expected != call.arg_kinds.as_slice() {
                    push(
                        Severity::Error,
                        "arg-kind-mismatch",
                        format!(
                            "{} passes wrong argument kinds to {}",
                            unit.name, call.target
                        ),
                    );
                }
            }
        }
    }
    out
}

fn signature_table(snapshot: &Snapshot) -> BTreeMap<&str, &[ArgKind]> {
    snapshot
        .units
        .iter()
        .map(|unit| (unit.name.as_str(), unit.params.as_slice()))
        .collect()
}

fn invalid_set(snapshot: &Snapshot) -> BTreeSet<&str> {
    snapshot
        .units
        .iter()
        .filter(|unit| unit.body.contains(INVALID_MARKER))
        .map(|unit| unit.name.as_str())
        .collect()
}

fn duplicate_diagnostics(snapshot: &Snapshot) -> Vec<Diagnostic> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for unit in &snapshot.units {
        if !seen.insert(unit.name.as_str()) {
            out.push(Diagnostic {
                unit: unit.name.clone(),
                severity: Severity::Error,
                code: "duplicate-task",
                message: format!("task {} is defined more than once", unit.name),
                span_start: unit.span_start,
            });
        }
    }
    out
}

fn unused_diagnostics(snapshot: &Snapshot, settings: Settings) -> Vec<Diagnostic> {
    if !settings.warn_unused {
        return Vec::new();
    }
    let called: BTreeSet<&str> = snapshot
        .units
        .iter()
        .flat_map(|unit| unit.calls.iter().map(|call| call.target.as_str()))
        .collect();
    snapshot
        .units
        .iter()
        .filter(|unit| !called.contains(unit.name.as_str()))
        .map(|unit| Diagnostic {
            unit: unit.name.clone(),
            severity: Severity::Warning,
            code: "unused-task",
            message: format!("task {} is never called", unit.name),
            span_start: unit.span_start,
        })
        .collect()
}

/// Reference implementation: check every unit from scratch. Incremental
/// results must equal this for the same snapshot and settings.
pub fn full_check(snapshot: &Snapshot, settings: Settings) -> Result<Vec<Diagnostic>, Error> {
    validate(snapshot)?;
    let signatures = signature_table(snapshot);
    let invalid = invalid_set(snapshot);
    let mut out = duplicate_diagnostics(snapshot);
    for unit in &snapshot.units {
        out.extend(check_unit(unit, &signatures, &invalid, settings));
    }
    out.extend(unused_diagnostics(snapshot, settings));
    out.sort();
    Ok(out)
}

struct CachedUnit {
    fingerprint: u64,
    /// Diagnostics with spans relative to the unit start at cache time.
    relative: Vec<Diagnostic>,
    cached_at_revision: u64,
}

pub struct DiagnosticCache {
    settings: Settings,
    current_revision: Option<u64>,
    entries: BTreeMap<String, CachedUnit>,
    retained: Vec<u64>,
    last_stats: Stats,
}

impl DiagnosticCache {
    pub fn new(settings: Settings) -> Self {
        Self {
            settings,
            current_revision: None,
            entries: BTreeMap::new(),
            retained: Vec::new(),
            last_stats: Stats::default(),
        }
    }

    pub fn set_settings(&mut self, settings: Settings) {
        if settings != self.settings {
            self.settings = settings;
            self.entries.clear();
        }
    }

    pub fn stats(&self) -> Stats {
        self.last_stats.clone()
    }

    /// Fingerprint covers the unit's own content plus each dependency's
    /// existence, signature, and invalid state, so renames, argument-kind
    /// changes, and dependency edits all change dependents' fingerprints.
    fn unit_fingerprint(&self, unit: &Unit, snapshot: &Snapshot) -> u64 {
        let signatures = signature_table(snapshot);
        let invalid = invalid_set(snapshot);
        let mut parts: Vec<Vec<u8>> = vec![
            unit.name.as_bytes().to_vec(),
            kinds_bytes(&unit.params),
            unit.body.as_bytes().to_vec(),
            vec![u8::from(self.settings.strict_arg_kinds)],
        ];
        for call in &unit.calls {
            parts.push(call.target.as_bytes().to_vec());
            parts.push(kinds_bytes(&call.arg_kinds));
            match signatures.get(call.target.as_str()) {
                Some(expected) => parts.push(kinds_bytes(expected)),
                None => parts.push(b"missing".to_vec()),
            }
            parts.push(vec![u8::from(invalid.contains(call.target.as_str()))]);
        }
        let refs: Vec<&[u8]> = parts.iter().map(Vec::as_slice).collect();
        fingerprint(&refs)
    }

    pub fn check(&mut self, snapshot: &Snapshot) -> Result<Vec<Diagnostic>, Error> {
        validate(snapshot)?;
        if let Some(current) = self.current_revision
            && snapshot.revision <= current
        {
            return Err(Error::StaleRevision {
                offered: snapshot.revision,
                current,
            });
        }
        let signatures = signature_table(snapshot);
        let invalid = invalid_set(snapshot);
        let mut out = duplicate_diagnostics(snapshot);
        let mut reused = 0usize;
        let mut recomputed = 0usize;
        let present: BTreeSet<&str> = snapshot
            .units
            .iter()
            .map(|unit| unit.name.as_str())
            .collect();
        // Drop entries for renamed or deleted units so stale diagnostics
        // can never resurface under an old name.
        self.entries
            .retain(|name, _| present.contains(name.as_str()));
        for unit in &snapshot.units {
            let print = self.unit_fingerprint(unit, snapshot);
            match self.entries.get(&unit.name) {
                Some(cached) if cached.fingerprint == print => {
                    reused += 1;
                    for diag in &cached.relative {
                        let mut rebased = diag.clone();
                        rebased.span_start = unit.span_start + diag.span_start;
                        out.push(rebased);
                    }
                }
                _ => {
                    recomputed += 1;
                    let fresh = check_unit(unit, &signatures, &invalid, self.settings);
                    let relative = fresh
                        .iter()
                        .map(|diag| {
                            let mut rel = diag.clone();
                            rel.span_start = diag.span_start - unit.span_start;
                            rel
                        })
                        .collect();
                    self.entries.insert(
                        unit.name.clone(),
                        CachedUnit {
                            fingerprint: print,
                            relative,
                            cached_at_revision: snapshot.revision,
                        },
                    );
                    out.extend(fresh);
                }
            }
        }
        // Bound cache work: evict oldest entries beyond the cap.
        while self.entries.len() > MAX_CACHE_ENTRIES {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.cached_at_revision)
                .map(|(name, _)| name.clone());
            match oldest {
                Some(name) => {
                    self.entries.remove(&name);
                }
                None => break,
            }
        }
        out.extend(unused_diagnostics(snapshot, self.settings));
        out.sort();
        self.current_revision = Some(snapshot.revision);
        self.retained.push(snapshot.revision);
        if self.retained.len() > MAX_RETAINED_SNAPSHOTS {
            let excess = self.retained.len() - MAX_RETAINED_SNAPSHOTS;
            self.retained.drain(..excess);
        }
        self.last_stats = Stats {
            reused_units: reused,
            recomputed_units: recomputed,
            retained_snapshots: self.retained.len(),
            cache_entries: self.entries.len(),
        };
        Ok(out)
    }
}
