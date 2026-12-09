//! The parity ledger cannot drift from the engine.
//!
//! `docs/technical/rust-parity-ledger.md` is generated from
//! [`xpst_cli::implemented::IMPLEMENTED`], the checked-in command manifest and
//! the per-command network audit. These tests fail when:
//!
//! * the committed doc differs from what the engine would render
//!   (`cargo xtask ledger --write` regenerates it),
//! * a command gains behaviour without a ledger row, or a row claims behaviour
//!   that `dispatch` does not have,
//! * a command exists in the manifest with no network classification, or
//! * the reported implemented count disagrees with the table.

use std::path::PathBuf;

use xpst_cli::{implemented, ledger, parity};

fn ledger_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(ledger::LEDGER_PATH)
}

fn committed() -> String {
    std::fs::read_to_string(ledger_path()).unwrap_or_else(|error| {
        panic!(
            "cannot read {}: {error}. Regenerate with `cargo xtask ledger --write`.",
            ledger_path().display()
        )
    })
}

/// The data rows of the ledger table, as (command, status, owner, network).
fn rows(document: &str) -> Vec<(String, String, String, String)> {
    document
        .lines()
        .filter(|line| line.starts_with("| `"))
        .filter_map(|line| {
            let cells: Vec<&str> = line.split('|').map(str::trim).collect();
            // "", command, status, owner, network, ""
            if cells.len() < 6 {
                return None;
            }
            Some((
                cells[1].trim_matches('`').to_string(),
                cells[2].to_string(),
                cells[3].to_string(),
                cells[4].to_string(),
            ))
        })
        .collect()
}

#[test]
fn the_committed_ledger_is_what_the_engine_renders() {
    let rendered = ledger::render();
    let committed = committed();
    if rendered != committed {
        // Point at the first differing line instead of dumping two documents.
        for (number, (left, right)) in rendered.lines().zip(committed.lines()).enumerate() {
            if left != right {
                panic!(
                    "{} is stale at line {}:\n  engine:   {left}\n  committed: {right}\n\
                     Regenerate with `cargo xtask ledger --write`.",
                    ledger::LEDGER_PATH,
                    number + 1
                );
            }
        }
        panic!(
            "{} has {} lines, the engine renders {} — regenerate with \
             `cargo xtask ledger --write`.",
            ledger::LEDGER_PATH,
            committed.lines().count(),
            rendered.lines().count()
        );
    }
}

#[test]
fn the_ledger_has_exactly_one_row_per_leaf_command() {
    let document = committed();
    let rows = rows(&document);
    let leaves = xpst_cli::ledger::leaves();
    let mut listed: Vec<String> = rows.iter().map(|row| row.0.clone()).collect();
    listed.sort();
    assert_eq!(
        listed, leaves,
        "the ledger's command set drifted from the parity manifest"
    );
    // A row count guard: an emptied table would otherwise pass the comparison.
    assert_eq!(leaves.len(), 88, "expected 88 leaf commands");
    assert_eq!(
        xpst_cli::ledger::groups().len(),
        14,
        "expected 14 group commands"
    );
    assert_eq!(
        parity::python_network().entries.len(),
        102,
        "the network audit must classify every non-root command path"
    );
    let mut audited: Vec<String> = parity::python_network()
        .entries
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    audited.sort();
    let mut manifest_paths: Vec<String> = parity::all_paths()
        .into_iter()
        .filter(|path| !path.is_empty())
        .collect();
    manifest_paths.sort();
    assert_eq!(
        audited, manifest_paths,
        "the network audit must name exactly the manifest's command paths"
    );
}

#[test]
fn every_implemented_command_is_marked_implemented_and_nothing_else_is() {
    let document = committed();
    let rows = rows(&document);
    for entry in implemented::IMPLEMENTED {
        let row = rows
            .iter()
            .find(|row| row.0 == entry.path)
            .unwrap_or_else(|| panic!("`{}` is implemented but has no ledger row", entry.path));
        assert_eq!(
            row.1, "implemented",
            "`{}` has behaviour but the ledger calls it a stub",
            entry.path
        );
        assert_eq!(
            row.2, entry.owner,
            "`{}` names a different owner than the engine table",
            entry.path
        );
    }
    for row in &rows {
        if row.1 == "implemented" {
            assert!(
                implemented::lookup(&row.0).is_some(),
                "the ledger says `{}` is implemented but dispatch would answer NOT_IMPLEMENTED",
                row.0
            );
        }
    }
}

#[test]
fn the_reported_count_matches_the_table() {
    let document = committed();
    let rows = rows(&document);
    let implemented_rows = rows.iter().filter(|row| row.1 == "implemented").count();
    assert_eq!(
        implemented_rows,
        implemented::IMPLEMENTED.len(),
        "the ledger's implemented rows disagree with the engine table"
    );
    let expected = format!(
        "**{} of {} leaf commands are implemented.**",
        implemented::IMPLEMENTED.len(),
        rows.len()
    );
    assert!(
        document.contains(&expected),
        "the ledger's summary line is stale; expected `{expected}`"
    );
}

/// The `mcp start` note is the ledger's only prose claim about the MCP surface:
/// it states how many of the tools are ported and names them, in registry
/// order. Nothing else pins it — `crates/xpst-mcp/tests/parity.rs` pins the
/// registry against Python, not this sentence — so it silently under-reported
/// the surface for two tranches (`xpst_health`, `xpst_auth_status`) while every
/// gate stayed green. These tests hold the sentence to the registry.
mod mcp_surface_note {
    use super::*;

    const PATH: &str = "mcp start";

    fn note() -> &'static str {
        implemented::lookup(PATH)
            .unwrap_or_else(|| panic!("`{PATH}` is implemented but has no table row"))
            .note
    }

    /// `(stated ported count, stated total, names in the order written)`.
    ///
    /// The sentence is `… <count> of the <total> tools are ported (`a`, `b`); …`.
    /// A shape change panics here rather than passing vacuously: this guard is
    /// only worth having if it fails when it can no longer read the claim.
    fn parse(note: &str) -> (usize, usize, Vec<String>) {
        let marker = " tools are ported (";
        let start = note.find(marker).unwrap_or_else(|| {
            panic!("the `{PATH}` note no longer reads `N of the M tools are ported (…)`; update this guard with the new shape")
        });
        // The sentence reads `<count> of the <total> tools are ported (…)`, so
        // walking backwards gives total, "the", "of", count.
        let mut words = note[..start].split_whitespace().rev();
        let total: usize = words
            .next()
            .and_then(|word| word.parse().ok())
            .unwrap_or_else(|| panic!("the `{PATH}` note's total is not a number"));
        assert_eq!(
            (words.next(), words.next()),
            (Some("the"), Some("of")),
            "the `{PATH}` note no longer reads `N of the M tools are ported`"
        );
        let count: usize = words
            .next()
            .and_then(|word| word.parse().ok())
            .unwrap_or_else(|| panic!("the `{PATH}` note's count is not a number"));

        let list_start = start + marker.len();
        let list_end = note[list_start..]
            .find(");")
            .map(|offset| list_start + offset)
            .unwrap_or_else(|| panic!("the `{PATH}` note's ported list is not closed with `);`"));
        let names: Vec<String> = note[list_start..list_end]
            .split(", ")
            .map(|item| {
                item.strip_prefix('`')
                    .and_then(|item| item.strip_suffix('`'))
                    .unwrap_or_else(|| {
                        panic!("the `{PATH}` note lists `{item}`, which is not backticked")
                    })
                    .to_string()
            })
            .collect();
        (count, total, names)
    }

    #[test]
    fn the_stated_count_is_the_registrys_ported_count() {
        let registry = xpst_mcp::registry();
        let (count, total, names) = parse(note());
        assert_eq!(
            total,
            registry.len(),
            "the `{PATH}` note says the surface has {total} tools; the registry has {}",
            registry.len()
        );
        assert_eq!(
            count,
            registry.ported_count(),
            "the `{PATH}` note says {count} tools are ported; the registry has {}",
            registry.ported_count()
        );
        assert_eq!(
            names.len(),
            count,
            "the `{PATH}` note states {count} ported tools but lists {}",
            names.len()
        );
        // The other number in the same sentence ("the 47-tool surface") is a
        // separate literal and rots the same way.
        let surface = format!("the {}-tool surface", registry.len());
        assert!(
            note().contains(&surface),
            "the `{PATH}` note no longer says `{surface}`"
        );
    }

    /// The `ledger.rs` NOTES prose is a *third* literal, and it is the one a
    /// reader of the generated document sees: `DEVIATIONS` is rendered into
    /// `docs/technical/rust-parity-ledger.md` verbatim. It is not the
    /// `implemented.rs` note above, so nothing pinned it — it said "the same 46
    /// tool definitions" for a whole tranche after the registry grew to 47,
    /// while every gate stayed green. Pin the rendered sentence to the registry.
    #[test]
    fn the_rendered_ledgers_mcp_note_states_the_registrys_size() {
        let registry = xpst_mcp::registry();
        let sentence = format!("the same {} tool definitions", registry.len());
        let rendered = ledger::render();
        assert!(
            rendered.contains(&sentence),
            "the rendered ledger no longer says `{sentence}`; the `{PATH}` NOTES \
             literal in `crates/xpst-cli/src/ledger.rs` drifted from the registry \
             ({} tools)",
            registry.len()
        );
        // The committed document is the one a reader trusts, so hold it too —
        // `the_committed_ledger_is_what_the_engine_renders` would catch a stale
        // file, but only after this literal has already been fixed.
        assert!(
            committed().contains(&sentence),
            "{} no longer says `{sentence}`; regenerate with `cargo xtask ledger --write`",
            ledger::LEDGER_PATH
        );
        // And the stale figure must be gone from the rendered prose, not just
        // absent from the one sentence: a second copy of "46 tool" anywhere in
        // the deviations list is the same defect.
        for line in ledger::DEVIATIONS {
            assert!(
                !line.contains("46 tool"),
                "a ledger deviation still says `46 tool`: {line}"
            );
        }
    }

    #[test]
    fn the_named_set_is_the_registrys_ported_set_in_registry_order() {
        let registry = xpst_mcp::registry();
        let (_, _, names) = parse(note());
        let ported: Vec<&str> = registry
            .entries()
            .iter()
            .filter(|entry| entry.is_ported())
            .map(|entry| entry.name)
            .collect();

        // Both directions, with a message that names the offender: a ported
        // tool missing from the list under-reports the surface, and a listed
        // tool that is a stub over-reports it.
        let missing: Vec<&&str> = ported
            .iter()
            .filter(|name| !names.iter().any(|listed| listed == *name))
            .collect();
        let extra: Vec<&String> = names
            .iter()
            .filter(|listed| !ported.contains(&listed.as_str()))
            .collect();
        assert!(
            missing.is_empty() && extra.is_empty(),
            "the `{PATH}` note's ported list drifted from the registry: \
             ported but unlisted {missing:?}, listed but not ported {extra:?}"
        );

        // Order is part of the claim: the list is a reader's map of the
        // surface, so it follows `ENTRIES`, not the order names were added.
        let listed: Vec<&str> = names.iter().map(String::as_str).collect();
        assert_eq!(
            listed, ported,
            "the `{PATH}` note lists the ported tools out of registry order"
        );
    }
}

/// The MCP note's fixture figures are the fixture's, not a memory of it.
///
/// The sentence said "140 byte-compared `tools/call` bodies across six
/// scenarios" for four rounds after the fixture had grown to thirteen scenarios
/// and 162 bodies: nothing read the numbers, so nothing could rot. This guard
/// counts the checked-in fixture and holds both literals to it.
#[test]
fn the_mcp_note_states_the_fixtures_real_size() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!("fixtures/mcp_stdio.json"))
        .expect("the MCP fixture is JSON");
    let scenarios = fixture["scenarios"]
        .as_array()
        .expect("the fixture holds scenarios");
    let bodies: usize = scenarios
        .iter()
        .flat_map(|scenario| {
            scenario["steps"]
                .as_array()
                .map(|steps| steps.as_slice())
                .unwrap_or_default()
        })
        .filter(|step| step["method"] == "tools/call")
        .count();
    let sentence = format!(
        "{bodies} byte-compared `tools/call` bodies across {} scenarios",
        scenarios.len()
    );
    let note = implemented::lookup("mcp start")
        .expect("`mcp start` is implemented")
        .note;
    assert!(
        note.contains(&sentence),
        "the `mcp start` note no longer says `{sentence}` (the fixture has {} scenarios and {bodies} tools/call bodies)",
        scenarios.len()
    );
    assert!(
        ledger::render().contains(&sentence),
        "the rendered ledger no longer says `{sentence}`"
    );
    assert!(
        committed().contains(&sentence),
        "{} no longer says `{sentence}`; regenerate with `cargo xtask ledger --write`",
        ledger::LEDGER_PATH
    );
}

#[test]
fn dispatch_still_refuses_an_unimplemented_command() {
    // The other half of the contract: a stub must not silently print nothing
    // and exit 0. `onboard` is a leaf with no required arguments (`run` was the
    // example until tranche 7 ported it; `serve` has no `--json` flag).
    let mut out = Vec::new();
    let mut err = Vec::new();
    let code = xpst_cli::run_with_io(
        vec!["xpst".into(), "onboard".into(), "--json".into()],
        &mut out,
        &mut err,
        true,
    );
    assert_eq!(code, xpst_cli::exit::NOT_IMPLEMENTED);
    let payload: serde_json::Value =
        serde_json::from_slice(&out).expect("a stub prints a machine-readable refusal");
    assert_eq!(payload["error"]["code"], "NOT_IMPLEMENTED");
}

#[test]
fn network_classifications_are_complete_and_evidenced() {
    let document = parity::python_network();
    assert_eq!(document.schema_version, 1);
    assert_eq!(document.source, "src/xpst/cli.py");
    for entry in &document.entries {
        assert!(
            matches!(entry.network.as_str(), "none" | "yes" | "possible"),
            "`{}` has network `{}`",
            entry.path,
            entry.network
        );
        assert!(
            entry.evidence.trim().len() > 10,
            "`{}` has no usable evidence",
            entry.path
        );
    }
    // Commands whose Python path is purely local must be classified as such: a
    // network claim there would be wrong. `disconnect` only deletes stored
    // credentials (`connect.py:2227`) and `transcript` only reads the cache
    // (`cli.py:7929`), so both were corrected from `yes`/`possible` to `none`.
    for path in [
        "status",
        "schedule list",
        "failures list",
        "disconnect",
        "transcript",
    ] {
        assert_eq!(
            parity::network_for(path).map(|entry| entry.network.as_str()),
            Some("none"),
            "`{path}` must be classified as offline"
        );
    }
}
