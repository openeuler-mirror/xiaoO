//! Format-preserving `config.toml` edits for the `/connect` / `/models`
//! switch: edit the original document through `toml_edit`, touching only
//! the `[llm]` connection keys so comments, blank lines, key order, and
//! unknown sections survive. The result is re-parsed and cross-checked
//! by [`Config::save_selection_to_locked`] before anything reaches disk.

use anyhow::{bail, Context, Result};
use toml_edit::{value, ArrayOfTables, DocumentMut, Item, Table, Value};

use crate::config::{entry_matches_selection, non_empty_trimmed, profiles_owned, LlmConfig};
use xiaoo_api::llm::LlmModelEntry;
use xiaoo_shared::text_utils::non_blank_trimmed;

/// Flat `[llm]` connection keys a model switch may rewrite or remove.
const FLAT_CONNECTION_KEYS: [&str; 6] = [
    "provider",
    "model",
    "api_base",
    "api_key_env",
    "request_header",
    "request_header_env",
];

/// A `[llm]` key the surgical writer may touch.
fn is_connection_key(key: &str) -> bool {
    key == "models" || FLAT_CONNECTION_KEYS.contains(&key)
}

/// A flat `[llm]` key conflicts with `[[llm.models]]` only when it
/// carries a non-blank value, mirroring the typed conflict rule
/// (`FlatLlmConnection::conflicting_keys_with_models`): blank
/// spellings parse as unset, coexist with the array, and stay
/// byte-untouched by the rewrite.
fn flat_key_conflicts(llm: &Table, key: &str) -> bool {
    llm.get(key).is_some_and(|item| {
        item.as_value()
            .and_then(Value::as_str)
            .is_none_or(|text| !text.trim().is_empty())
    })
}

/// Edit `original` so it carries the selection in `after`; `before` is
/// the typed state parsed from `original`. An error means the edit is
/// not representable and the caller must fall back to a runtime-only
/// switch.
pub(crate) fn apply_selection(
    original: &str,
    before: &LlmConfig,
    after: &LlmConfig,
) -> Result<String> {
    let mut doc: DocumentMut = original
        .parse()
        .context("failed to re-parse config.toml as a format-preserving document")?;
    if !before.models.is_empty() {
        rewrite_models_array(&mut doc, before, after)?;
    } else if profiles_owned(before) {
        update_flat_selection(&mut doc, before, after)?;
    } else {
        migrate_flat_to_models(&mut doc, after)?;
    }
    Ok(doc.to_string())
}

/// `[[llm.models]]` form: the matching entry moves to index 0 (comments
/// included); a new selection is inserted there.
fn rewrite_models_array(
    doc: &mut DocumentMut,
    before: &LlmConfig,
    after: &LlmConfig,
) -> Result<()> {
    let llm = llm_table_mut(doc)?;
    for key in FLAT_CONNECTION_KEYS {
        if flat_key_conflicts(llm, key) {
            bail!("llm.{key} coexists with [[llm.models]] — refusing a surgical rewrite");
        }
    }

    // Same match rule as `apply_active_selection`.
    let matched = before.models.iter().position(|entry| {
        entry_matches_selection(
            entry,
            &after.provider,
            &after.model,
            &after.api_key_env,
            &after.api_base,
        )
    });

    if matches!(llm.get("models"), Some(Item::Value(Value::Array(_)))) {
        rebuild_models_blocks(llm, after);
        renumber_document_tables(doc);
        return Ok(());
    }

    let Some(Item::ArrayOfTables(aot)) = llm.get_mut("models") else {
        bail!("llm.models is neither [[llm.models]] nor an array");
    };
    if aot.len() != before.models.len() {
        bail!(
            "llm.models has {} entries in the document but {} in the parsed config",
            aot.len(),
            before.models.len()
        );
    }

    // `ArrayOfTables` has no index insert: clone in the target order
    // (tables carry their decor, so comments and raw spellings travel),
    // clear, re-push. The decor ahead of the first block is the gap
    // after the `[llm]` key-values: its comments belong to the section
    // head, not to whichever block happens to be first, so it stays in
    // place and the demoted first block drops to a plain separator.
    let mut tables: Vec<Table> = aot.iter().cloned().collect();
    let head_gap = tables
        .first()
        .and_then(|table| table.decor().prefix().and_then(|raw| raw.as_str()))
        .unwrap_or_default()
        .to_string();
    if matched != Some(0) {
        let separator = if head_gap.is_empty() { "" } else { "\n" };
        if let Some(first) = tables.first_mut() {
            first.decor_mut().set_prefix(separator);
        }
    }
    let head = match matched {
        Some(0) => tables.remove(0),
        Some(index) => {
            let mut promoted = tables.remove(index);
            let new_prefix = format!(
                "{head_gap}{}",
                promoted
                    .decor()
                    .prefix()
                    .and_then(|raw| raw.as_str())
                    .unwrap_or_default()
                    .trim_start_matches('\n')
            );
            promoted.decor_mut().set_prefix(new_prefix);
            promoted
        }
        None => {
            let entry = after
                .models
                .first()
                .ok_or_else(|| anyhow::anyhow!("selection target has no [[llm.models]] entry"))?;
            let mut table = entry_table(entry);
            if !head_gap.is_empty() {
                table.decor_mut().set_prefix(head_gap.as_str());
            }
            table
        }
    };
    tables.insert(0, head);
    aot.clear();
    for table in tables {
        aot.push(table);
    }
    renumber_document_tables(doc);
    Ok(())
}

/// Flat form under the daemon profiles guard: update only the connection
/// key values; the daemon-owned `profiles` / `active_profile` keys are
/// untouched.
fn update_flat_selection(
    doc: &mut DocumentMut,
    before: &LlmConfig,
    after: &LlmConfig,
) -> Result<()> {
    let llm = llm_table_mut(doc)?;
    set_value_preserving_decor(llm, "provider", after.provider.trim());
    set_value_preserving_decor(llm, "model", after.model.trim());
    set_or_remove(
        llm,
        "api_base",
        non_empty_trimmed(&after.api_base).as_deref(),
    );
    set_or_remove(
        llm,
        "api_key_env",
        non_blank_trimmed(after.api_key_env.as_deref()),
    );
    // `apply_flat_selection` clears the headers when the endpoint changed.
    if !before.request_headers.is_empty() && after.request_headers.is_empty() {
        llm.remove("request_header");
        llm.remove("request_header_env");
    }
    Ok(())
}

/// First `/connect` on a flat file: the flat connection keys move into
/// `[[llm.models]]`, with the selection as entry 0.
fn migrate_flat_to_models(doc: &mut DocumentMut, after: &LlmConfig) -> Result<()> {
    if after.models.is_empty() {
        bail!("flat→array migration requires at least one [[llm.models]] entry");
    }
    let llm = llm_table_mut(doc)?;
    for key in FLAT_CONNECTION_KEYS {
        llm.remove(key);
    }
    rebuild_models_blocks(llm, after);
    renumber_document_tables(doc);
    Ok(())
}

/// Replace `llm.models` with fresh blocks built from `after`. Remove +
/// insert re-appends the key, keeping scalar keys ahead of the
/// array-of-tables blocks in the rendered table.
fn rebuild_models_blocks(llm: &mut Table, after: &LlmConfig) {
    let mut tables = ArrayOfTables::new();
    for entry in &after.models {
        tables.push(entry_table(entry));
    }
    llm.remove("models");
    llm.insert("models", Item::ArrayOfTables(tables));
}

/// The renderer emits nested tables sorted by their parse position, so a
/// reordered/inserted/grown subtree must be renumbered or its tables
/// silently snap back to their old slots.
fn renumber_document_tables(doc: &mut DocumentMut) {
    let mut counter = 0;
    renumber_table(doc.as_table_mut(), &mut counter);
}

fn renumber_table(table: &mut Table, counter: &mut usize) {
    if !table.is_dotted() {
        table.set_position(*counter);
        *counter += 1;
    }
    for (_, item) in table.iter_mut() {
        match item {
            Item::Table(sub) => renumber_table(sub, counter),
            Item::ArrayOfTables(aot) => {
                for element in aot.iter_mut() {
                    renumber_table(element, counter);
                }
            }
            _ => {}
        }
    }
}

fn llm_table_mut(doc: &mut DocumentMut) -> Result<&mut Table> {
    let root = doc.as_table_mut();
    if !root.contains_key("llm") {
        root.insert("llm", Item::Table(Table::new()));
    }
    root.get_mut("llm")
        .and_then(|item| item.as_table_mut())
        .ok_or_else(|| anyhow::anyhow!("config's `llm` key is not a table"))
}

fn set_or_remove(table: &mut Table, key: &str, new_value: Option<&str>) {
    match new_value {
        Some(new_value) => set_value_preserving_decor(table, key, new_value),
        None => {
            table.remove(key);
        }
    }
}

/// Set a string key, preserving the existing line's decor; an unchanged
/// value is left untouched byte-for-byte.
fn set_value_preserving_decor(table: &mut Table, key: &str, new_value: &str) {
    if let Some(item) = table.get_mut(key) {
        if let Some(existing) = item.as_value_mut() {
            if existing.as_str() != Some(new_value) {
                let decor = existing.decor().clone();
                *existing = Value::from(new_value);
                *existing.decor_mut() = decor;
            }
            return;
        }
    }
    table.insert(key, value(new_value));
}

/// One fresh `[[llm.models]]` block from a typed entry.
fn entry_table(entry: &LlmModelEntry) -> Table {
    let trimmed = entry.trimmed();
    let mut table = Table::new();
    table.insert("provider", value(trimmed.provider));
    table.insert("model", value(trimmed.model));
    if let Some(api_base) = trimmed.api_base {
        table.insert("api_base", value(api_base));
    }
    if let Some(api_key_env) = trimmed.api_key_env {
        table.insert("api_key_env", value(api_key_env));
    }
    for (key, headers) in [
        ("request_header", &trimmed.request_headers.request_header),
        (
            "request_header_env",
            &trimmed.request_headers.request_header_env,
        ),
    ] {
        if let Some(headers) = headers.as_ref().filter(|map| !map.is_empty()) {
            let mut sub = Table::new();
            for (name, header_value) in headers {
                sub.insert(name.as_str(), value(header_value.clone()));
            }
            table.insert(key, Item::Table(sub));
        }
    }
    // Renders as one blank line before the block.
    table.decor_mut().set_prefix("\n");
    table
}

/// The written file must carry exactly the target selection; dormant
/// entries compare trim-insensitively (their raw spelling is untouched).
pub(crate) fn verify_selection_equivalence(parsed: &LlmConfig, target: &LlmConfig) -> Result<()> {
    if parsed.models.len() != target.models.len() {
        bail!(
            "written config has {} [[llm.models]] entries, expected {}",
            parsed.models.len(),
            target.models.len()
        );
    }
    for (index, (parsed_entry, target_entry)) in
        parsed.models.iter().zip(target.models.iter()).enumerate()
    {
        if parsed_entry.trimmed() != target_entry.trimmed() {
            bail!("written llm.models[{index}] diverges from the selection target");
        }
    }
    ensure_eq("provider", &parsed.provider, &target.provider)?;
    ensure_eq("model", &parsed.model, &target.model)?;
    ensure_eq("api_base", &parsed.api_base, &target.api_base)?;
    if non_blank_trimmed(parsed.api_key_env.as_deref())
        != non_blank_trimmed(target.api_key_env.as_deref())
    {
        bail!("written llm.api_key_env diverges from the selection target");
    }
    // In the array form the flat headers are entry 0's mirror (covered by
    // the entry comparison); in the flat form they are file-owned state.
    if parsed.models.is_empty() && parsed.request_headers != target.request_headers {
        bail!("written llm request headers diverge from the selection target");
    }
    Ok(())
}

fn ensure_eq(field: &str, parsed: &str, target: &str) -> Result<()> {
    if parsed.trim() != target.trim() {
        bail!("written llm.{field} diverges from the selection target");
    }
    Ok(())
}

/// Every section except the `[llm]` connection keys must be semantically
/// identical to the original — the safety net against a buggy edit.
pub(crate) fn verify_untouched_sections(original: &str, new_text: &str) -> Result<()> {
    let before: toml::Value = toml::from_str(original)
        .context("failed to re-parse the original config for comparison")?;
    let after: toml::Value =
        toml::from_str(new_text).context("failed to re-parse the edited config for comparison")?;
    let Some(before_root) = before.as_table() else {
        bail!("original config root is not a table");
    };
    let Some(after_root) = after.as_table() else {
        bail!("edited config root is not a table");
    };

    check_untouched(
        before_root,
        after_root,
        |key| key == "llm",
        |key| format!("[{key}]"),
    )?;

    if let Some(before_llm) = before_root.get("llm").and_then(toml::Value::as_table) {
        let Some(after_llm) = after_root.get("llm").and_then(toml::Value::as_table) else {
            bail!("[llm] must not disappear on a model switch");
        };
        check_untouched(before_llm, after_llm, is_connection_key, |key| {
            format!("llm.{key}")
        })?;
    }
    Ok(())
}

/// Keys outside `editable` must be absent-or-identical both ways.
fn check_untouched(
    before: &toml::map::Map<String, toml::Value>,
    after: &toml::map::Map<String, toml::Value>,
    editable: impl Fn(&str) -> bool,
    render: impl Fn(&str) -> String,
) -> Result<()> {
    for (key, value) in before {
        if !editable(key) && after.get(key) != Some(value) {
            bail!("{} must stay untouched by a model switch", render(key));
        }
    }
    for key in after.keys() {
        if !editable(key) && !before.contains_key(key) {
            bail!("{} must not materialize on a model switch", render(key));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/endside/support/config_doc_test.rs"]
mod tests;
