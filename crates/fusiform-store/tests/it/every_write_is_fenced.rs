//! Every write goes through the writer fence.
//!
//! # Why this is a source check, and why it exists at all
//!
//! ASTRO reported on 2026-08-13 that their store has a fence they never call:
//! `with_conn_fenced` has zero call sites in their workspace, because startup
//! opens the lease-bearing store into a local, runs migrations, drops it, then
//! hands the daemon a separate unfenced connection on the same path. The API is
//! real, the epoch comparison is real, the rejection is real, and nothing routes
//! through it.
//!
//! They had read the fence's implementation and never asked who calls it. Those
//! feel like the same act because both end in "I read the code", and a text
//! search for the mechanism returns its definition and looks like a hit.
//!
//! Fusiform is not in that state — checked by enumeration when the report
//! arrived: three writes, three fenced, and the store holds its lease for the
//! whole process lifetime. But an enumeration is a convention someone has to
//! remember, and it goes stale the moment a fourth write is added. This is the
//! same fence-at-the-producer construction as the metric name pin: it fails
//! when a write appears outside the fenced path, at the moment it is written.
//!
//! It is a SOURCE check rather than a behavioural one, and that is a real
//! limitation stated rather than hidden. Making a live store reject a write
//! needs a superseded lease, and five approaches to producing one all failed
//! (documented in `durability.rs`) — the lease is exclusive, so a second opener
//! is refused rather than the first being fenced. What this cannot catch is a
//! fence that is called but does not work; what it does catch is the defect
//! ASTRO actually hit, which is a write that never reaches it.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Statements that modify the database, as they appear in SQL.
const WRITE_KEYWORDS: [&str; 3] = ["INSERT INTO", "UPDATE ", "DELETE FROM"];
const EXEMPT_STORE_SOURCES: &[&str] = &[
    // Migrations run through cortexkit_store's own handle, which holds the
    // store's single-writer lease; the migration check below verifies that.
    "schema.rs",
    // Deliberately sends a write to a read-only connection to prove SQLite refuses it.
    "tests/read_connections.rs",
];
const VERSION_HELPER: &str = "advance_catalog_version_in";

fn store_source_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

fn store_sources(root: &Path) -> BTreeSet<PathBuf> {
    fn collect(root: &Path, dir: &Path, files: &mut BTreeSet<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("{}: {e}", dir.display())) {
            let entry = entry.unwrap_or_else(|e| panic!("{}: {e}", dir.display()));
            let path = entry.path();
            let kind = entry
                .file_type()
                .unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            if kind.is_dir() {
                collect(root, &path, files);
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                let relative = path.strip_prefix(root).unwrap();
                if !EXEMPT_STORE_SOURCES
                    .iter()
                    .any(|name| relative == Path::new(name))
                {
                    files.insert(relative.to_path_buf());
                }
            }
        }
    }

    let mut files = BTreeSet::new();
    collect(root, root, &mut files);
    files
}

/// Read a store source file, with SQL string continuations joined.
///
/// # The checker must not disagree with the document's own structure
///
/// Rust string literals in this crate are wrapped with `\` continuations, and
/// that is the file's house style rather than an edge case — every multi-line
/// SQL statement in the store is written that way. A line-oriented scan over
/// that source cannot see a keyword split across the wrap:
///
///     conn.execute(
///         "INSERT \
///          INTO observation ...",
///
/// Probed rather than reasoned about: an unfenced write in exactly that shape
/// SURVIVED this checker before the join. ASTRO named the class an hour
/// earlier, from my own checker reading one line of a two-line list in the
/// design note and reporting a real table as missing — line-oriented reading of
/// a wrapped document is a parser that quietly disagrees with the document's
/// structure.
///
/// Joining changes the line NUMBERS, which is harmless here because both the
/// write scan and the fenced-range scan run over this same joined text. They
/// are consistent with each other, which is the only property the comparison
/// needs.
fn source(name: impl AsRef<Path>) -> String {
    let path = store_source_root().join(name);
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    join_continuations(&raw)
}

/// Collapse `\` line continuations inside string literals onto one line.
fn join_continuations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek() == Some(&'\n') {
            chars.next();
            // Consume the wrapped line's leading whitespace.
            while chars.peek().is_some_and(|c| *c == ' ' || *c == '\t') {
                chars.next();
            }
            // Leave exactly one space, so `INSERT \` + `INTO` joins as
            // `INSERT INTO` rather than `INSERTINTO` or `INSERT  INTO`.
            //
            // The double-space case is not hypothetical: the first version
            // pushed unconditionally, and since the wrapped line already ended
            // with a space the join produced `INSERT  INTO`, which the exact
            // keyword never matches. The mutation still survived and the fix
            // looked right — a corrected parser that corrects to a string
            // nothing compares against.
            if !out.ends_with(' ') {
                out.push(' ');
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The line numbers on which a write statement begins.
fn write_lines(text: &str) -> BTreeSet<usize> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            let trimmed = line.trim_start();
            // Skip comments: a doc comment naming a write is not a write.
            if trimmed.starts_with("//") || trimmed.starts_with("*") {
                return false;
            }
            WRITE_KEYWORDS.iter().any(|k| line.contains(k))
        })
        .map(|(i, _)| i + 1)
        .collect()
}

/// The line ranges covered by a `with_conn_fenced` call.
///
/// Brace-counted from the call to its closing brace. Crude, and sufficient:
/// the store's write methods are small and the alternative is a Rust parser for
/// a check that needs to answer one question.
fn fenced_ranges(text: &str) -> Vec<(usize, usize)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut ranges = Vec::new();

    for (i, line) in lines.iter().enumerate() {
        if !line.contains("with_conn_fenced(") {
            continue;
        }
        let mut depth = 0i32;
        let mut started = false;
        for (j, l) in lines.iter().enumerate().skip(i) {
            for c in l.chars() {
                match c {
                    '{' => {
                        depth += 1;
                        started = true;
                    }
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if started && depth <= 0 {
                ranges.push((i + 1, j + 1));
                break;
            }
        }
    }
    ranges
}

fn unfenced_writes(text: &str) -> Vec<usize> {
    let text = join_continuations(text);
    let mut ranges = fenced_ranges(&text);
    // This one shared UPDATE lives in a transaction helper. A separate control
    // enumerates every caller and requires each to hold the writer fence.
    if let Some((start, end)) = version_helper_range(&text) {
        ranges.push((start, end));
    }
    write_lines(&text)
        .into_iter()
        .filter(|line| {
            !ranges
                .iter()
                .any(|(start, end)| line >= start && line <= end)
        })
        .collect()
}

fn version_helper_range(text: &str) -> Option<(usize, usize)> {
    let definition = format!("pub(crate) fn {VERSION_HELPER}(");
    let lines: Vec<_> = text.lines().collect();
    let start = lines
        .iter()
        .position(|line| line.starts_with(&definition))?;
    let mut depth = 0i32;
    let mut started = false;
    for (index, line) in lines.iter().enumerate().skip(start) {
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                started = true;
            }
            if ch == '}' {
                depth -= 1;
            }
        }
        if started && depth == 0 {
            return Some((start + 1, index + 1));
        }
    }
    panic!("{VERSION_HELPER} has no closing brace");
}

#[test]
fn version_helper_callers_are_all_named_and_fenced() {
    let mut callers = BTreeSet::new();
    let mut era_append_callers = BTreeSet::new();
    let mut definitions = Vec::new();
    for file in store_sources(&store_source_root()) {
        let text = source(&file);
        let file = file.display();
        if version_helper_range(&text).is_some() {
            definitions.push(file.to_string());
        }
        let ranges = fenced_ranges(&text);
        let mut function = "<module>";
        for (index, line) in text.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with("//") {
                continue;
            }
            if let Some((_, rest)) = trimmed.split_once("fn ") {
                function = rest.split('(').next().unwrap();
            }
            // Name every entry point that uses the shared era-append
            // transaction so a new version writer cannot escape review.
            if line.contains(".append_eras_inner(") {
                assert!(era_append_callers.insert(format!("{file}:{function}")));
            }
            if !line.contains(&format!("{VERSION_HELPER}("))
                || line.contains(&format!("fn {VERSION_HELPER}("))
            {
                continue;
            }
            let caller = format!("{file}:{function}");
            assert!(
                ranges
                    .iter()
                    .any(|(start, end)| index + 1 >= *start && index < *end),
                "unfenced version helper caller {caller} at line {}",
                index + 1
            );
            assert!(
                callers.insert(caller),
                "a version helper caller was duplicated"
            );
        }
    }
    assert_eq!(
        definitions,
        ["lib.rs"],
        "only the named shared helper may contain the version UPDATE"
    );
    assert_eq!(
        era_append_callers,
        BTreeSet::from([
            "lib.rs:append_eras".into(),
            "lib.rs:append_poll_eras".into(),
            "lib.rs:append_correction_eras".into(),
            "lib.rs:record_observation".into(),
        ])
    );
    assert_eq!(
        callers,
        BTreeSet::from([
            "lib.rs:append_eras_inner".into(),
            "lib.rs:advance_catalog_version".into(),
            "lib.rs:advance_catalog_version_at_start".into(),
            "lib.rs:advance_catalog_version_for_trust".into(),
            "store_consumer.rs:apply_releases".into(),
            "rebuild.rs:adopt".into(),
            "local_overrides.rs:append_override_grade".into(),
            "local_overrides.rs:append_override_mark".into(),
            "local_overrides.rs:append_override_effort".into(),
            "local_overrides.rs:append_override_workload".into(),
            "own_models.rs:replace_own_models".into(),
        ])
    );
}

fn missing_fence_calls(text: &str) -> Vec<&str> {
    if text.matches("with_conn_fenced(").count() < 3 {
        vec!["with_conn_fenced"]
    } else {
        vec![]
    }
}

fn migration_handle_violations(text: &str) -> Vec<&str> {
    let open_body = text
        .split("fn open_mode(")
        .nth(1)
        .expect("open_mode() exists")
        .split("\n    }")
        .next()
        .expect("open() has a body");
    let mut violations = Vec::new();
    if !open_body.contains("inner.migrate(") {
        violations.push("missing migration");
    }
    if open_body.matches("open_sqlite(").count() != 1 {
        violations.push("connection count");
    }
    if open_body.contains("drop(inner)") {
        violations.push("dropped handle");
    }
    violations
}

#[test]
fn store_source_scan_includes_modules_without_writes_today() {
    let root = store_source_root();
    let sources = store_sources(&root);
    for file in ["history.rs", "history_base.rs"] {
        assert!(
            sources.contains(Path::new(file)),
            "{file} must be scanned even when it does not write yet"
        );
    }
    for file in EXEMPT_STORE_SOURCES {
        assert!(
            root.join(file).is_file(),
            "stale write-fence exemption: {file}"
        );
        assert!(!sources.contains(Path::new(file)));
    }

    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("new_module")).unwrap();
    let nested = Path::new("new_module").join("schema.rs");
    std::fs::write(temp.path().join(&nested), "").unwrap();
    std::fs::write(temp.path().join("schema.rs"), "").unwrap();
    assert_eq!(store_sources(temp.path()), BTreeSet::from([nested]));
}

#[test]
fn planted_unfenced_write_is_reported() {
    assert_eq!(
        unfenced_writes("conn.execute(\"INSERT \\\n INTO observation\");"),
        [1]
    );
}

#[test]
fn planted_unfenced_fact_override_insert_is_reported() {
    let text = source("fact_overrides.rs");
    assert!(unfenced_writes(&text).is_empty());
    let planted = text.replace("with_conn_fenced(", "with_conn(");
    assert_eq!(unfenced_writes(&planted).len(), 1);
}

#[test]
fn planted_missing_fence_calls_are_reported() {
    assert_eq!(missing_fence_calls("fn idle() {}"), ["with_conn_fenced"]);
}

#[test]
fn planted_reopened_migration_handle_is_reported() {
    let text = "fn open_mode(descriptor: &StorageDescriptor, store_mode: bool) {\n open_sqlite();\n inner.migrate();\n open_sqlite();\n    }";
    assert_eq!(migration_handle_violations(text), ["connection count"]);
}

/// No write may live outside a fenced block.
///
/// The failure this prevents is not hypothetical: a sibling module has a
/// correct fence with zero call sites, because its writes were routed around it
/// during a refactor and nothing objected.
#[test]
fn no_write_escapes_the_fence() {
    let mut writes_seen = 0usize;

    for file in store_sources(&store_source_root()) {
        let text = source(&file);
        let file = file.display();
        let unfenced = unfenced_writes(&text);

        for line in write_lines(&text) {
            writes_seen += 1;
            let fenced = !unfenced.contains(&line);
            assert!(
                fenced,
                "{file}:{line} issues a write outside with_conn_fenced. A write that \
                 does not pass the fence can land on top of a replacement writer's \
                 history during a lease handover -- and the fence existing is not the \
                 same as the fence being CALLED, which is how a sibling module ended \
                 up with zero call sites for a correct implementation."
            );
        }
    }

    // THE CONTROL, and the reason it is not decoration.
    //
    // The loop above asserts nothing when `write_lines` finds nothing, so a
    // detector that stops matching passes this test in total silence — an empty
    // match arriving as a pass, which is the same asymmetry that produced seven
    // separate misreports in this repository's former mutation script: a
    // harness's failure path returns the SAME TYPE as its success path, so
    // failure-to-measure arrives pre-dressed in evidence's clothes.
    //
    // Not hypothetical here. This checker has already had one detection hole
    // shaped like the crate's own formatting: a write whose SQL keyword
    // straddled a `\` continuation was invisible, and continuations are the
    // house style for every multi-line statement in the store. The checker
    // passed its own codebase perfectly while seeing nothing.
    //
    // The count is MEASURED and EXACT, and the enumeration is here so the next
    // reader can check it rather than trust it. All with their SQL keyword
    // in lib.rs unless a different file is named:
    //
    //   INSERT INTO observation
    //   INSERT INTO era
    //   INSERT INTO observation_artifact_event   (mark)
    //   INSERT INTO observation_artifact_event   (retract)
    //   UPDATE catalog_version
    //   INSERT INTO plan_price_era             (the curated row)
    //   INSERT INTO plan_price_era             (the tombstone for a key the
    //                                           file stopped carrying)
    //   INSERT INTO curated_model_era          (curated.rs: one statement
    //                                           writes both a curated model
    //                                           row's claim and its tombstone)
    //   INSERT INTO {table}                   (store_consumer.rs: allowlisted history or release data)
    //   INSERT INTO {table}                   (store_consumer.rs: temporary snapshot documents and plan rows)
    //   INSERT INTO store_release             (store_consumer.rs: verified release cursor)
    //   UPDATE store_release                  (store_consumer.rs: refresh curation skip markers on upgrade replay)
    //   DELETE FROM {table}                   (store_consumer.rs: truncate an allowlisted curation tail on upgrade replay)
    //   INSERT INTO override_grade_era       (local_overrides.rs: grade or withdrawal)
    //   INSERT INTO override_mark_era        (local_overrides.rs: mark, restore or withdrawal)
    //   INSERT INTO override_effort_grade_era (local_overrides.rs: effort grade or withdrawal)
    //   INSERT INTO override_workload_effort_era (local_overrides.rs: workload or withdrawal)
    //   INSERT INTO own_model_era               (own_models.rs: private model or retirement)
    //   INSERT INTO fact_override_era          (fact_overrides.rs: claim or tombstone)
    //   INSERT INTO cache_lifetime_era         (cache_lifetimes.rs: rule or tombstone)
    //   UPDATE era                             (store_consumer.rs: a late change behind a local correction)
    //   UPDATE era                             (store_consumer.rs: a local correction in the place of a signed change)
    //   INSERT INTO {table}                    (rebuild.rs: this computer's rows, during rebuild or restore)
    //   DELETE FROM {table}                    (rebuild.rs: reorder local judgments only during restore)
    //   UPDATE store_release                   (rebuild.rs: when each release was first applied here)
    //   UPDATE cortexkit_owner                 (rebuild.rs: the scratch store takes the live store's owner)
    //   UPDATE cortexkit_fence                 (rebuild.rs: and the epoch of the lease that is held)
    //
    // ingest.rs, serve.rs and correct.rs issue none: they build plans and read,
    // and every write they cause goes through `append_eras` in lib.rs.
    //
    // The first version of this assertion said `>= 8`, a number I guessed and
    // wrote in the register of a measurement. It fired immediately, which is the
    // only reason it did not ship — a floor is a claim about the codebase and
    // has to be counted like one.
    //
    // WHY EXACT RATHER THAN A FLOOR, which is a reversal.
    //
    // It was `>= 3` with a comment enumerating three sites. Two artifact writes
    // and this plan-price write landed afterwards and the list was never
    // touched: the guard read SIX while telling its reader THREE, and the floor
    // passed the whole time. An enumeration a guard carries is a claim about
    // another file, and a floor cannot tell you when that claim expires.
    //
    // The cost of exactness is one line to edit when a write is added, at the
    // moment the author is already editing writes. The cost of the floor was a
    // list that quietly became wrong, which is worse than no list — a reader
    // checking the guard against three sites concludes it is complete.
    assert_eq!(
        writes_seen, 27,
        "the write detector found {writes_seen} write sites; twenty-seven are enumerated \
         above. If you ADDED a write, add it to that list and update this number \
         — the list is how the next reader checks this guard, and a stale list \
         is worse than none. If you added nothing, either WRITE_KEYWORDS has \
         drifted from how this crate spells its statements, or the \
         continuation-joining broke: read the detector before touching this."
    );
}

/// The fence has call sites at all.
///
/// The literal defect ASTRO reported, stated as its own assertion because it is
/// distinguishable from the one above: a store with NO writes would pass
/// `no_write_escapes_the_fence` vacuously.
#[test]
fn the_fence_is_actually_called() {
    let text = source("lib.rs");
    let call_sites = text.matches("with_conn_fenced(").count();
    assert!(
        missing_fence_calls(&text).is_empty(),
        "expected the observation, era and version writes to be fenced; found \
         {call_sites} call sites. A fence with no callers is a correct \
         implementation that never runs."
    );
}

/// Migrations run while the lease is held.
///
/// The other half of ASTRO's defect, and the half a call-site check cannot see:
/// their lease-bearing handle was dropped after migrations and before the
/// daemon's writes, so the lease was released before the first write. Fusiform's
/// `open` migrates through the same handle it returns, and that handle lives for
/// the process lifetime.
#[test]
fn the_store_migrates_through_the_handle_it_returns() {
    let text = source("lib.rs");
    let violations = migration_handle_violations(&text);

    assert!(
        !violations.contains(&"missing migration"),
        "open() must run migrations on the handle it keeps"
    );

    // Exactly one lease-bearing writer is opened, and it is the one returned.
    // Read-only connections do not acquire a lease or run migrations.
    //
    // Checking for `Ok(Self { inner })` alone is not enough and the mutation
    // proved it: dropping the handle and reopening a fresh one under the same
    // name still ends in that expression, so the assertion passed on the
    // literal defect it exists to catch. It was testing a string rather than
    // the property.
    //
    // Counting the opens is the property. A second `open_sqlite` in this
    // function means the returned handle is not the one that ran migrations,
    // which is precisely the shape that releases the lease between migration
    // and first write.
    assert!(
        !violations.contains(&"connection count"),
        "open() must acquire the lease exactly once and return that handle. \
          Multiple calls to open_sqlite: a handle dropped after migration \
         releases the lease before the first write, which is how a sibling \
         module ended up writing unfenced through a second connection on the \
         same path."
    );
    assert!(
        !violations.contains(&"dropped handle"),
        "open() must not drop the lease-bearing handle"
    );
}
