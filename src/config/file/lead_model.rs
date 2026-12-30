//! Model, working directory and instructions edits for the effective `[cataly]` table.
//! Edits keep the table's own spelling, including an existing `[lead]` spelling.

use std::cmp::Reverse;

use toml::de::DeTable;

use super::super::CATALY_SECTION;
use super::source::{Layout, assignment, document, insert_setting, set_table_setting};
use super::toml_string;

/// What a model edit does to `[cataly] thinking`.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Thinking<'a> {
    /// Keeps a compatible pin when setup or `model.set` edits the model.
    Keep,
    /// Sets this explicit level.
    Set(&'a str),
    /// Removes it (a bare model chosen on the ops panel).
    Clear,
}

/// Resolves the effective spelling for setup's source reporting.
pub(crate) fn cataly_section(text: &str) -> Result<&'static str, String> {
    section_name(document(text)?.get_ref())
}

fn section_name(root: &DeTable<'_>) -> Result<&'static str, String> {
    CATALY_SECTION
        .select(|key| root.contains_key(key))
        .ok_or_else(|| "[cataly] and [lead] cannot be declared together".into())
}

// OMP pins can span models. AGY levels belong to one model, and a selector's
// own effort supersedes any previous panel pin.
fn keeps_level(old: Option<&str>, model: &str) -> bool {
    if crate::host::agy::is_model(model) {
        old == Some(model) && crate::config::session::thinking_suffix(model).is_none()
    } else {
        !old.is_some_and(crate::host::agy::is_model)
    }
}

/// Sets Cataly's model and applies `thinking`, leaving other source bytes intact.
/// A file without either table gets a new `[cataly]` table.
pub(crate) fn set_lead_model(
    text: &str,
    model: &str,
    thinking: Thinking<'_>,
) -> Result<String, String> {
    edit_model(text, model, thinking, None)
}

type ModelEdits = Vec<(std::ops::Range<usize>, String)>;

/// Only the replaced TOML fields, not a second copy of the owner's configuration.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ModelUndo {
    published: String,
    changes: ModelEdits,
}

impl ModelUndo {
    pub(crate) fn prepare(text: &str, model: &str) -> Result<(String, Self), String> {
        let mut changes = Vec::new();
        let edited = edit_model(text, model, Thinking::Clear, Some(&mut changes))?;
        let published = crate::config::sha256_hex(edited.as_bytes());
        Ok((edited, Self { published, changes }))
    }

    pub(crate) fn published(&self) -> &str {
        &self.published
    }

    /// Reverse the same edits in reverse order, only against the exact file we published.
    pub(crate) fn restore(self, mut text: String) -> Result<String, String> {
        if crate::config::sha256_hex(text.as_bytes()) != self.published {
            return Err("the lead configuration changed during the switch".into());
        }
        for (range, old) in self.changes.into_iter().rev() {
            text.get(range.clone()).ok_or("invalid lead model edit")?;
            text.replace_range(range, &old);
        }
        Ok(text)
    }
}

fn edit_model(
    text: &str,
    model: &str,
    thinking: Thinking<'_>,
    undo: Option<&mut ModelEdits>,
) -> Result<String, String> {
    let parsed = document(text)?;
    let section = section_name(parsed.get_ref())?;
    let inserted = match parsed.get_ref().get(section) {
        Some(lead) => {
            let settings = lead
                .get_ref()
                .as_table()
                .ok_or_else(|| format!("[{section}] must be a table"))?;
            if settings.contains_key("model") {
                None
            } else {
                Some(set_table_setting(
                    text,
                    settings,
                    lead.span(),
                    "model",
                    &toml_string(model),
                    "cwd",
                )?)
            }
        }
        None => Some(super::append_setting(
            text,
            section,
            "model",
            &toml_string(model),
        )),
    };
    let (text, parsed) = match &inserted {
        Some(added) => (added.as_str(), document(added)?),
        None => (text, parsed),
    };
    let lead = parsed.get_ref().get(section).ok_or_else(|| {
        format!("cannot save model: [{section}] was not found in the edited file")
    })?;
    let settings = lead
        .get_ref()
        .as_table()
        .ok_or_else(|| format!("[{section}] must be a table"))?;
    let (model_key, model_value) = settings
        .get_key_value("model")
        .ok_or_else(|| format!("cannot save model in [{section}]"))?;
    let old_model = model_value
        .get_ref()
        .as_str()
        .ok_or_else(|| format!("[{section}] model must be a string"))?;
    let thinking = match thinking {
        Thinking::Keep => settings
            .get("thinking")
            .filter(|_| keeps_level(inserted.is_none().then_some(old_model), model))
            .and_then(|field| field.get_ref().as_str()),
        Thinking::Set(level) => Some(level),
        Thinking::Clear => None,
    };
    let mut edits = Vec::with_capacity(3);
    if old_model != model {
        edits.push((model_value.span(), toml_string(model)));
    }
    match (settings.get_key_value("thinking"), thinking) {
        (Some((key, field)), thinking) => {
            let old_level = field
                .get_ref()
                .as_str()
                .ok_or_else(|| format!("[{section}] thinking must be a string"))?;
            match thinking {
                Some(level) if old_level != level => {
                    edits.push((field.span(), toml_string(level)));
                }
                Some(_) => {}
                None => {
                    let value = field.span();
                    let site = assignment(text, lead.span(), key.span().start, value.end)?;
                    edits.push((site.prefix.start..value.end, String::new()));
                    // Remove the separator separately to preserve intervening comments.
                    if let Layout::Inline(Some(comma)) = site.layout {
                        edits.push((comma, String::new()));
                    }
                }
            }
        }
        (None, Some(level)) => {
            edits.push(insert_setting(
                text,
                lead.span(),
                model_key.span().start,
                model_value.span().end,
                "thinking",
                &toml_string(level),
            )?);
        }
        (None, None) => {}
    }
    apply_model_edits(text, edits, undo)
}

fn apply_model_edits(
    text: &str,
    mut edits: ModelEdits,
    mut undo: Option<&mut ModelEdits>,
) -> Result<String, String> {
    // Order by descending source position so edits never shift the remaining spans.
    edits.sort_unstable_by_key(|(range, _)| Reverse(range.start));
    let mut output = text.to_owned();
    for (range, replacement) in edits {
        if let Some(changes) = &mut undo {
            let old = output.get(range.clone()).ok_or("invalid lead model span")?;
            changes.push((range.start..range.start + replacement.len(), old.to_owned()));
        }
        output.replace_range(range, &replacement);
    }
    Ok(output)
}

/// Sets the working directory in the effective table, creating `[cataly]` if missing.
pub(crate) fn set_cataly_cwd(text: &str, cwd: &str) -> Result<String, String> {
    let document = document(text)?;
    let section = section_name(document.get_ref())?;
    match document.get_ref().get(section) {
        Some(table) => {
            let settings = table
                .get_ref()
                .as_table()
                .ok_or_else(|| format!("[{section}] must be a table"))?;
            set_table_setting(
                text,
                settings,
                table.span(),
                "cwd",
                &toml_string(cwd),
                "model",
            )
        }
        None => Ok(super::append_setting(
            text,
            section,
            "cwd",
            &toml_string(cwd),
        )),
    }
}

/// Adds `[cataly] instructions` without changing any existing source bytes.
pub(crate) fn add_lead_instructions(text: &str, path: &str) -> Result<String, String> {
    let document = document(text)?;
    let section = section_name(document.get_ref())?;
    let lead = document
        .get_ref()
        .get(section)
        .ok_or_else(|| format!("cannot add instructions: [{section}] is no longer configured"))?;
    let settings = lead
        .get_ref()
        .as_table()
        .ok_or_else(|| format!("cannot add instructions: [{section}] must be a table"))?;
    if settings.get("instructions").is_some() {
        return Err(format!(
            "cannot add [{section}] instructions: it was configured meanwhile"
        ));
    }
    let (model_key, model_value) = settings
        .get_key_value("model")
        .ok_or_else(|| format!("cannot add instructions: no [{section}] model"))?;
    let (range, contents) = insert_setting(
        text,
        lead.span(),
        model_key.span().start,
        model_value.span().end,
        "instructions",
        &toml_string(path),
    )?;
    let mut output = text.to_owned();
    output.replace_range(range, &contents);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{Thinking, add_lead_instructions, set_cataly_cwd, set_lead_model};
    use crate::config;

    #[test]
    fn lead_model_edits_preserve_comments_and_table_spelling() {
        for (before, after, thinking) in [
            (
                "# config\r\n[\"l\\u0065ad\"] # standing\r\n\t'model'  = 'fake/old' # selected\r\n\t\"thinking\" = '''high''' # keep\r\n\r\n[hub]\r\nlog_level='warn'\r\n",
                "# config\r\n[\"l\\u0065ad\"] # standing\r\n\t'model'  = \"ollama/qwen:high\" # selected\r\n\t # keep\r\n\r\n[hub]\r\nlog_level='warn'\r\n",
                None,
            ),
            (
                "'lead'   = {\n    'thinking' = 'high', # keep\n    \"model\"='fake/old',\n    autostart=false,\n} # standing\n",
                "'lead'   = {\n     # keep\n    \"model\"=\"ollama/qwen:high\",\n    autostart=false,\n} # standing\n",
                None,
            ),
            (
                "lead = {\n    \"think\\u0069ng\" = '''low''' # keep comma ,\n    ,\n    model='fake/old',\n}\n",
                "lead = {\n     # keep comma ,\n    \n    model=\"ollama/qwen:high\",\n}\n",
                None,
            ),
            (
                "lead = { model='fake/old', 'thinking' = 'low' } # standing",
                "lead = { model=\"ollama/qwen:high\", 'thinking' = \"high\" } # standing",
                Some("high"),
            ),
            (
                "'lead' = {'model'='fake/old', autostart = false} # standing",
                "'lead' = {thinking = \"high\", 'model'=\"ollama/qwen:high\", autostart = false} # standing",
                Some("high"),
            ),
            (
                "'lead'.model = 'fake/old'\nsetup.backup = false # interleaved\n\"lead\" . 'thinking'  = 'high' # keep\nlead.autostart=false\n",
                "'lead'.model = \"ollama/qwen:high\"\nsetup.backup = false # interleaved\n # keep\nlead.autostart=false\n",
                None,
            ),
            (
                "\u{feff}\t'lead' . 'model' = 'fake/old' # selected\r\nsetup.backup=false\r\nlead.autostart=false",
                "\u{feff}\t'lead' . thinking = \"high\"\r\n\t'lead' . 'model' = \"ollama/qwen:high\" # selected\r\nsetup.backup=false\r\nlead.autostart=false",
                Some("high"),
            ),
        ] {
            let out = set_lead_model(
                before,
                "ollama/qwen:high",
                thinking.map_or(Thinking::Clear, Thinking::Set),
            )
            .unwrap();
            assert_eq!(out, after);
            let lead = config::parse(&out).unwrap().lead.unwrap();
            assert_eq!(lead.model, "ollama/qwen:high");
            assert_eq!(lead.thinking.as_deref(), thinking);
        }
    }

    #[test]
    fn unchanged_lead_settings_keep_their_original_string_spelling() {
        let text = "\u{feff}[lead]\r\n\"m\\u006fdel\" = \"\"\"\r\nollama/qwen@stable:high\"\"\" # selected\r\n 'thinking' = '''high'''\r\n";
        let saved = set_lead_model(text, "ollama/qwen@stable:high", Thinking::Set("high")).unwrap();
        assert_eq!(saved, text);
    }

    /// Setup and `model.set` change the model only: the thinking level and comments stay.
    #[test]
    fn keep_changes_the_model_and_leaves_thinking() {
        for text in [
            "[lead] # main\nmodel = \"fake/old\" # picked\nthinking = \"high\"\n",
            "[\"cataly\"] # main\nmodel = \"fake/old\" # picked\nthinking = \"high\"\n",
            "lead = { model = 'fake/old', thinking = 'high' } # main\n",
        ] {
            let out = set_lead_model(text, "fake/new", Thinking::Keep).unwrap();
            assert!(out.contains("# main"), "{out}");
            let lead = config::parse(&out).unwrap().lead.unwrap();
            assert_eq!(lead.model, "fake/new");
            assert_eq!(lead.thinking.as_deref(), Some("high"));
        }
    }

    #[test]
    fn instructions_insertion_preserves_inline_and_dotted_lead_settings() {
        let prompt = format!("{}/prompt.md", config::tests::PATH_PREFIX);
        for (before, expected) in [
            (
                "'lead' = { autostart = false, 'model' = 'fake/a' } # main\n",
                "'lead' = { autostart = false, instructions = \"/prompt.md\", 'model' = 'fake/a' } # main\n",
            ),
            (
                "cataly = { autostart = false, 'model' = 'fake/a' } # main\n",
                "cataly = { autostart = false, instructions = \"/prompt.md\", 'model' = 'fake/a' } # main\n",
            ),
            (
                "\u{feff}\t'lead' . 'model' = 'fake/a' # main\r\nlead.autostart = false\r\n",
                "\u{feff}\t'lead' . instructions = \"/prompt.md\"\r\n\t'lead' . 'model' = 'fake/a' # main\r\nlead.autostart = false\r\n",
            ),
        ] {
            let saved = add_lead_instructions(before, &prompt).unwrap();
            assert_eq!(saved, expected.replace("/prompt.md", &prompt));
            let lead = config::parse(&saved).unwrap().lead.unwrap();
            assert_eq!(
                lead.instructions.as_deref(),
                Some(std::path::Path::new(&prompt))
            );
            assert_eq!(lead.model, "fake/a");
            assert!(!lead.autostart);
        }
    }

    /// A save fills in the existing table or creates the canonical one.
    #[test]
    fn a_missing_model_is_saved_in_the_effective_table() {
        let dir = crate::sys::fs::tests::scratch("save-model-section");
        let work = dir.join("work");
        for (i, (text, section)) in [
            ("[hub]\nlog_level = \"info\"\n", "cataly"),
            (
                "[jobs.once]\nkind = 'once'\nat = '2030-01-01T09:00:00Z'\nargv = ['/bin/true']\ncwd = '{prefix}/'\n\
                 [jobs.once.templates]\n'run.done' = '''configuration example\n[cataly]\nend of example'''\n",
                "cataly",
            ),
            ("[\"lead\"] # main\r\n", "lead"),
            ("[lead] # main\ncwd = \"{prefix}/old\"\n", "lead"),
            ("lead.cwd = \"{prefix}/old\"\n", "lead"),
            ("cataly = {} # main", "cataly"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = dir.join(format!("config-{i}.toml"));
            let text = text.replace("{prefix}", config::tests::PATH_PREFIX);
            let saved = config::file::edit(&path, &text, |current| {
                let model = set_lead_model(current, "fake/a", Thinking::Set("low"))?;
                set_cataly_cwd(&model, work.to_str().unwrap())
            })
            .unwrap();
            let lead = config::load(&path).unwrap().lead.unwrap();
            assert_eq!(lead.model, "fake/a");
            assert_eq!(lead.thinking.as_deref(), Some("low"));
            assert_eq!(lead.cwd.as_deref(), Some(work.as_path()));
            let raw: toml::Table = toml::from_str(&saved).unwrap();
            assert!(raw.contains_key(section), "{saved}");
            let original: toml::Table = toml::from_str(&text).unwrap();
            assert_eq!(raw.get("jobs"), original.get("jobs"));
        }
    }

    #[test]
    fn conflicting_chat_sections_cannot_be_saved() {
        let text = "[cataly]\nmodel = 'fake/cataly'\n[lead]\nmodel = 'fake/lead'\n";
        assert!(set_lead_model(text, "fake/new", Thinking::Keep).is_err());
        assert!(set_cataly_cwd(text, "/work").is_err());
        assert!(add_lead_instructions(text, "/prompt.md").is_err());
    }
}
