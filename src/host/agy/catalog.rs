//! AGY advertises model IDs and the active model's effort variants as ACP selects.

use serde_json::{Value, json};

use super::acp::Client;
use crate::host::model::{
    Choices, ModelState, PickerModel, Resolution, text_of, validate_selector,
};

#[derive(Clone)]
struct Select {
    current: String,
    // Keep the agent's order. Labels are searchable, never usable as IDs.
    values: Vec<(String, String)>,
}

impl Select {
    fn parse(option: &Value) -> Result<Self, String> {
        let invalid = "AGY returned an invalid ACP select";
        if text_of(option, "type") != Some("select") {
            return Err(invalid.into());
        }
        let valid = |value: &&str| !value.contains(|c: char| c.is_control() || c.is_whitespace());
        let current = text_of(option, "currentValue")
            .filter(valid)
            .ok_or(invalid)?;
        let options = option
            .get("options")
            .and_then(Value::as_array)
            .ok_or(invalid)?;
        let mut values = Vec::new();
        for item in options {
            let rows = match item.get("options") {
                Some(group) => group.as_array().ok_or(invalid)?.as_slice(),
                None => std::slice::from_ref(item),
            };
            for row in rows {
                let value = text_of(row, "value").filter(valid).ok_or(invalid)?;
                let name = text_of(row, "name").unwrap_or(value);
                values.push((value.to_owned(), name.to_owned()));
            }
        }
        Ok(Self {
            current: current.to_owned(),
            values,
        })
    }

    fn contains(&self, value: &str) -> bool {
        self.values.iter().any(|(id, _)| id == value)
    }
}

#[derive(Clone)]
pub(super) struct Catalog {
    model: Select,
    thought: Option<Select>,
    variants: Vec<String>,
}

impl Catalog {
    pub(super) async fn open(reply: &Value, cli: &std::path::Path) -> Result<Self, String> {
        let (model, thought) = Self::options(reply)?;
        Ok(Self {
            model,
            thought,
            variants: crate::omp::usage::agy_variants(cli).await,
        })
    }

    fn options(reply: &Value) -> Result<(Select, Option<Select>), String> {
        let options = reply
            .get("configOptions")
            .and_then(Value::as_array)
            .ok_or("AGY did not return ACP configOptions")?;
        let mut model = None;
        let mut thought = None;
        for option in options {
            let slot = match text_of(option, "id") {
                Some("model") => &mut model,
                Some("thought_level") => &mut thought,
                _ => continue,
            };
            if slot.is_some() {
                return Err("AGY returned duplicate ACP configuration IDs".into());
            }
            *slot = Some(Select::parse(option)?);
        }
        Ok((
            model.ok_or("AGY did not advertise a model selector")?,
            thought,
        ))
    }

    pub(super) fn current(&self) -> String {
        format!("agy/{}", self.model.current)
    }

    pub(super) fn thinking(&self) -> Option<String> {
        self.thought.as_ref().map(|s| s.current.clone())
    }

    pub(super) fn choices(&self, query: &str) -> Result<Choices, String> {
        let rows: Vec<_> = self
            .model
            .values
            .iter()
            .map(|(id, name)| (format!("agy/{id}"), name))
            .collect();
        Choices::from_reply(&json!({ "model_catalog": rows }), query)
    }

    pub(super) fn picker(&self, limit: usize) -> Vec<PickerModel> {
        self.model
            .values
            .iter()
            .take(limit)
            .map(|(id, _)| PickerModel {
                selector: format!("agy/{id}"),
                thinking: self.levels(id).into_iter().map(str::to_owned).collect(),
            })
            .collect()
    }

    // ACP only advertises levels for the selected model. Consult `agy models` for
    // other models before mutating the session, not after a partial switch.
    fn levels(&self, id: &str) -> Vec<&str> {
        if id == self.model.current {
            return self
                .thought
                .iter()
                .flat_map(|s| s.values.iter().map(|(level, _)| level.as_str()))
                .collect();
        }
        let prefix = format!("agy/{id}:");
        self.variants
            .iter()
            .filter_map(|variant| variant.strip_prefix(&prefix))
            .collect()
    }

    fn check_level(&self, id: &str, level: &str) -> Result<(), String> {
        if self.levels(id).contains(&level) {
            Ok(())
        } else {
            Err(format!(
                "AGY did not advertise thought_level {level} for agy/{id}"
            ))
        }
    }

    pub(super) fn resolve(
        &self,
        selector: &str,
        thinking: Option<&str>,
    ) -> Result<Resolution, String> {
        validate_selector(selector)?;
        let raw = selector
            .strip_prefix("agy/")
            .ok_or("expected agy/<model ID>")?;
        let (id, suffix) = if self.model.contains(raw) {
            (raw, None)
        } else {
            let (id, level) = raw
                .rsplit_once(':')
                .filter(|(id, level)| self.model.contains(id) && !level.is_empty())
                .ok_or_else(|| format!("AGY did not advertise {selector}"))?;
            (id, Some(level))
        };
        if let (Some(explicit), Some(level)) = (thinking, suffix)
            && explicit != level
        {
            return Err("conflicting AGY thought levels".into());
        }
        let requested = thinking.or(suffix);
        if let Some(level) = requested {
            self.check_level(id, level)?;
        }
        Ok(Resolution::agy(selector, id, requested))
    }

    async fn set(
        &mut self,
        client: &Client,
        session_id: &str,
        config_id: &str,
        value: &str,
    ) -> Result<(), String> {
        let reply = client
            .request(
                "session/set_config_option",
                json!({ "sessionId": session_id, "configId": config_id, "value": value }),
            )
            .await?;
        // Replace the complete snapshot before checking the outcome, even on a partial switch.
        (self.model, self.thought) = Self::options(&reply)?;
        Ok(())
    }

    pub(super) async fn apply(
        &mut self,
        client: &Client,
        session_id: &str,
        mut target: Resolution,
    ) -> Result<Resolution, String> {
        if target.id != self.model.current {
            self.set(client, session_id, "model", &target.id).await?;
        }
        if let Some(level) = target.requested.as_deref()
            && target.id == self.model.current
        {
            self.check_level(&target.id, level)?;
            if self.thinking().as_deref() != Some(level) {
                self.set(client, session_id, "thought_level", level).await?;
            }
        }
        let model = self.current();
        let effort = self.thinking();
        if model != target.model() {
            return Err(format!("AGY reports {model}, expected {}", target.model()));
        }
        if let Some(level) = target.requested.as_deref()
            && effort.as_deref() != Some(level)
        {
            return Err(format!(
                "AGY did not confirm thought_level {level} on {model}"
            ));
        }
        target.record_readback(ModelState {
            model: Some(&model),
            upstream: None,
            effective: effort.as_deref(),
            configured: effort.as_deref(),
        });
        Ok(target)
    }
}
