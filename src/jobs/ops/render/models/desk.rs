//! Private category assignments. Select values identify categories and models, not list positions.

use serde_json::{Value, json};

use super::{
    Language, OPTION_MAX, PICKER_MAX, button, cut, entry_button, input_modal, message, option_text,
    paged, plain, select_row, t, utf16_len,
};
use crate::jobs::ops::category::Desk;
use crate::relay::discord::Snowflake;

pub(crate) const OPEN: &str = "ops:desk";
const CATEGORY: &str = "category";
const PAGE: &str = "page";
const MODELS: &str = "models";
const PICK: &str = "pick";
const TYPE: &str = "type";
const CLEAR: &str = "clear";
const SUBMIT: &str = "submit";

/// Opening an input needs an immediate modal response, not the deferred acknowledgement.
pub(crate) enum Control<'a> {
    Modal(Snowflake),
    Deferred(Action<'a>),
}

pub(crate) enum Action<'a> {
    Page(Option<Snowflake>, usize),
    Pick(Snowflake, &'a str),
    Set(Snowflake, Option<&'a str>),
}

/// Every follow-up carries the configuration stamp shown to the owner.
pub(crate) fn parse<'a>(
    suffix: &str,
    stamp: &str,
    values: &'a [String],
    inputs: &'a [(String, String)],
) -> Option<Control<'a>> {
    if suffix.is_empty() {
        return Some(Control::Deferred(Action::Page(None, 0)));
    }
    let (op, rest) = suffix.strip_prefix(':')?.split_once(':')?;
    let (tag, arg) = rest
        .split_once(':')
        .map_or((rest, None), |(tag, arg)| (tag, Some(arg)));
    if tag != stamp {
        return None;
    }
    let id = Snowflake::parse;
    Some(Control::Deferred(match (op, arg, values, inputs) {
        (PAGE, Some(page), [], []) => Action::Page(None, page.parse().ok()?),
        (CATEGORY, None, [value], []) => Action::Page(Some(id(value)?), 0),
        (MODELS, Some(args), [], []) => {
            let (category, page) = args.split_once(':')?;
            Action::Page(Some(id(category)?), page.parse().ok()?)
        }
        (PICK, Some(category), [value], []) => Action::Pick(id(category)?, value),
        (CLEAR, Some(category), [], []) => Action::Set(id(category)?, None),
        (TYPE, Some(category), [], []) => return Some(Control::Modal(id(category)?)),
        (SUBMIT, Some(category), [], [(key, value)]) if key == super::INPUT => {
            Action::Set(id(category)?, Some(value.trim()))
        }
        _ => return None,
    }))
}

fn assignment(desk: &Desk, lang: Language) -> &str {
    desk.model.as_deref().unwrap_or_else(|| {
        if desk.key.is_some() {
            t(lang, "비활성", "Inactive")
        } else {
            t(lang, "미지정", "Unassigned")
        }
    })
}

pub(crate) fn categories(all: &[Desk], page: usize, stamp: &str, lang: Language) -> Value {
    let pages = all.len().div_ceil(PICKER_MAX);
    if pages == 0 {
        return Value::Object(message(
            t(lang, "카테고리가 없어요.", "No categories found."),
            &[],
        ));
    }
    let page = page.min(pages - 1);
    let options: Vec<_> = all
        .iter()
        .skip(page * PICKER_MAX)
        .take(PICKER_MAX)
        .map(|desk| {
            let description = format!("{} · {}", desk.id, assignment(desk, lang));
            json!({
                "label": option_text(desk.name.clone()),
                "description": option_text(description),
                "value": desk.id.to_string(),
            })
        })
        .collect();
    let row = select_row(
        &format!("{OPEN}:{CATEGORY}:{stamp}"),
        t(lang, "카테고리", "Category"),
        &options,
    );
    let prompt = t(
        lang,
        "담당자를 지정하거나 해제할 카테고리를 고르세요.",
        "Choose a category to assign or clear its model.",
    );
    Value::Object(paged(
        prompt,
        vec![row],
        page,
        pages,
        &format!("{OPEN}:{PAGE}:{stamp}:"),
        lang,
    ))
}

/// An exact selector always contains `/`, so a digest cannot alias one.
pub(crate) fn model_value(selector: &str) -> String {
    if utf16_len(selector) <= OPTION_MAX {
        selector.into()
    } else {
        crate::config::sha256_hex(selector.as_bytes())
    }
}

pub(crate) fn choices(
    desk: &Desk,
    models: &[String],
    page: usize,
    stamp: &str,
    lang: Language,
) -> Value {
    let id = desk.id;
    let name = plain(&option_text(desk.name.clone()));
    let model = plain(&cut(assignment(desk, lang), super::MODEL_INPUT_MAX));
    let watches = match (desk.watched, lang) {
        (0, Language::Korean) => "‘감시 채널’에서 채널을 추가한 뒤 ‘담당자’를 다시 여세요.".into(),
        (0, Language::English) => {
            "Add a channel under Watched channels, then reopen Assignments.".into()
        }
        (n, Language::Korean) => format!("감시 중인 채널 {n}개에만 적용돼요."),
        (n, Language::English) => format!("Applies only to watched channels ({n})."),
    };
    let prompt = format!("**{name}** · {id}\n{model}\n{watches}");
    let pages = models.len().div_ceil(PICKER_MAX);
    let page = page.min(pages.saturating_sub(1));
    let mut rows = Vec::new();
    if pages > 0 {
        let options: Vec<_> = models
            .iter()
            .skip(page * PICKER_MAX)
            .take(PICKER_MAX)
            .map(|model| json!({"label": option_text(model.clone()), "value": model_value(model)}))
            .collect();
        rows.push(select_row(
            &format!("{OPEN}:{PICK}:{stamp}:{id}"),
            t(lang, "담당 모델", "Assign model"),
            &options,
        ));
    }
    let mut actions = Vec::new();
    if desk.watched > 0 {
        actions.push(entry_button(&format!("{OPEN}:{TYPE}:{stamp}:{id}"), lang));
    } else if desk.key.is_none() {
        actions.push(super::super::watch_button(lang));
    }
    if desk.key.is_some() {
        actions.push(button(
            t(lang, "담당자 해제", "Clear assignment"),
            "⏹",
            &format!("{OPEN}:{CLEAR}:{stamp}:{id}"),
            4,
        ));
    }
    rows.push(json!({"type": 1, "components": actions}));
    Value::Object(paged(
        &prompt,
        rows,
        page,
        pages,
        &format!("{OPEN}:{MODELS}:{stamp}:{id}:"),
        lang,
    ))
}

pub(crate) fn modal(stamp: &str, id: Snowflake, lang: Language) -> Value {
    input_modal(
        &format!("{OPEN}:{SUBMIT}:{stamp}:{id}"),
        &format!("{} {id}", t(lang, "카테고리", "Category")),
        lang,
    )
}
