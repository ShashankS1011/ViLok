#![forbid(unsafe_code)]

#[path = "../src/diagnostic_cache_prototype.rs"]
mod diagnostic_cache_prototype;

use diagnostic_cache_prototype::{
    ArgKind, Call, DiagnosticCache, Error, INVALID_MARKER, MAX_RETAINED_SNAPSHOTS, MAX_UNITS,
    Settings, Snapshot, Unit, full_check,
};

fn unit(name: &str, span_start: usize, body: &str, calls: Vec<Call>) -> Unit {
    Unit {
        name: name.to_string(),
        params: vec![ArgKind::Number],
        body: body.to_string(),
        calls,
        span_start,
    }
}

fn call(target: &str, kinds: Vec<ArgKind>) -> Call {
    Call {
        target: target.to_string(),
        arg_kinds: kinds,
    }
}

fn base(revision: u64) -> Snapshot {
    let mut other = unit("other", 80, "idle", vec![]);
    other.params = vec![ArgKind::Flag];
    Snapshot {
        revision,
        units: vec![
            unit("main", 0, "run", vec![call("greet", vec![ArgKind::Number])]),
            unit("greet", 40, "show", vec![]),
            other,
        ],
    }
}

fn assert_equivalent(cache: &mut DiagnosticCache, snapshot: &Snapshot) {
    let settings = Settings::default();
    let incremental = cache.check(snapshot).unwrap();
    let full = full_check(snapshot, settings).unwrap();
    assert_eq!(incremental, full, "revision {}", snapshot.revision);
}

#[test]
fn insertion_and_deletion_reuse_unaffected_units() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));

    // Insert a new unit above the others: spans shift, content does not.
    let mut inserted = base(2);
    inserted.units.insert(0, unit("header", 0, "note", vec![]));
    for unit in inserted.units.iter_mut().skip(1) {
        unit.span_start += 30;
    }
    assert_equivalent(&mut cache, &inserted);
    assert_eq!(cache.stats().reused_units, 3);
    assert_eq!(cache.stats().recomputed_units, 1);

    // Delete it again; the rest still reuse.
    assert_equivalent(&mut cache, &base(3));
    assert_eq!(cache.stats().reused_units, 3);
}

#[test]
fn renamed_task_invalidates_dependents() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));
    let mut renamed = base(2);
    renamed.units[1].name = "welcome".to_string();
    assert_equivalent(&mut cache, &renamed);
    // main now calls an unknown task, so it must have recomputed.
    assert!(cache.stats().recomputed_units >= 2);
    let diagnostics = full_check(&renamed, Settings::default()).unwrap();
    assert!(diagnostics.iter().any(|d| d.code == "unknown-task"));
}

#[test]
fn changed_argument_kind_invalidates_callers() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));
    let mut changed = base(2);
    changed.units[1].params = vec![ArgKind::Text];
    assert_equivalent(&mut cache, &changed);
    let diagnostics = full_check(&changed, Settings::default()).unwrap();
    assert!(diagnostics.iter().any(|d| d.code == "arg-kind-mismatch"));
    assert!(cache.stats().reused_units < 3);
}

#[test]
fn changed_dependency_is_rechecked() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));
    let mut changed = base(2);
    changed.units[0].calls = vec![call("other", vec![ArgKind::Text])];
    assert_equivalent(&mut cache, &changed);
    assert_eq!(cache.stats().recomputed_units, 1);
}

#[test]
fn invalid_intermediate_edit_then_fix() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));
    let mut invalid = base(2);
    invalid.units[1].body = format!("show {INVALID_MARKER}");
    assert_equivalent(&mut cache, &invalid);
    let diagnostics = full_check(&invalid, Settings::default()).unwrap();
    assert!(diagnostics.iter().any(|d| d.code == "invalid-edit"));
    assert!(diagnostics.iter().any(|d| d.code == "dependency-invalid"));
    // Fixing the edit must not serve the poisoned cached diagnostics.
    assert_equivalent(&mut cache, &base(3));
    assert!(
        full_check(&base(3), Settings::default())
            .unwrap()
            .is_empty()
    );
}

#[test]
fn stale_revisions_are_rejected() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(5));
    assert_eq!(
        cache.check(&base(5)),
        Err(Error::StaleRevision {
            offered: 5,
            current: 5
        })
    );
    assert!(matches!(
        cache.check(&base(4)),
        Err(Error::StaleRevision { .. })
    ));
}

#[test]
fn bounds_and_retention_are_enforced() {
    let mut cache = DiagnosticCache::new(Settings::default());
    for revision in 1..=10 {
        assert_equivalent(&mut cache, &base(revision));
    }
    assert_eq!(cache.stats().retained_snapshots, MAX_RETAINED_SNAPSHOTS);
    assert!(cache.stats().cache_entries <= 3);

    let too_many = Snapshot {
        revision: 11,
        units: (0..=MAX_UNITS)
            .map(|i| unit(&format!("u{i}"), i * 10, "x", vec![]))
            .collect(),
    };
    assert_eq!(cache.check(&too_many), Err(Error::TooManyUnits));
}

#[test]
fn settings_change_clears_cache() {
    let mut cache = DiagnosticCache::new(Settings::default());
    assert_equivalent(&mut cache, &base(1));
    cache.set_settings(Settings {
        strict_arg_kinds: false,
        warn_unused: true,
    });
    let snapshot = base(2);
    let incremental = cache.check(&snapshot).unwrap();
    assert_eq!(cache.stats().reused_units, 0);
    assert_eq!(
        incremental,
        full_check(
            &snapshot,
            Settings {
                strict_arg_kinds: false,
                warn_unused: true,
            },
        )
        .unwrap()
    );
    assert!(incremental.iter().any(|d| d.code == "unused-task"));
}
